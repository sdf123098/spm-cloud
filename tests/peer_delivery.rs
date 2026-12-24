use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use base64::Engine;
use serde_json::{Value, json};
use spm_cloud::{
    api::{AppState, router},
    config_file::{Environment, LoadedConfig},
    models::LoginRequest,
};
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER_TOKEN: &str = "peer-delivery-owner-token";
const OBSERVER_PASSWORD: &str = "peer-delivery-observer-password";

fn open_state(dir: &Path) -> AppState {
    let file = dir.join("config.json");
    let loaded = LoadedConfig::load_with(Some(&file), dir, &Environment::new()).unwrap();
    let store = spm_cloud::CloudStore::open(&loaded.cloud).unwrap();
    let state = AppState::new(loaded.cloud.clone(), store);
    state.initialize_settings(&loaded);
    state
}

fn setup(peer_delivery: Option<Value>) -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("token.txt"), OWNER_TOKEN).unwrap();
    let mut config = json!({"auth":{"bootstrap_access_token_file":"token.txt"}});
    if let Some(peer_delivery) = peer_delivery {
        config["peer_delivery"] = peer_delivery;
    }
    std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
    let state = open_state(dir.path());
    (dir, state)
}

async fn call_with_version(
    state: &AppState,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
    version: Option<&str>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(version) = version {
        builder = builder.header("x-spm-client-version", version);
    }
    let request = if let Some(body) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let response = router(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn call(
    state: &AppState,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> (StatusCode, Value) {
    call_with_version(state, method, path, body, token, None).await
}

async fn set_peer_delivery(state: &AppState, mode: &str, ttl: u64, max: u64) -> Value {
    let (status, current) = call(state, "GET", "/admin/api/config", None, Some(OWNER_TOKEN)).await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let mut config = current["config"].clone();
    config["peer_delivery"] = json!({
        "mode": mode,
        "invite_ttl_seconds": ttl,
        "max_offers_per_identity": max
    });
    let (status, saved) = call(
        state,
        "PUT",
        "/admin/api/config",
        Some(json!({"config":config,"revision":current["revision"]})),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    saved
}

struct RunningCloud(Child);

impl Drop for RunningCloud {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Request-owned executable with the real HTTP listener and maintenance loop.
fn start_cloud(dir: &Path, bind: std::net::SocketAddr) -> (RunningCloud, String) {
    let config_path = dir.join("config.json");
    let mut config: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    config["instance"]["bind"] = json!(bind.to_string());
    std::fs::write(&config_path, config.to_string()).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_spm-cloud"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("SPM_CLOUD_") || key == "RUST_LOG" {
            command.env_remove(key);
        }
    }
    let child = command
        .arg("--config")
        .arg(&config_path)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (RunningCloud(child), format!("http://{bind}"))
}

async fn call_listener(
    client: &reqwest::Client,
    origin: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let mut request = client.request(method, format!("{origin}{path}"));
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

async fn wait_for_cleared_offers(state: &AppState) {
    let cleanup_started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    loop {
        if db_count(state, "SELECT COUNT(*) FROM player_peer_offers") == 0 {
            break;
        }
        assert!(
            cleanup_started.saturating_add(2_500)
                >= SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            "expired rows must be swept by the server maintenance loop"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// Independent fixture for the bounded PeerInvitation 1.3 binary wire shape.
fn invitation_until(expiry_seconds: i64, minor: u8) -> String {
    let endpoint = b"127.0.0.1:26437";
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0x5350_4931u32.to_be_bytes());
    bytes.push(1);
    bytes.push(minor);
    bytes.extend_from_slice(&[7u8; 16]);
    bytes.extend_from_slice(&expiry_seconds.to_be_bytes());
    bytes.extend_from_slice(&[9u8; 32]);
    bytes.extend_from_slice(&[11u8; 32]);
    bytes.push(1);
    bytes.extend_from_slice(&(endpoint.len() as u16).to_be_bytes());
    bytes.extend_from_slice(endpoint);
    format!(
        "spm-peer:{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn invitation() -> String {
    invitation_until(now_seconds() + 3600, 3)
}

struct Players {
    publisher_uuid: Uuid,
    observer_token: String,
    observer_uuid: Uuid,
}

async fn players(state: &AppState) -> Players {
    let publisher_uuid = Uuid::new_v4();
    let observer_uuid = Uuid::new_v4();
    let db = rusqlite::Connection::open(&state.runtime_config().database_path).unwrap();
    db.execute(
        "INSERT OR REPLACE INTO identities(identity_id,account_id,identity_kind,profile_uuid,display_name,verified)
         VALUES ('publisher',?1,'official',?2,'Publisher',1)",
        rusqlite::params![state.runtime_config().bootstrap_account_id, publisher_uuid.to_string()],
    )
    .unwrap();
    drop(db);
    state
        .store
        .create_account("observer", OBSERVER_PASSWORD)
        .unwrap();
    let observer_token = state
        .store
        .issue_session(&LoginRequest {
            account_id: "observer".into(),
            password: OBSERVER_PASSWORD.into(),
        })
        .unwrap()
        .access_token;
    let (status, published) = call(
        state,
        "PUT",
        "/v1/players/me/appearance",
        Some(json!({
            "identity_id":"publisher",
            "entity_uuid":publisher_uuid,
            "expected_revision":0,
            "asset_id":null
        })),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{published}");
    assert_eq!(published["revision"], 1);
    Players {
        publisher_uuid,
        observer_token,
        observer_uuid,
    }
}

fn offer_body(publisher_uuid: Uuid, invitation: &str) -> Value {
    json!({
        "identity_id":"publisher",
        "entity_uuid":publisher_uuid,
        "invitation":invitation
    })
}

async fn query(state: &AppState, token: &str, ids: &[Uuid]) -> (StatusCode, Value) {
    call(
        state,
        "POST",
        "/v1/players/appearances/query",
        Some(json!({"entity_uuids":ids})),
        Some(token),
    )
    .await
}

fn db_count(state: &AppState, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(&state.runtime_config().database_path).unwrap();
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[tokio::test]
async fn default_off_keeps_instance_query_and_registration_unchanged() {
    let (_dir, state) = setup(None);
    assert_eq!(
        serde_json::to_value(&state.runtime_config().peer_delivery).unwrap(),
        json!({"mode":"off","invite_ttl_seconds":60,"max_offers_per_identity":4})
    );
    let (status, instance) = call(&state, "GET", "/v1/instance", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(instance.get("peer_delivery").is_none(), "{instance}");
    assert!(
        !instance["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "peer_delivery_v1")
    );
    let players = players(&state).await;
    let invitation = invitation();
    let (status, response) =
        query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["entries"][0]["revision"], 1);
    assert!(response["entries"][0].get("peer_offer").is_none());
    let (status, rejected) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &invitation)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{rejected}");
    assert_eq!(rejected["code"], "PROTOCOL_UNSUPPORTED");
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        0
    );
}

#[tokio::test]
async fn hot_updates_gate_capability_offer_field_and_presence_heartbeat() {
    let (_dir, state) = setup(None);
    let players = players(&state).await;

    set_peer_delivery(&state, "prefer_peer", 60, 4).await;
    let (status, instance) = call(&state, "GET", "/v1/instance", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        instance["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("peer_delivery_v1"))
    );
    assert_eq!(
        instance["peer_delivery"],
        json!({"mode":"prefer_peer","invite_ttl_seconds":60,"max_offers_per_identity":4})
    );

    let invitation = invitation();
    let (status, receipt) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &invitation)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let received_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    assert_eq!(receipt["peer_offer"]["version"], 1);
    assert_eq!(
        receipt["peer_offer"]["capabilities"],
        json!(["peer_delivery_v1"])
    );
    assert!(!receipt.to_string().contains(&invitation));
    let expiry = receipt["peer_offer"]["expires_at_unix_ms"]
        .as_i64()
        .unwrap();
    assert!(expiry > now_seconds() * 1000);
    let second_slack_ms = received_at_ms - now_seconds() * 1000;
    assert!(
        expiry <= received_at_ms + 60_000,
        "{expiry} {received_at_ms}"
    );
    assert!(expiry >= received_at_ms + 60_000 - second_slack_ms);

    // A 2.4-era query shape/header ignores the additive field while retaining
    // the existing revision, null selection and publisher metadata.
    let (status, response) = call_with_version(
        &state,
        "POST",
        "/v1/players/appearances/query",
        Some(json!({"entity_uuids":[players.publisher_uuid, players.observer_uuid]})),
        Some(&players.observer_token),
        Some("2.4.0"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let entry = &response["entries"][0];
    assert_eq!(entry["entity_uuid"], players.publisher_uuid.to_string());
    assert_eq!(entry["revision"], 1);
    assert!(entry["selection"].is_null());
    assert_eq!(entry["identity_kind"], "VERIFIED");
    assert_eq!(entry["discovery_status"], "ACTIVE");
    assert_eq!(entry["peer_offer"]["version"], 1);
    assert_eq!(entry["peer_offer"]["invitation"], invitation);
    assert_eq!(entry["peer_offer"]["expires_at_unix_ms"], expiry);
    assert_eq!(
        entry["peer_offer"]["capabilities"],
        json!(["peer_delivery_v1"])
    );
    // Querying another entity never copies the publisher's offer to it.
    let other = &response["entries"][1];
    assert_eq!(other["entity_uuid"], players.observer_uuid.to_string());
    assert!(other.get("peer_offer").is_none());
    assert_eq!(db_count(&state, "SELECT COUNT(*) FROM assets"), 0);

    // Offers ride the appearance presence heartbeat: stale presence hides the
    // offer, and the next heartbeat restores it without storing model bytes.
    rusqlite::Connection::open(&state.runtime_config().database_path)
        .unwrap()
        .execute("UPDATE player_appearances SET updated_at=0", [])
        .unwrap();
    let (status, stale) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert_eq!(status, StatusCode::OK, "{stale}");
    assert!(stale["entries"][0].get("peer_offer").is_none());
    let (status, heartbeat) = call(
        &state,
        "PUT",
        "/v1/players/me/appearance",
        Some(json!({
            "identity_id":"publisher",
            "entity_uuid":players.publisher_uuid,
            "expected_revision":1,
            "asset_id":null
        })),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{heartbeat}");
    assert_eq!(heartbeat["revision"], 2);
    // Keep the fresh presence timestamp intact while the heartbeat republishes its offer.
    let refreshed_invitation = invitation_until(now_seconds() + 1800, 3);
    let (status, receipt) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &refreshed_invitation)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let (_, refreshed) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert_eq!(
        refreshed["entries"][0]["peer_offer"]["invitation"],
        refreshed_invitation
    );

    set_peer_delivery(&state, "off", 60, 4).await;
    let (_, instance) = call(&state, "GET", "/v1/instance", None, None).await;
    assert!(instance.get("peer_delivery").is_none());
    assert!(
        !instance["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "peer_delivery_v1")
    );
    let (_, hidden) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert!(hidden["entries"][0].get("peer_offer").is_none());
    let (status, rejected) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &invitation)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{rejected}");
    assert_eq!(rejected["code"], "PROTOCOL_UNSUPPORTED");
    // Withdrawal remains idempotent after the switch is turned off.
    let (status, withdrawn) = call(
        &state,
        "DELETE",
        "/v1/players/me/peer-offer",
        Some(json!({"identity_id":"publisher","entity_uuid":players.publisher_uuid})),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{withdrawn}");
    assert_eq!(withdrawn["withdrawn"], true);
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        0
    );
}

#[tokio::test]
async fn registration_requires_ownership_and_strict_live_bounded_invitation() {
    let (_dir, state) = setup(Some(json!({"mode":"prefer_peer"})));
    let players = players(&state).await;
    let valid = invitation();

    let (status, _) = query(&state, "not-a-token", &[players.publisher_uuid]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    for (token, body, expected) in [
        (
            None,
            offer_body(players.publisher_uuid, &valid),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Some(players.observer_token.as_str()),
            offer_body(players.publisher_uuid, &valid),
            StatusCode::FORBIDDEN,
        ),
        (
            Some(OWNER_TOKEN),
            json!({
                "identity_id":"publisher",
                "entity_uuid":Uuid::new_v4(),
                "invitation":valid
            }),
            StatusCode::FORBIDDEN,
        ),
        (
            Some(OWNER_TOKEN),
            json!({
                "identity_id":"publisher",
                "entity_uuid":players.publisher_uuid,
                "invitation":valid,
                "extra":true
            }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let (status, error) = call(
            &state,
            "PUT",
            "/v1/players/me/peer-offer",
            Some(body),
            token,
        )
        .await;
        assert_eq!(status, expected, "{error}");
        if expected != StatusCode::BAD_REQUEST {
            assert!(!error.to_string().contains(&valid));
        }
    }
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        0
    );

    let expired = invitation_until(now_seconds() - 1, 3);
    let wrong_minor = invitation_until(now_seconds() + 3600, 4);
    let oversized = format!("{}A", "x".repeat(8192));
    for invalid in [
        valid.replacen("spm-peer:", "spm-room:", 1),
        valid.trim_end_matches('A').to_owned() + "!",
        valid[..valid.len() - 4].to_owned(),
        expired,
        wrong_minor,
        oversized,
    ] {
        let (status, error) = call(
            &state,
            "PUT",
            "/v1/players/me/peer-offer",
            Some(offer_body(players.publisher_uuid, &invalid)),
            Some(OWNER_TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
        assert_eq!(error["code"], "INVALID_METADATA");
        let text = error.to_string();
        assert!(!text.contains(&valid));
        assert!(!text.contains(&invalid));
        assert!(!text.contains(&invalid[invalid.len().saturating_sub(32)..]));
    }
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        0
    );

    let (status, receipt) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &valid)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert!(!receipt.to_string().contains(&valid));
    let (_, admin) = call(&state, "GET", "/admin/api/config", None, Some(OWNER_TOKEN)).await;
    assert!(!admin.to_string().contains(&valid));
    let db = rusqlite::Connection::open(&state.runtime_config().database_path).unwrap();
    let audits: String = db
        .query_row(
            "SELECT COALESCE(group_concat(details_json),'') FROM audit_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!audits.contains(&valid));
    assert_eq!(db_count(&state, "SELECT COUNT(*) FROM assets"), 0);

    let (status, error) = call(
        &state,
        "DELETE",
        "/v1/players/me/peer-offer",
        Some(json!({"identity_id":"publisher","entity_uuid":players.publisher_uuid})),
        Some(&players.observer_token),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{error}");
    let (_, still_present) =
        query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert_eq!(
        still_present["entries"][0]["peer_offer"]["invitation"],
        valid
    );

    let (status, wrong_entity) = call(
        &state,
        "DELETE",
        "/v1/players/me/peer-offer",
        Some(json!({"identity_id":"publisher","entity_uuid":players.observer_uuid})),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{wrong_entity}");
    assert_eq!(wrong_entity["withdrawn"], false);
    let (_, still_present) =
        query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert!(still_present["entries"][0].get("peer_offer").is_some());

    for expected in [true, false] {
        let (status, withdrawn) = call(
            &state,
            "DELETE",
            "/v1/players/me/peer-offer",
            Some(json!({"identity_id":"publisher","entity_uuid":players.publisher_uuid})),
            Some(OWNER_TOKEN),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{withdrawn}");
        assert_eq!(withdrawn["withdrawn"], expected);
    }
    let (_, withdrawn) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert!(withdrawn["entries"][0].get("peer_offer").is_none());
}

#[tokio::test]
async fn offer_expiry_honors_invitation_ttl_caps_cleans_and_survives_restart_until_expiry() {
    let (dir, state) = setup(Some(json!({
        "mode":"prefer_peer",
        "invite_ttl_seconds":60,
        "max_offers_per_identity":4
    })));
    let (_cloud, origin) = start_cloud(dir.path(), state.runtime_config().bind_addr);
    let client = reqwest::Client::new();
    let mut ready = false;
    for _ in 0..80 {
        if client
            .get(format!("{origin}/v1/instance"))
            .send()
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ready,
        "test-owned server must bind its configured loopback listener"
    );
    let players = players(&state).await;
    // Leave headroom past the 1-second timestamp boundary so PUT and the live query
    // cannot expire before completing on loaded CI runners.
    let short_expiry = now_seconds() + 3;
    let short = invitation_until(short_expiry, 3);
    let (status, receipt) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &short)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    assert_eq!(
        receipt["peer_offer"]["expires_at_unix_ms"],
        json!(short_expiry * 1000)
    );
    let (_, live) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
    assert_eq!(live["entries"][0]["peer_offer"]["invitation"], short);
    let expiry_ms = short_expiry * 1000;
    let now_ms = now_seconds() * 1000;
    if expiry_ms > now_ms {
        tokio::time::sleep(Duration::from_millis((expiry_ms - now_ms) as u64)).await;
    }
    loop {
        let (_, expired) = query(&state, &players.observer_token, &[players.publisher_uuid]).await;
        if expired["entries"][0].get("peer_offer").is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_for_cleared_offers(&state).await;

    // The live listener owns its runtime configuration. Change its policy through
    // its authenticated admin API rather than mutating only the test's AppState.
    let (status, current) = call_listener(
        &client,
        &origin,
        reqwest::Method::GET,
        "/admin/api/config",
        None,
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let mut requested = current["config"].clone();
    requested["peer_delivery"] =
        json!({"mode":"prefer_peer","invite_ttl_seconds":1,"max_offers_per_identity":4});
    let (status, saved) = call_listener(
        &client,
        &origin,
        reqwest::Method::PUT,
        "/admin/api/config",
        Some(json!({"config":requested,"revision":current["revision"]})),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert!(
        saved["applied_fields"]
            .as_array()
            .unwrap()
            .contains(&json!("peer_delivery.invite_ttl_seconds"))
    );
    let before_register = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let long_lived = invitation();
    let (status, receipt) = call_listener(
        &client,
        &origin,
        reqwest::Method::PUT,
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &long_lived)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    let after_register = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let expires = receipt["peer_offer"]["expires_at_unix_ms"]
        .as_i64()
        .unwrap();
    let (status, instance) = call_listener(
        &client,
        &origin,
        reqwest::Method::GET,
        "/v1/instance",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{instance}");
    assert_eq!(instance["peer_delivery"]["invite_ttl_seconds"], 1);
    assert!(expires > after_register);
    assert!(
        expires <= after_register + 1000,
        "{expires} {after_register}"
    );
    assert!(
        expires >= before_register + 1000,
        "{expires} {before_register}"
    );
    let now_ms = now_seconds() * 1000;
    if expires > now_ms {
        tokio::time::sleep(Duration::from_millis((expires - now_ms) as u64)).await;
    }
    loop {
        let (status, expired) = call_listener(
            &client,
            &origin,
            reqwest::Method::POST,
            "/v1/players/appearances/query",
            Some(json!({"entity_uuids":[players.publisher_uuid]})),
            Some(&players.observer_token),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{expired}");
        if expired["entries"][0].get("peer_offer").is_none() {
            break;
        }
        // One-second server sweeps may start just before the stored millisecond expires.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    wait_for_cleared_offers(&state).await;

    let (status, current) = call_listener(
        &client,
        &origin,
        reqwest::Method::GET,
        "/admin/api/config",
        None,
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{current}");
    let mut requested = current["config"].clone();
    requested["peer_delivery"] =
        json!({"mode":"prefer_peer","invite_ttl_seconds":60,"max_offers_per_identity":4});
    let (status, saved) = call_listener(
        &client,
        &origin,
        reqwest::Method::PUT,
        "/admin/api/config",
        Some(json!({"config":requested,"revision":current["revision"]})),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let invitation = invitation();
    let (status, _) = call(
        &state,
        "PUT",
        "/v1/players/me/peer-offer",
        Some(offer_body(players.publisher_uuid, &invitation)),
        Some(OWNER_TOKEN),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    drop(state);
    let restarted = open_state(dir.path());
    let (status, persisted) = query(
        &restarted,
        &players.observer_token,
        &[players.publisher_uuid],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{persisted}");
    assert_eq!(
        persisted["entries"][0]["peer_offer"]["invitation"],
        invitation
    );
}

#[tokio::test]
async fn per_identity_offer_quota_is_live_and_replacing_own_offer_does_not_consume_new_slots() {
    let (_dir, state) = setup(Some(json!({
        "mode":"prefer_peer",
        "invite_ttl_seconds":60,
        "max_offers_per_identity":1
    })));
    let profile = Uuid::new_v4();
    let name = "QuotaPlayer";
    let offline_entity = spm_cloud::player::offline_uuid(name);
    {
        let db = rusqlite::Connection::open(&state.runtime_config().database_path).unwrap();
        db.execute(
            "INSERT INTO identities(identity_id,account_id,identity_kind,profile_uuid,display_name,verified)
             VALUES ('quota-identity','account_local','yggdrasil',?1,?2,1)",
            rusqlite::params![profile.to_string(), name],
        )
        .unwrap();
        db.execute(
            "INSERT INTO player_canonical_names(identity_id,name) VALUES ('quota-identity',?1)",
            [name],
        )
        .unwrap();
    }
    let put = |entity: Uuid, invitation: String| {
        let state = &state;
        async move {
            call(
                state,
                "PUT",
                "/v1/players/me/peer-offer",
                Some(json!({
                    "identity_id":"quota-identity",
                    "entity_uuid":entity,
                    "invitation":invitation
                })),
                Some(OWNER_TOKEN),
            )
            .await
        }
    };
    let (status, first) = put(profile, invitation()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, replaced) = put(profile, invitation()).await;
    assert_eq!(status, StatusCode::OK, "{replaced}");
    let (status, rejected) = put(offline_entity, invitation()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{rejected}");
    assert_eq!(rejected["code"], "RATE_LIMITED");
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        1
    );
    set_peer_delivery(&state, "prefer_peer", 60, 2).await;
    let (status, second) = put(offline_entity, invitation()).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(
        db_count(&state, "SELECT COUNT(*) FROM player_peer_offers"),
        2
    );
}
