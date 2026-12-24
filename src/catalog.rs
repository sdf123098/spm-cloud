//! Cursor discovery contract shared with the official Cloud.
use crate::{
    api::{AppState, authenticate},
    error::CloudError,
    models::AssetSummary,
};
use axum::{
    Json,
    extract::{Query, State},
    http::HeaderMap,
};
use rusqlite::types::Value as SqlValue;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
pub struct CatalogQuery {
    scope: Option<String>,
    q: Option<String>,
    after: Option<String>,
    limit: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(input): Query<CatalogQuery>,
) -> Result<Json<Value>, CloudError> {
    let account = authenticate(&state, &headers)?;
    let scope = input
        .scope
        .as_deref()
        .unwrap_or("accessible")
        .trim()
        .to_ascii_lowercase();
    if !matches!(scope.as_str(), "mine" | "shared" | "public" | "accessible") {
        return Err(CloudError::invalid_metadata("invalid asset scope"));
    }
    let query: String = input
        .q
        .as_deref()
        .unwrap_or("")
        .trim()
        .chars()
        .take(128)
        .collect();
    if scope == "public" && query.is_empty() {
        return Err(CloudError::SearchRequired);
    }
    let limit = input
        .limit
        .as_deref()
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(40)
        .clamp(1, 80);
    let after = input.after.unwrap_or_default();
    if after.len() > 1024 {
        return Err(CloudError::invalid_metadata("cursor is too long"));
    }
    let cache = state.catalog_cache.read().unwrap().clone();
    let epoch = {
        let conn = state
            .store
            .connection
            .lock()
            .map_err(|_| CloudError::configuration("database lock poisoned"))?;
        let external = conn.external_version()?;
        (conn.total_changes(), external)
    };
    let supports_figura = crate::protocol::request_supports_figura(&headers);
    let key = cache.key(&json!([
        account,
        scope,
        query,
        after,
        limit,
        epoch,
        supports_figura
    ]));
    if let Some(page) = cache.get(&key).await
        && cached_page_is_current(&state, &account, &scope, &page, supports_figura)?
    {
        return Ok(Json(page));
    }
    let page = load_page(
        &state,
        &account,
        &scope,
        &query,
        &after,
        limit,
        supports_figura,
    )?;
    cache.put(key, page.clone()).await;
    Ok(Json(page))
}

