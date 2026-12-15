use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize)]
pub struct InstanceResponse {
    pub instance_id: String,
    pub origin: String,
    pub websocket_origin: String,
    pub protocol: String,
    pub capabilities: Vec<String>,
    pub auth: InstanceAuth,
    pub limits: Limits,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_delivery: Option<crate::peer_delivery::PeerDeliverySettings>,
}

#[derive(Clone, Debug, Serialize)]
pub struct InstanceAuth {
    pub password_login: bool,
    pub game_identity_login: bool,
    pub game_identity_link: bool,
    pub self_registration: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Limits {
    pub max_entity_query_count: usize,
    pub max_visual_state_bytes: usize,
    pub max_visual_variables: usize,
    pub max_message_bytes: usize,
    pub max_snapshot_bytes: usize,
    pub max_snapshot_chunk_bytes: usize,
    pub max_asset_bytes: u64,
    pub max_subscriptions: usize,
    pub heartbeat_interval_seconds: u64,
    pub heartbeat_ttl_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AssetSummary {
    pub asset_id: String,
    pub revision: u64,
    pub name: String,
    pub format: String,
    pub raw_sha256: String,
    pub byte_length: u64,
    #[serde(default = "private_asset_visibility")]
    pub visibility: String,
    /// Relative URL of the cached 512×512 preview, present only when ready.
    #[serde(default)]
    pub thumbnail: Option<String>,
    /// `ready`, `pending` or `failed`; absent rows predate thumbnail generation.
    #[serde(default)]
    pub thumbnail_status: Option<String>,
}

impl AssetSummary {
    /// Fills the derived thumbnail fields from the row's raw columns.
    ///
    /// The wire contract has exactly three states (`ready`, `pending`, `failed`),
    /// so a NULL status — every row that predates thumbnail generation, plus every
    /// fresh upload — is reported as `pending`: it is queued work, not a failure.
    /// A `ready` row whose bytes are missing degrades to `pending` rather than
    /// advertising a URL that would 404.
    ///
    /// The URL mirrors visibility: PUBLIC assets are served by the anonymous
    /// CDN-cacheable route, PRIVATE ones by the authenticated route so an owner
    /// still sees previews of their own models.
    pub fn with_thumbnail(
        mut self,
        thumbnail_sha256: Option<String>,
        thumbnail_status: Option<String>,
    ) -> Self {
        let ready = thumbnail_status.as_deref() == Some("ready") && thumbnail_sha256.is_some();
        self.thumbnail = ready.then(|| {
            let prefix = if self.visibility == "PUBLIC" {
                "/v1/public/assets"
            } else {
                "/v1/assets"
            };
            format!(
                "{prefix}/{}/revisions/{}/thumbnail",
                crate::api::path_segment(&self.asset_id),
                self.revision
            )
        });
        self.thumbnail_status = Some(if ready {
            "ready".to_owned()
        } else if thumbnail_status.as_deref() == Some("failed") {
            "failed".to_owned()
        } else {
            "pending".to_owned()
        });
        self
    }
}

fn private_asset_visibility() -> String {
    "PRIVATE".to_owned()
}

#[derive(Clone, Debug, Deserialize)]
pub struct AssetVisibilityUpdate {
    pub visibility: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct UploadOperation {
    pub operation_id: String,
    pub status: String,
    pub asset_id: String,
    pub revision: Option<u64>,
    pub raw_sha256: Option<String>,
    pub byte_length: Option<u64>,
    pub error_code: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AssetAclEntry {
    pub account_id: String,
    pub permission: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AssetAclUpdate {
    pub account_id: String,
    pub permission: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateScope {
    pub scope_id: String,
    pub name: String,
    pub world_epoch: String,
    #[serde(default)]
    pub offline_policy: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScopeSummary {
    pub scope_id: String,
    pub tenant_id: String,
    pub name: String,
    pub world_epoch: String,
    pub offline_policy: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScopeAclEntry {
    pub account_id: String,
    pub role: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ScopeAclUpdate {
    pub account_id: String,
    pub role: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountSummary {
    pub account_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateAccount {
    pub account_id: String,
    pub password: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LoginRequest {
    pub account_id: String,
    pub password: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_in_seconds: u64,
    pub refresh_expires_in_seconds: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct IdentitySummary {
    pub identity_id: String,
    pub account_id: String,
    pub identity: String,
    pub display_name: String,
    pub verification_status: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateIdentity {
    pub identity: String,
    pub display_name: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateIdentityChallenge {
    pub provider_id: String,
    pub username: String,
    pub profile_uuid: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct IdentityChallengeResponse {
    pub challenge_id: String,
    pub provider_id: String,
    pub server_id: String,
    pub expires_in_seconds: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct VerifyIdentityChallenge {
    pub challenge_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct IdentityProviderUpdate {
    pub provider_id: String,
    pub display_name: String,
    #[serde(default)]
    pub base_url: String,
    pub enabled: bool,
    #[serde(default)]
    pub session_path: Option<String>,
    #[serde(default)]
    pub has_joined_url: Option<String>,
    #[serde(default)]
    pub authenticate_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OfflineBindingRequest {
    pub scope_id: String,
    pub world_epoch: String,
    pub identity_id: String,
    pub target_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScopedIdentityBindingSummary {
    pub binding_id: String,
    pub account_id: String,
    pub identity_id: String,
    pub target_id: String,
    pub scope_id: String,
    pub world_epoch: String,
    pub entity_uuid: String,
    pub verification_method: String,
    pub status: String,
    pub approved_by: Option<String>,
    pub revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_display_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClaimCodeRequest {
    pub world_epoch: String,
    pub entity_uuid: String,
    pub expires_in_seconds: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ClaimCodeResponse {
    pub code: String,
    pub scope_id: String,
    pub world_epoch: String,
    pub target_id: String,
    pub entity_uuid: String,
    pub expires_in_seconds: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RedeemClaimCode {
    pub code: String,
    pub identity_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RevokeClaimCode {
    pub code: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AuditEntry {
    pub event_id: String,
    pub actor_account_id: String,
    pub action: String,
    pub scope_id: Option<String>,
    pub target_id: Option<String>,
    pub subject_id: Option<String>,
    pub details: serde_json::Value,
    pub created_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct OfflineBindingApproval {
    pub status: String,
    pub expected_revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppearanceUpdate {
    pub request_id: String,
    pub expected_revision: u64,
    pub asset_id: Option<String>,
    pub asset_revision: Option<u64>,
    pub raw_sha256: Option<String>,
    pub texture_id: Option<String>,
    pub scale: Option<f32>,
    pub disabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppearanceState {
    pub target_id: String,
    pub revision: u64,
    pub asset_id: Option<String>,
    pub asset_revision: Option<u64>,
    pub raw_sha256: Option<String>,
    pub texture_id: Option<String>,
    pub scale: Option<f32>,
    pub disabled: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnimationUpdate {
    pub request_id: String,
    pub expected_revision: u64,
    pub channel: String,
    pub action: String,
    pub animation_key: String,
    pub lease_ttl_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnimationState {
    pub target_id: String,
    pub revision: u64,
    pub channel: String,
    pub action: String,
    pub animation_key: String,
    pub expires_at_unix_ms: i64,
    pub lease_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreateTarget {
    pub scope_id: String,
    pub target_id: Option<String>,
    pub kind: TargetKind,
    pub display_name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct TargetSummary {
    pub target_id: String,
    pub scope_id: String,
    pub kind: TargetKind,
    pub display_name: String,
    pub revision: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct EntityBindingSummary {
    pub binding_id: String,
    pub scope_id: String,
    pub world_epoch: String,
    pub entity_uuid: String,
    pub entity_kind: String,
    pub target_id: String,
    pub observation_state: String,
    pub last_seen_at: Option<String>,
    pub revision: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RegisterEntityBinding {
    pub world_epoch: String,
    pub entity_uuid: String,
    pub entity_kind: String,
    pub target_id: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ObserveEntityBinding {
    pub world_epoch: String,
    pub observation_state: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct AclEntry {
    pub account_id: String,
    pub role: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AclUpdate {
    pub account_id: String,
    pub role: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TargetKind {
    Player,
    Dummy,
    Maid,
    FakePlayer,
    Vehicle,
}

impl CreateTarget {
    pub fn id(&self) -> String {
        self.target_id
            .clone()
            .unwrap_or_else(|| format!("target_{}", Uuid::new_v4().simple()))
    }
}
