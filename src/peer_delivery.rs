//! Experimental peer-delivery signaling. Cloud stores short-lived invitations
//! registered by a verified publisher; model bytes stay on the existing peer room.
use crate::{
    CloudStore,
    api::{AppState, authenticate},
    database::Connection,
    error::CloudError,
};
use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::HeaderMap,
};
use base64::Engine;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const PEER_DELIVERY_CAPABILITY: &str = "peer_delivery_v1";
const INVITATION_PREFIX: &str = "spm-peer:";
const INVITATION_MAGIC: u32 = 0x5350_4931;
const INVITATION_MAJOR: u8 = 1;
const INVITATION_MINOR: u8 = 3;
const INVITATION_BYTES: usize = 8 * 1024;
const INVITATION_ENDPOINTS: usize = 8;
const INVITATION_ENDPOINT_BYTES: usize = 300;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerDeliveryMode {
    #[default]
    Off,
    PreferPeer,
}

impl PeerDeliveryMode {
    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct PeerDeliverySettings {
    pub mode: PeerDeliveryMode,
    pub invite_ttl_seconds: u64,
    pub max_offers_per_identity: u64,
}

impl Default for PeerDeliverySettings {
    fn default() -> Self {
        Self {
            mode: PeerDeliveryMode::Off,
            invite_ttl_seconds: 60,
            max_offers_per_identity: 4,
        }
    }
}

impl PeerDeliverySettings {
    pub fn validate(&self) -> Result<(), CloudError> {
        for (field, value, max) in [
            ("invite_ttl_seconds", self.invite_ttl_seconds, 300),
            ("max_offers_per_identity", self.max_offers_per_identity, 16),
        ] {
            if value == 0 || value > max {
                return Err(CloudError::configuration(format!(
                    "peer_delivery.{field}: must be in 1..={max}"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Serialize)]
pub struct PeerOffer {
    pub version: u8,
    pub invitation: String,
    pub expires_at_unix_ms: i64,
    pub capabilities: Vec<String>,
}

impl PeerOffer {
    pub(crate) fn new(invitation: String, expires_at_unix_ms: i64) -> Self {
        Self {
            version: 1,
            invitation,
            expires_at_unix_ms,
            capabilities: vec![PEER_DELIVERY_CAPABILITY.to_owned()],
        }
    }
}

#[derive(Clone, Serialize)]
struct PeerOfferReceipt {
    version: u8,
    expires_at_unix_ms: i64,
    capabilities: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterPeerOffer {
    pub identity_id: String,
    pub entity_uuid: Uuid,
    /// The encoded `PeerInvitation`. Never include this field in logs or errors.
    pub invitation: String,
    #[serde(default)]
    pub profile_name_proof: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WithdrawPeerOffer {
    pub identity_id: String,
    pub entity_uuid: Uuid,
}

fn invalid_invitation() -> CloudError {
    CloudError::invalid_metadata("invalid or expired peer invitation")
}

fn decode_request<T>(input: Result<Json<T>, JsonRejection>) -> Result<T, CloudError> {
    input.map(|Json(value)| value).map_err(|error| {
        if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
            CloudError::MessageTooLarge
        } else {
            CloudError::invalid_metadata("invalid peer offer JSON")
        }
    })
}

/// Validate the bounded PeerInvitation 1.3 envelope without logging or exposing
/// its room secret. Returns the invitation's own absolute expiry in Unix ms.
pub(crate) fn invitation_expiry_ms(invitation: &str, now_ms: i64) -> Result<i64, CloudError> {
    if invitation.len() > INVITATION_BYTES || !invitation.starts_with(INVITATION_PREFIX) {
        return Err(invalid_invitation());
    }
    let encoded = &invitation[INVITATION_PREFIX.len()..];
    if encoded.is_empty()
        || !encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(invalid_invitation());
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| invalid_invitation())?;
    if base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes) != encoded {
        return Err(invalid_invitation());
    }
    // 4 magic + 2 version + 16 room UUID + 8 expiry + 32 pin + 32 secret + 1 count
    if bytes.len() < 95
        || bytes[..4] != INVITATION_MAGIC.to_be_bytes()
        || bytes[4] != INVITATION_MAJOR
        || bytes[5] != INVITATION_MINOR
    {
        return Err(invalid_invitation());
    }
    let expires_at_seconds =
        i64::from_be_bytes(bytes[22..30].try_into().map_err(|_| invalid_invitation())?);
    let expires_at_ms = expires_at_seconds
        .checked_mul(1000)
        .ok_or_else(invalid_invitation)?;
    if expires_at_ms <= now_ms {
        return Err(invalid_invitation());
    }
    let count = usize::from(bytes[94]);
    if !(1..=INVITATION_ENDPOINTS).contains(&count) {
        return Err(invalid_invitation());
    }
    let mut offset = 95usize;
    for _ in 0..count {
        let length_bytes = bytes
            .get(offset..offset + 2)
            .ok_or_else(invalid_invitation)?;
        let length = usize::from(u16::from_be_bytes([length_bytes[0], length_bytes[1]]));
        offset += 2;
        if length == 0 || length > INVITATION_ENDPOINT_BYTES || offset + length > bytes.len() {
            return Err(invalid_invitation());
        }
        let endpoint = std::str::from_utf8(&bytes[offset..offset + length])
            .map_err(|_| invalid_invitation())?;
        if endpoint
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
        {
            return Err(invalid_invitation());
        }
        offset += length;
    }
    if offset != bytes.len() {
        return Err(invalid_invitation());
    }
    Ok(expires_at_ms)
}

fn effective_expiry_ms(now_ms: i64, ttl_seconds: u64, invitation_expiry_ms: i64) -> i64 {
    let ttl_ms = i64::try_from(ttl_seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    now_ms.saturating_add(ttl_ms).min(invitation_expiry_ms)
}

pub async fn register(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<RegisterPeerOffer>, JsonRejection>,
) -> Result<Json<Value>, CloudError> {
    let account = authenticate(&state, &headers)?;
    if !state.runtime_config().peer_delivery.mode.is_enabled() {
        return Err(CloudError::ProtocolUnsupported);
    }
    let body = decode_request(payload)?;
    invitation_expiry_ms(&body.invitation, crate::visual::now_ms())?;
    let (profile, canonical_name, kind) = {
        let conn = state
            .store
            .connection
            .lock()
            .map_err(|_| CloudError::configuration("database lock poisoned"))?;
        crate::player::identity(&conn, &account, &body.identity_id)?
    };
    let differs_from_profile = body.entity_uuid.to_string() != profile;
    let verified_name = if differs_from_profile && kind == "official" {
        let proof = body
            .profile_name_proof
            .as_ref()
            .ok_or(CloudError::IdentityProfileMismatch)?;
        let profile_uuid =
            Uuid::parse_str(&profile).map_err(|_| CloudError::IdentityProfileMismatch)?;
        Some(
            crate::profile_proof::official_name(proof, profile_uuid)
                .await
                .ok_or(CloudError::IdentityProfileMismatch)?,
        )
    } else {
        None
    };
    let bound_name = if kind == "official" {
        verified_name.as_deref()
    } else {
        canonical_name.as_deref()
    };
    if differs_from_profile && bound_name.map(crate::player::offline_uuid) != Some(body.entity_uuid)
    {
        return Err(CloudError::IdentityProfileMismatch);
    }
    // The proof may have awaited the network. Re-read the live switch and clock
    // so a concurrent disable or expired invitation cannot publish an offer.
    let settings = state.runtime_config().peer_delivery;
    if !settings.mode.is_enabled() {
        return Err(CloudError::ProtocolUnsupported);
    }
    let now_ms = crate::visual::now_ms();
    let invitation_expiry_ms = invitation_expiry_ms(&body.invitation, now_ms)?;
    let expires_at_unix_ms =
        effective_expiry_ms(now_ms, settings.invite_ttl_seconds, invitation_expiry_ms);
    state.store.put_peer_offer(
        &body.identity_id,
        body.entity_uuid,
        &body.invitation,
        expires_at_unix_ms,
        now_ms,
        settings.max_offers_per_identity,
    )?;
    Ok(Json(json!({
        "peer_offer": PeerOfferReceipt {
            version: 1,
            expires_at_unix_ms,
            capabilities: vec![PEER_DELIVERY_CAPABILITY.to_owned()],
        }
    })))
}

pub async fn withdraw(
    State(state): State<AppState>,
    headers: HeaderMap,
    payload: Result<Json<WithdrawPeerOffer>, JsonRejection>,
) -> Result<Json<Value>, CloudError> {
    let account = authenticate(&state, &headers)?;
    let body = decode_request(payload)?;
    let withdrawn =
        state
            .store
            .withdraw_peer_offer(&account, &body.identity_id, body.entity_uuid)?;
    Ok(Json(json!({"ok": true, "withdrawn": withdrawn})))
}

pub(crate) fn migrate(conn: &Connection) -> Result<(), CloudError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS player_peer_offers (
            identity_id TEXT NOT NULL REFERENCES identities(identity_id) ON DELETE CASCADE,
            entity_uuid TEXT NOT NULL,
            invitation TEXT NOT NULL,
            expires_at_unix_ms INTEGER NOT NULL,
            updated_at_unix_ms INTEGER NOT NULL,
            PRIMARY KEY(identity_id, entity_uuid)
        );
        CREATE INDEX IF NOT EXISTS player_peer_offers_entity ON player_peer_offers(entity_uuid, expires_at_unix_ms);
        CREATE INDEX IF NOT EXISTS player_peer_offers_expiry ON player_peer_offers(expires_at_unix_ms);",
    )?;
    Ok(())
}

pub(crate) fn active_peer_offer(
    conn: &Connection,
    identity_id: &str,
    entity_uuid: Uuid,
    now_ms: i64,
) -> rusqlite::Result<Option<PeerOffer>> {
    conn.query_row(
        "SELECT invitation, expires_at_unix_ms FROM player_peer_offers
         WHERE identity_id=?1 AND entity_uuid=?2 AND expires_at_unix_ms>?3",
        params![identity_id, entity_uuid.to_string(), now_ms],
        |row| {
            Ok(PeerOffer::new(
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
            ))
        },
    )
    .optional()
}

impl CloudStore {
    /// Remove expired rows. Expired invitations are already ignored by every query.
    pub fn cleanup_expired_peer_offers(&self) -> Result<usize, CloudError> {
        self.cleanup_peer_offers_at(crate::visual::now_ms())
    }

    pub(crate) fn cleanup_peer_offers_at(&self, now_ms: i64) -> Result<usize, CloudError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| CloudError::configuration("database lock poisoned"))?;
        Ok(conn.execute(
            "DELETE FROM player_peer_offers WHERE expires_at_unix_ms<=?1",
            [now_ms],
        )?)
    }

    pub(crate) fn put_peer_offer(
        &self,
        identity_id: &str,
        entity_uuid: Uuid,
        invitation: &str,
        expires_at_unix_ms: i64,
        now_ms: i64,
        max_offers_per_identity: u64,
    ) -> Result<(), CloudError> {
        let mut conn = self
            .connection
            .lock()
            .map_err(|_| CloudError::configuration("database lock poisoned"))?;
        let tx = conn.transaction()?;
        // Cleanup and quota admission share the write transaction, so concurrent
        // publishers cannot oversubscribe one identity's short-lived budget.
        tx.execute(
            "DELETE FROM player_peer_offers WHERE expires_at_unix_ms<=?1",
            [now_ms],
        )?;
        let existing: Option<String> = tx
            .query_row(
                "SELECT entity_uuid FROM player_peer_offers
                 WHERE identity_id=?1 AND entity_uuid=?2",
                params![identity_id, entity_uuid.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if existing.is_none() {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM player_peer_offers WHERE identity_id=?1",
                [identity_id],
                |row| row.get(0),
            )?;
            if count.max(0) as u64 >= max_offers_per_identity {
                return Err(CloudError::RateLimited);
            }
        }
        tx.execute(
            "INSERT INTO player_peer_offers(identity_id,entity_uuid,invitation,expires_at_unix_ms,updated_at_unix_ms)
             VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(identity_id,entity_uuid) DO UPDATE SET invitation=excluded.invitation,
             expires_at_unix_ms=excluded.expires_at_unix_ms,updated_at_unix_ms=excluded.updated_at_unix_ms",
            params![
                identity_id,
                entity_uuid.to_string(),
                invitation,
                expires_at_unix_ms,
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn withdraw_peer_offer(
        &self,
        account: &str,
        identity_id: &str,
        entity_uuid: Uuid,
    ) -> Result<bool, CloudError> {
        let conn = self
            .connection
            .lock()
            .map_err(|_| CloudError::configuration("database lock poisoned"))?;
        let owned: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM identities WHERE identity_id=?1 AND account_id=?2)",
            params![identity_id, account],
            |row| row.get(0),
        )?;
        if !owned {
            return Err(CloudError::IdentityNotVerified);
        }
        let changed = conn.execute(
            "DELETE FROM player_peer_offers WHERE identity_id=?1 AND entity_uuid=?2",
            params![identity_id, entity_uuid.to_string()],
        )?;
        Ok(changed != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invitation(expiry_seconds: i64, minor: u8, endpoints: &[&[u8]]) -> String {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&INVITATION_MAGIC.to_be_bytes());
        bytes.push(INVITATION_MAJOR);
        bytes.push(minor);
        bytes.extend_from_slice(&[7u8; 16]);
        bytes.extend_from_slice(&expiry_seconds.to_be_bytes());
        bytes.extend_from_slice(&[9u8; 32]);
        bytes.extend_from_slice(&[11u8; 32]);
        bytes.push(endpoints.len() as u8);
        for endpoint in endpoints {
            bytes.extend_from_slice(&(endpoint.len() as u16).to_be_bytes());
            bytes.extend_from_slice(endpoint);
        }
        format!(
            "{INVITATION_PREFIX}{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        )
    }

    #[test]
    fn accepts_only_live_canonical_bounded_invitation_v1_3() {
        let empty_endpoints: &[&[u8]] = &[];
        let safe_endpoint: &[u8] = b"host:1";
        let blank_endpoint: &[&[u8]] = &[b"" as &[u8]];
        let oversized_endpoint: &[&[u8]] = &[b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"];
        let invalid_endpoint: &[&[u8]] = &[b"bad host:1"];
        // Coerce each element explicitly: array-repeat expressions retain their inner array type.
        let too_many_endpoints: Vec<&[u8]> = vec![safe_endpoint; INVITATION_ENDPOINTS + 1];
        let now_ms = 1_800_000_000_000;
        let expiry = now_ms / 1000 + 60;
        let valid = invitation(expiry, INVITATION_MINOR, &[b"127.0.0.1:26437"]);
        assert_eq!(invitation_expiry_ms(&valid, now_ms).unwrap(), expiry * 1000);
        assert_eq!(
            invitation_expiry_ms(&invitation(expiry, 4, &[b"host:1"]), now_ms)
                .unwrap_err()
                .to_string(),
            "invalid metadata: invalid or expired peer invitation"
        );
        for text in [
            invitation(now_ms / 1000, INVITATION_MINOR, &[b"host:1"]),
            invitation(expiry, INVITATION_MINOR, empty_endpoints),
            invitation(expiry, INVITATION_MINOR, blank_endpoint),
            invitation(expiry, INVITATION_MINOR, oversized_endpoint),
            invitation(expiry, INVITATION_MINOR, invalid_endpoint),
            invitation(expiry, INVITATION_MINOR, &too_many_endpoints),
            format!("{valid}="),
            format!("{valid}AAAA"),
            format!("x{valid}"),
            "spm-peer:".to_owned(),
            "x".repeat(INVITATION_BYTES + 1),
        ] {
            assert!(invitation_expiry_ms(&text, now_ms).is_err());
        }
        assert!(invitation_expiry_ms("spm-peer:not-base64!", now_ms).is_err());
        let mut huge = invitation(expiry, INVITATION_MINOR, &[b"host:1"]);
        huge.push_str(&"A".repeat(INVITATION_BYTES));
        assert!(invitation_expiry_ms(&huge, now_ms).is_err());
    }

    #[test]
    fn offer_expiry_is_capped_by_both_ttl_and_invitation() {
        assert_eq!(effective_expiry_ms(1_000, 60, 100_000), 61_000);
        assert_eq!(effective_expiry_ms(1_000, 60, 30_000), 30_000);
    }
}