fn load_page(
    state: &AppState,
    account: &str,
    scope: &str,
    query: &str,
    after: &str,
    limit: i64,
    supports_figura: bool,
) -> Result<Value, CloudError> {
    // NFKC + lowercase happens once here; the stored `name_search` column uses the same
    // canonical form, so width/case/composition variants match each other. Asset ids and
    // formats remain displayed verbatim; their match uses the same normalized term.
    let terms = crate::search::search_terms(query);
    let conn = state
        .store
        .connection
        .lock()
        .map_err(|_| CloudError::configuration("database lock poisoned"))?;
    // Build the predicate from fixed SQL literals plus positional parameters: every
    // user term is a bound value, never interpolated SQL. Each term contributes one
    // containment group and terms are ANDed, so "女仆 和服" needs both substrings.
    let mut sql = String::from("SELECT a.asset_id,r.revision,r.name,r.format,r.raw_sha256,r.byte_length,a.visibility,a.owner_account_id,r.thumbnail_sha256,r.thumbnail_status
        FROM assets a JOIN available_asset_revisions r ON r.asset_id=a.asset_id AND r.revision=a.current_revision
        LEFT JOIN asset_acl acl ON acl.asset_id=a.asset_id AND acl.account_id=?1
        WHERE ((?2='mine' AND a.owner_account_id=?1)
            OR (?2='shared' AND a.owner_account_id<>?1 AND acl.permission IN ('use','discover','render_read'))
            OR (?2='public' AND a.visibility='PUBLIC')
            OR (?2='accessible' AND (a.visibility='PUBLIC' OR a.owner_account_id=?1 OR acl.permission IN ('manage','use','discover','render_read'))))");
    let mut values: Vec<SqlValue> = vec![
        SqlValue::Text(account.to_owned()),
        SqlValue::Text(scope.to_owned()),
    ];
    for term in &terms {
        let placeholder = values.len() + 1;
        values.push(SqlValue::Text(crate::search::contains_pattern(term)));
        sql.push_str(&format!(
            " AND (lower(a.asset_id) LIKE ?{placeholder} ESCAPE '!' OR r.name_search LIKE ?{placeholder} ESCAPE '!' OR lower(r.format) LIKE ?{placeholder} ESCAPE '!')"
        ));
    }
    let cursor_placeholder = values.len() + 1;
    sql.push_str(&format!(
        " AND (?{cursor_placeholder}='' OR a.asset_id>?{cursor_placeholder}) ORDER BY a.asset_id LIMIT ?{}",
        cursor_placeholder + 1
    ));
    values.push(SqlValue::Text(after.to_owned()));
    values.push(SqlValue::Integer(limit + 1));
    let mut statement = conn.prepare(&sql)?;
    let mut entries = statement
        .query_map(values, |r| {
            let owner: String = r.get(7)?;
            let raw_format: String = r.get(3)?;
            let format =
                crate::protocol::adapt_wire_format(&raw_format, supports_figura).to_owned();
            let mut entry = serde_json::to_value(
                AssetSummary {
                    asset_id: r.get(0)?,
                    revision: r.get::<_, i64>(1)? as u64,
                    name: r.get(2)?,
                    format,
                    raw_sha256: r.get(4)?,
                    byte_length: r.get::<_, i64>(5)? as u64,
                    visibility: r.get(6)?,
                    thumbnail: None,
                    thumbnail_status: None,
                }
                .with_thumbnail(r.get(8)?, r.get(9)?),
            )
            .expect("asset summary serializes");
            entry["owned"] = json!(owner == account);
            entry["owner_account_id"] = json!(owner);
            Ok(entry)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let more = entries.len() > limit as usize;
    entries.truncate(limit as usize);
    let cursor = if more {
        entries
            .last()
            .and_then(|e| e["asset_id"].as_str())
            .map(str::to_owned)
    } else {
        None
    };
    Ok(json!({"entries":entries,"next_cursor":cursor,"has_more":more,"scope":scope,"query":query}))
}

/// Cached directory rows never grant access. Recheck current visibility, ACL, revision and moderation in one bounded query.
fn cached_page_is_current(
    state: &AppState,
    account: &str,
    scope: &str,
    page: &Value,
    supports_figura: bool,
) -> Result<bool, CloudError> {
    let Some(entries) = page["entries"].as_array() else {
        return Ok(false);
    };
    if entries.len() > 80 {
        return Ok(false);
    }
    if entries.is_empty() {
        // An empty result is cheap to recompute. Never trust a cached empty page: an
        // upload from another process/connection must be visible immediately, not
        // hidden behind this instance's TTL.
        return Ok(false);
    }
    let mut parameters = vec![
        rusqlite::types::Value::Text(account.into()),
        rusqlite::types::Value::Text(scope.into()),
    ];
    for entry in entries {
        let Some(id) = entry["asset_id"].as_str() else {
            return Ok(false);
        };
        parameters.push(rusqlite::types::Value::Text(id.into()));
    }
    let placeholders = (3..parameters.len() + 1)
        .map(|n| format!("?{n}"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!("SELECT a.asset_id,r.revision,r.name,r.format,r.raw_sha256,r.byte_length,a.visibility,a.owner_account_id,r.thumbnail_sha256,r.thumbnail_status
        FROM assets a JOIN available_asset_revisions r ON r.asset_id=a.asset_id AND r.revision=a.current_revision
        LEFT JOIN asset_acl acl ON acl.asset_id=a.asset_id AND acl.account_id=?1
        WHERE a.asset_id IN ({placeholders}) AND ((?2='mine' AND a.owner_account_id=?1)
            OR (?2='shared' AND a.owner_account_id<>?1 AND acl.permission IN ('use','discover','render_read'))
            OR (?2='public' AND a.visibility='PUBLIC')
            OR (?2='accessible' AND (a.visibility='PUBLIC' OR a.owner_account_id=?1 OR acl.permission IN ('manage','use','discover','render_read'))))");
    let conn = state
        .store
        .connection
        .lock()
        .map_err(|_| CloudError::configuration("database lock poisoned"))?;
    let rows = conn
        .prepare(&sql)?
        .query_map(parameters, |r| {
            let id: String = r.get(0)?;
            let owner: String = r.get(7)?;
            let matches = entries
                .iter()
                .find(|entry| entry["asset_id"].as_str() == Some(id.as_str()))
                .is_some_and(|entry| {
                    let built: rusqlite::Result<Value> = (|| {
                        let raw_format: String = r.get(3)?;
                        let format =
                            crate::protocol::adapt_wire_format(&raw_format, supports_figura)
                                .to_owned();
                        let mut actual = serde_json::to_value(
                            AssetSummary {
                                asset_id: id,
                                revision: r.get::<_, i64>(1)? as u64,
                                name: r.get(2)?,
                                format,
                                raw_sha256: r.get(4)?,
                                byte_length: r.get::<_, i64>(5)? as u64,
                                visibility: r.get(6)?,
                                thumbnail: None,
                                thumbnail_status: None,
                            }
                            .with_thumbnail(r.get(8)?, r.get(9)?),
                        )
                        .expect("asset summary serializes");
                        actual["owned"] = json!(owner == account);
                        actual["owner_account_id"] = json!(owner);
                        Ok(actual)
                    })();
                    built.as_ref().is_ok_and(|actual| actual == entry)
                });
            Ok(matches)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.len() == entries.len() && rows.iter().all(|v| *v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderValue, header};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_SHA: AtomicU64 = AtomicU64::new(1);

    fn authenticated() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer bootstrap-secret"),
        );
        headers
    }

    async fn query_page(
        state: &AppState,
        headers: &HeaderMap,
        scope: &str,
        q: Option<&str>,
        after: Option<&str>,
        limit: Option<&str>,
    ) -> Result<Value, CloudError> {
        let input = CatalogQuery {
            scope: Some(scope.to_owned()),
            q: q.map(str::to_owned),
            after: after.map(str::to_owned),
            limit: limit.map(str::to_owned),
        };
        list(State(state.clone()), headers.clone(), Query(input))
            .await
            .map(|Json(page)| page)
    }

    fn ids(page: &Value) -> Vec<String> {
        page["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|entry| entry["asset_id"].as_str().expect("asset id").to_owned())
            .collect()
    }

    fn names(page: &Value) -> Vec<String> {
        page["entries"]
            .as_array()
            .expect("entries array")
            .iter()
            .map(|entry| entry["name"].as_str().expect("name").to_owned())
            .collect()
    }

    fn register_public(state: &AppState, account: &str, id: &str, name: &str, format: &str) {
        let path = state.store.object_path_for_sha(&format!("sha-{id}"));
        let sha = format!("{:064x}", NEXT_SHA.fetch_add(1, Ordering::Relaxed));
        state
            .store
            .register_asset_with_visibility(
                account,
                id,
                name,
                format,
                &sha,
                12,
                &path,
                None,
                Some("PUBLIC"),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn catalog_list_adapts_figura_format_for_legacy_and_240_without_cache_poisoning() {
        let (state, _dir) = crate::api::tests::test_state(false);
        let path = state.store.object_path_for_sha("sha-figura");
        state
            .store
            .register_asset(
                "account_local",
                "fig-cat-1",
                "FiguraCat",
                "figura",
                "sha-figura",
                12,
                &path,
            )
            .unwrap();

        let mut modern_headers = HeaderMap::new();
        modern_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer bootstrap-secret"),
        );
        modern_headers.insert("x-spm-client-version", HeaderValue::from_static("2.4.0"));
        let Json(modern_page) = list(
            State(state.clone()),
            modern_headers.clone(),
            Query(CatalogQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(modern_page["entries"][0]["format"], "figura");

        let mut legacy_headers = HeaderMap::new();
        legacy_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer bootstrap-secret"),
        );
        legacy_headers.insert("x-spm-client-version", HeaderValue::from_static("2.0.0"));
        let Json(legacy_page) = list(
            State(state.clone()),
            legacy_headers.clone(),
            Query(CatalogQuery::default()),
        )
        .await
        .unwrap();
        assert_eq!(legacy_page["entries"][0]["format"], "zip");

        let Json(modern_cached) =
            list(State(state), modern_headers, Query(CatalogQuery::default()))
                .await
                .unwrap();
        assert_eq!(modern_cached["entries"][0]["format"], "figura");
    }

    #[tokio::test]
    async fn search_matches_normalized_chinese_width_case_and_literal_wildcards() {
        let (state, _dir) = crate::api::tests::test_state(false);
        register_public(&state, "account_local", "asset_cn_a", "枫璃·女仆", "ysm");
        register_public(&state, "account_local", "asset_cn_b", "枫璃 和服", "ysm");
        register_public(
            &state,
            "account_local",
            "asset_cn_c",
            "海螺 女仆 和服",
            "ysm",
        );
        register_public(&state, "account_local", "asset_full", "ＡＢＣ模型", "ysm");
        register_public(&state, "account_local", "asset_half", "ABC模型", "ysm");
        register_public(&state, "account_local", "asset_localized", "aBC模型", "ysm");
        register_public(&state, "account_local", "asset_accent", "Étoile", "ysm");
        register_public(&state, "account_local", "asset_percent", "100%女仆", "ysm");
        register_public(&state, "account_local", "asset_underscore", "a_b", "ysm");
        register_public(&state, "account_local", "asset_escape", "a!b", "ysm");
        let headers = authenticated();
        let search = |q: &str| {
            let state = state.clone();
            let headers = headers.clone();
            let q = q.to_owned();
            async move {
                query_page(
                    &state,
                    &headers,
                    "public",
                    Some(q.as_str()),
                    None,
                    Some("80"),
                )
                .await
                .unwrap()
            }
        };

        // One and two-character Chinese substrings must match without an FTS tokenizer.
        assert_eq!(ids(&search("枫").await), vec!["asset_cn_a", "asset_cn_b"]);
        assert_eq!(ids(&search("枫璃").await), vec!["asset_cn_a", "asset_cn_b"]);
        assert_eq!(ids(&search("海螺").await), vec!["asset_cn_c"]);
        assert_eq!(ids(&search("璃·女").await), vec!["asset_cn_a"]);
        assert!(
            ids(&search("枫璃女仆").await).is_empty(),
            "a contiguous substring is still required"
        );

        // Whitespace-separated terms are ANDed; ASCII/full-width spaces normalize alike.
        assert_eq!(ids(&search("女仆 和服").await), vec!["asset_cn_c"]);
        assert_eq!(ids(&search("女仆　和服").await), vec!["asset_cn_c"]);
        assert_eq!(ids(&search("枫璃 女仆").await), vec!["asset_cn_a"]);
        assert!(ids(&search("海螺 枫璃").await).is_empty());
        assert_eq!(ids(&search("海螺 海螺").await), vec!["asset_cn_c"]);

        // NFKC folds full-width/half-width Latin and width of digits; original display names stay verbatim.
        for query in ["ABC", "abc", "ＡＢＣ", "ａｂｃ"] {
            assert_eq!(
                ids(&search(query).await),
                vec!["asset_full", "asset_half", "asset_localized"]
            );
        }
        let width_names = names(&search("ＡＢＣ").await);
        assert_eq!(width_names.first().map(String::as_str), Some("ＡＢＣ模型"));
        let ascii_names = names(&search("abc").await);
        assert_eq!(ascii_names.first().map(String::as_str), Some("ＡＢＣ模型"));
        assert_eq!(ids(&search("étoile").await), vec!["asset_accent"]);
        assert_eq!(ids(&search("E\u{0301}TOILE").await), vec!["asset_accent"]);

        // LIKE wildcards are literals. "%" alone / "_" alone must not act as match-all.
        assert_eq!(ids(&search("100%").await), vec!["asset_percent"]);
        assert_eq!(ids(&search("%女仆").await), vec!["asset_percent"]);
        assert_eq!(ids(&search("%").await), vec!["asset_percent"]);
        // Every test asset id contains a literal underscore, so "_" legitimately matches
        // them; "a_b" below proves the underscore is not acting as a one-character wildcard.
        assert!(
            ids(&search("_").await)
                .iter()
                .all(|id| id.starts_with("asset_"))
        );
        assert_eq!(ids(&search("a_b").await), vec!["asset_underscore"]);
        assert_eq!(ids(&search("a!b").await), vec!["asset_escape"]);
        assert_eq!(ids(&search("a!").await), vec!["asset_escape"]);
        assert_eq!(ids(&search("!").await), vec!["asset_escape"]);
    }

    #[tokio::test]
    async fn search_paginates_with_stable_cursor_and_public_private_scope() {
        let (state, _dir) = crate::api::tests::test_state(false);
        register_public(&state, "account_local", "asset_a", "女仆 一", "ysm");
        register_public(&state, "account_local", "asset_b", "女仆 二", "ysm");
        register_public(&state, "account_local", "asset_c", "女仆 三", "ysm");
        let headers = authenticated();

        let first = query_page(&state, &headers, "public", Some("女仆"), None, Some("2"))
            .await
            .unwrap();
        assert_eq!(first["scope"], "public");
        assert_eq!(first["query"], "女仆");
        assert_eq!(ids(&first), vec!["asset_a", "asset_b"]);
        assert_eq!(first["has_more"], true);
        assert_eq!(first["next_cursor"], "asset_b");
        assert_eq!(
            first["entries"][0]["name"], "女仆 一",
            "display name is not rewritten to its normalized search form"
        );
        let second = query_page(
            &state,
            &headers,
            "public",
            Some("女仆"),
            Some("asset_b"),
            Some("2"),
        )
        .await
        .unwrap();
        assert_eq!(ids(&second), vec!["asset_c"]);
        assert_eq!(second["has_more"], false);
        assert!(second["next_cursor"].is_null());
        let empty_tail = query_page(
            &state,
            &headers,
            "public",
            Some("女仆"),
            Some("asset_c"),
            Some("2"),
        )
        .await
        .unwrap();
        assert!(ids(&empty_tail).is_empty());
        assert_eq!(empty_tail["has_more"], false);

        // A public query never includes a private revision, even with an exact display-name match.
        let path = state.store.object_path_for_sha("sha-private");
        state
            .store
            .register_asset_with_visibility(
                "account_local",
                "asset_private",
                "女仆 私有",
                "ysm",
                &"f".repeat(64),
                12,
                &path,
                None,
                Some("PRIVATE"),
            )
            .unwrap();
        assert_eq!(
            ids(
                &query_page(&state, &headers, "public", Some("女仆"), None, Some("80"))
                    .await
                    .unwrap()
            ),
            vec!["asset_a", "asset_b", "asset_c"]
        );
        assert_eq!(
            ids(
                &query_page(&state, &headers, "mine", Some("女仆"), None, Some("80"))
                    .await
                    .unwrap()
            ),
            vec!["asset_a", "asset_b", "asset_c", "asset_private"]
        );
        assert!(
            ids(
                &query_page(&state, &headers, "public", Some("私有"), None, None)
                    .await
                    .unwrap()
            )
            .is_empty()
        );
        // Empty public queries keep the existing 400 contract; empty other scopes list.
        assert!(matches!(
            query_page(&state, &headers, "public", Some(" "), None, None).await,
            Err(CloudError::SearchRequired)
        ));
        let accessible = query_page(&state, &headers, "accessible", None, None, None)
            .await
            .unwrap();
        let accessible_ids = ids(&accessible);
        assert!(accessible_ids.iter().any(|id| id == "asset_a"));
        assert!(accessible_ids.iter().any(|id| id == "asset_private"));
    }

    #[tokio::test]
    async fn search_cache_rechecks_rows_and_does_not_keep_an_empty_page() {
        let (state, _dir) = crate::api::tests::test_state(false);
        let headers = authenticated();
        let miss = query_page(&state, &headers, "public", Some("枫璃"), None, None)
            .await
            .unwrap();
        assert!(ids(&miss).is_empty());
        // The first lookup cached an empty page. A newly visible asset must not stay hidden
        // behind the 30 s catalog TTL once the directory changes.
        register_public(&state, "account_local", "asset_late", "枫璃·粉发", "ysm");
        let hit = query_page(&state, &headers, "public", Some("枫璃"), None, None)
            .await
            .unwrap();
        assert_eq!(ids(&hit), vec!["asset_late"]);
        // A non-empty hit is revalidated on every lookup, so a visibility revocation
        // is visible on the very next request instead of serving stale rows until TTL expiry.
        state
            .store
            .set_asset_visibility("account_local", "asset_late", "PRIVATE")
            .unwrap();
        let revoked = query_page(&state, &headers, "public", Some("枫璃"), None, None)
            .await
            .unwrap();
        assert!(ids(&revoked).is_empty());
        // The effective cached-page validator never accepts an empty page as current.
        let empty = json!({"entries":[],"next_cursor":null,"has_more":false,"scope":"public","query":"枫璃"});
        assert!(!cached_page_is_current(&state, "account_local", "public", &empty, false).unwrap());
    }
}
