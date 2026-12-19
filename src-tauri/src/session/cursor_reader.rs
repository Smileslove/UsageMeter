//! Cursor 本地会话读取模块（纯本地只读，不涉及代理或官方额度）
//!
//! 只读扫描 Cursor Editor 的全局 SQLite 存储：
//! - macOS: `~/Library/Application Support/Cursor/User/globalStorage/state.vscdb`
//! - Windows: `%APPDATA%/Cursor/User/globalStorage/state.vscdb`
//! - Linux: `~/.config/Cursor/User/globalStorage/state.vscdb`
//! - 支持环境变量 `CURSOR_STATE_DB` 覆盖路径
//!
//! 性能优化：
//! - 使用索引范围查询 `key >= 'composerData:' AND key < 'composerData;'`（禁止 `LIKE` 全表扫描 GB 级 `cursorDiskKV`）
//! - 仅在 `scan()` 阶段提取每个 composer 的 `(composerId, lastUpdatedAt, headers_len)` 作为轻量指纹，
//!   只有变更的会话才会在 `parse()` 阶段按 `bubbleId:<composerId>:<bubbleId>` 分批读取 token 与模型信息。
//! - 说明：Cursor 部分云端托管版本不在本地 bubble 中写入 `tokenCount`，此类 0-token 会话将被安全跳过，
//!   不会污染 Token/费用统计。

use super::constants::TOOL_CURSOR;
use super::meta::{LocalRequestRecord, SessionFile, SessionMeta};
use super::shared::{extract_project_name, parse_u64_from_value, truncate_string};
use super::source::{ParsedSessionData, SessionSource, SourceSnapshot, SourceUpdateMode};
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

const CURSOR_SOURCE_KIND: &str = "cursor_vscdb";
const CURSOR_FALLBACK_MODEL: &str = "cursor";
const SQLITE_BUSY_TIMEOUT_MS: u64 = 200;
const BUBBLE_QUERY_CHUNK_SIZE: usize = 200;

/// 利用 SQLite 主键前缀索引进行范围扫描（`;` 是 `:` 的下一个 ASCII 字符），避免 `LIKE` 全表扫描 GB 级 DB。
const COMPOSER_RANGE_SQL: &str =
    "SELECT value FROM cursorDiskKV WHERE key >= 'composerData:' AND key < 'composerData;'";

pub(super) struct CursorSource;

impl SessionSource for CursorSource {
    fn tool_id(&self) -> &'static str {
        TOOL_CURSOR
    }

    fn scan(&self) -> SourceSnapshot {
        self.try_scan().unwrap_or_else(|_| SourceSnapshot {
            source_id: self.tool_id(),
            update_mode: SourceUpdateMode::PerSession,
            sessions: Vec::new(),
            scan_fingerprint: 0,
        })
    }

    fn try_scan(&self) -> Result<SourceSnapshot, String> {
        let mut sessions = Vec::new();
        if let Some(db_path) = resolve_cursor_state_db_path() {
            if db_path.is_file() {
                sessions = collect_cursor_sessions_from_db(&db_path)?;
            }
        }

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for session in &sessions {
            session.session_id.hash(&mut hasher);
            session.fingerprint.hash(&mut hasher);
        }

        Ok(SourceSnapshot {
            source_id: self.tool_id(),
            update_mode: SourceUpdateMode::PerSession,
            sessions,
            scan_fingerprint: hasher.finish(),
        })
    }

    fn parse(&self, session: &SessionFile) -> Result<ParsedSessionData, String> {
        let (meta, requests) = parse_cursor_session_file(session)?;
        Ok(ParsedSessionData { meta, requests })
    }
}

fn resolve_cursor_state_db_path() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("CURSOR_STATE_DB").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v));
    }
    dirs::config_dir().map(|dir| {
        dir.join("Cursor")
            .join("User")
            .join("globalStorage")
            .join("state.vscdb")
    })
}

fn open_sqlite_readonly(path: &Path) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("cursor database not found: {}", path.display()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    Ok(conn)
}

fn collect_cursor_sessions_from_db(db_path: &Path) -> Result<Vec<SessionFile>, String> {
    let conn = open_sqlite_readonly(db_path)?;
    let mut stmt = match conn.prepare(COMPOSER_RANGE_SQL) {
        Ok(stmt) => stmt,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("no such table") {
                return Ok(Vec::new());
            }
            return Err(format!("failed to prepare cursor scan on {}: {msg}", db_path.display()));
        }
    };
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| format!("failed to query cursor composers: {e}"))?;

    let db_str = db_path.to_string_lossy().to_string();
    let mut sessions = Vec::new();

    for row in rows {
        let raw = row.map_err(|e| format!("failed to read cursor composer row: {e}"))?;
        let Ok(json) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(composer_id) = json
            .get("composerId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let header_count = json
            .get("fullConversationHeadersOnly")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if header_count == 0 {
            continue;
        }

        let created_ms = json.get("createdAt").and_then(Value::as_i64).unwrap_or(0);
        let updated_ms = json
            .get("lastUpdatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(created_ms);
        let last_modified = normalize_epoch_secs(updated_ms.max(created_ms));
        let name = json.get("name").and_then(Value::as_str).unwrap_or("");

        let session_id = format!("{TOOL_CURSOR}::{composer_id}");
        let locator = format!("{db_str}#{composer_id}");

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        session_id.hash(&mut hasher);
        updated_ms.hash(&mut hasher);
        header_count.hash(&mut hasher);
        name.hash(&mut hasher);

        sessions.push(SessionFile {
            session_id,
            tool: TOOL_CURSOR.to_string(),
            project_path: String::new(),
            file_path: locator.clone(),
            transcript_paths: vec![locator],
            file_size: raw.len() as u64,
            last_modified,
            fingerprint: hasher.finish(),
        });
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_modified));
    Ok(sessions)
}

pub(super) fn parse_cursor_session_file(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
    let (db_path_str, composer_id) = session
        .file_path
        .rsplit_once('#')
        .ok_or_else(|| format!("invalid cursor locator: {}", session.file_path))?;
    let conn = open_sqlite_readonly(Path::new(db_path_str))?;

    let key = format!("composerData:{composer_id}");
    let raw: String = conn
        .query_row(
            "SELECT value FROM cursorDiskKV WHERE key = ?1",
            [key.as_str()],
            |row| row.get(0),
        )
        .map_err(|e| format!("failed to read cursor composer {composer_id}: {e}"))?;

    let composer: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse cursor composer {composer_id}: {e}"))?;

    let session_name = composer
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cwd = composer
        .get("workspaceIdentifier")
        .and_then(|w| w.get("uri"))
        .and_then(|u| u.get("fsPath"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let fallback_ts = normalize_epoch_secs(
        composer
            .get("lastUpdatedAt")
            .or_else(|| composer.get("createdAt"))
            .and_then(Value::as_i64)
            .unwrap_or(session.last_modified),
    );

    let bubble_ids: Vec<String> = composer
        .get("fullConversationHeadersOnly")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|h| h.get("bubbleId").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut requests = Vec::new();
    let mut models = Vec::new();
    let mut seen_models = BTreeSet::new();
    let mut message_ids = Vec::new();
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    let mut total_cache_create = 0u64;
    let mut total_cache_read = 0u64;
    let mut start_time = i64::MAX;
    let mut end_time = 0i64;
    let mut first_prompt: Option<String> = None;
    let mut last_prompt: Option<String> = None;

    let prefix = format!("bubbleId:{composer_id}:");

    for chunk in bubble_ids.chunks(BUBBLE_QUERY_CHUNK_SIZE) {
        let mut keys: Vec<String> = Vec::with_capacity(chunk.len());
        let mut seen_keys = BTreeSet::new();
        for bid in chunk {
            let k = format!("{prefix}{bid}");
            if seen_keys.insert(k.clone()) {
                keys.push(k);
            }
        }
        if keys.is_empty() {
            continue;
        }

        let placeholders = vec!["?"; keys.len()].join(",");
        let sql = format!("SELECT key, value FROM cursorDiskKV WHERE key IN ({placeholders})");
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("failed to prepare cursor bubble query: {e}"))?;
        let rows = stmt
            .query_map(params_from_iter(keys.iter()), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("failed to query cursor bubbles: {e}"))?;

        let mut by_key: HashMap<String, String> = HashMap::with_capacity(keys.len());
        for row in rows {
            let (k, v) = row.map_err(|e| format!("failed to read cursor bubble row: {e}"))?;
            by_key.insert(k, v);
        }

        for bid in chunk {
            let k = format!("{prefix}{bid}");
            let Some(val_str) = by_key.get(&k) else {
                continue;
            };
            let Ok(bubble) = serde_json::from_str::<Value>(val_str) else {
                continue;
            };

            let btype = bubble.get("type").and_then(Value::as_i64).unwrap_or(0);
            if btype == 1 {
                if let Some(text) = bubble
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if first_prompt.is_none() {
                        first_prompt = Some(text.to_string());
                    }
                    last_prompt = Some(text.to_string());
                }
                continue;
            }
            if btype != 2 {
                continue;
            }

            let Some(tc) = bubble.get("tokenCount") else {
                continue;
            };
            let input = tc
                .get("inputTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let output = tc
                .get("outputTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let cache_create = tc
                .get("cacheWriteTokens")
                .or_else(|| tc.get("cacheCreationInputTokens"))
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let cache_read = tc
                .get("cacheReadTokens")
                .or_else(|| tc.get("cacheReadInputTokens"))
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let total_tokens = input
                .saturating_add(output)
                .saturating_add(cache_create)
                .saturating_add(cache_read);
            if total_tokens == 0 {
                continue;
            }

            let model = bubble
                .get("modelInfo")
                .and_then(|m| m.get("modelName").or_else(|| m.get("model")))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(CURSOR_FALLBACK_MODEL)
                .to_string();
            if seen_models.insert(model.clone()) {
                models.push(model.clone());
            }

            let ts_secs = bubble
                .get("createdAt")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
                .unwrap_or(fallback_ts);
            if ts_secs > 0 {
                start_time = start_time.min(ts_secs);
                end_time = end_time.max(ts_secs);
            }

            let message_id = format!("cursor:{composer_id}:{bid}");
            message_ids.push(message_id.clone());

            total_input = total_input.saturating_add(input);
            total_output = total_output.saturating_add(output);
            total_cache_create = total_cache_create.saturating_add(cache_create);
            total_cache_read = total_cache_read.saturating_add(cache_read);

            requests.push(LocalRequestRecord {
                provider_evidence: None,
                session_id: session.session_id.clone(),
                tool: TOOL_CURSOR.to_string(),
                timestamp: ts_secs,
                message_id,
                input_tokens: input,
                output_tokens: output,
                reasoning_tokens: 0,
                cache_create_tokens: cache_create,
                cache_read_tokens: cache_read,
                total_tokens,
                request_count: 1,
                model,
                is_subagent: false,
                request_key: None,
                explicit_estimated_cost: None,
                source_file_present: None,
                duration_ms: None,
                ttft_ms: None,
                output_tokens_per_second: None,
            });
        }
    }

    if start_time == i64::MAX {
        start_time = fallback_ts;
    }
    if end_time == 0 {
        end_time = fallback_ts;
    }

    let project_name = cwd.as_deref().and_then(extract_project_name);
    let topic = first_prompt
        .or_else(|| session_name.clone())
        .map(|s| truncate_string(&s, 50));
    let last_prompt = last_prompt.map(|s| truncate_string(&s, 100));

    let meta = SessionMeta {
        session_id: session.session_id.clone(),
        tool: TOOL_CURSOR.to_string(),
        cwd,
        project_path: None,
        project_name,
        topic,
        last_prompt,
        session_name,
        scope: None,
        file_path: session.file_path.clone(),
        file_size: session.file_size,
        last_modified: session.last_modified,
        total_input_tokens: total_input,
        total_output_tokens: total_output,
        total_cache_create_tokens: total_cache_create,
        total_cache_read_tokens: total_cache_read,
        models,
        message_count: requests.len() as u64,
        start_time,
        end_time,
        source: CURSOR_SOURCE_KIND.to_string(),
        message_ids,
        explicit_estimated_cost: None,
        total_reasoning_tokens: 0,
        total_elapsed_ms: 0,
        explicit_cost: None,
        explicit_cost_currency: None,
        usage_sources: BTreeMap::new(),
        estimated: false,
    };

    Ok((meta, requests))
}

fn normalize_epoch_secs(raw: i64) -> i64 {
    if raw > 10_000_000_000 {
        raw / 1000
    } else {
        raw.max(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::tempdir;

    #[test]
    fn scans_and_parses_cursor_vscdb_composers_and_bubbles() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("state.vscdb");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)",
            [],
        )
        .unwrap();

        let composer_json = r#"{
            "composerId": "comp-1",
            "name": "Fix Sidebar Layout",
            "createdAt": 1770000000000,
            "lastUpdatedAt": 1770000120000,
            "workspaceIdentifier": { "uri": { "fsPath": "/Users/alice/Code/UsageMeter" } },
            "fullConversationHeadersOnly": [
                { "bubbleId": "b1" },
                { "bubbleId": "b2" },
                { "bubbleId": "b3" }
            ]
        }"#;
        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params!["composerData:comp-1", composer_json],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![
                "bubbleId:comp-1:b1",
                r#"{"type":1,"text":"Fix sidebar overflow","createdAt":"2026-04-01T10:00:00Z"}"#
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![
                "bubbleId:comp-1:b2",
                r#"{"type":2,"text":"Done","createdAt":"2026-04-01T10:01:00Z","modelInfo":{"modelName":"claude-sonnet-4-5"},"tokenCount":{"inputTokens":1200,"outputTokens":350,"cacheReadTokens":4000}}"#
            ],
        )
        .unwrap();
        // Assistant bubble without tokenCount should be skipped cleanly
        conn.execute(
            "INSERT INTO cursorDiskKV VALUES (?1, ?2)",
            params![
                "bubbleId:comp-1:b3",
                r#"{"type":2,"text":"No token metadata","createdAt":"2026-04-01T10:02:00Z"}"#
            ],
        )
        .unwrap();
        drop(conn);

        let sessions = collect_cursor_sessions_from_db(&db_path).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "cursor::comp-1");

        let (meta, reqs) = parse_cursor_session_file(&sessions[0]).unwrap();
        assert_eq!(meta.session_name.as_deref(), Some("Fix Sidebar Layout"));
        assert_eq!(meta.project_name.as_deref(), Some("UsageMeter"));
        assert_eq!(meta.topic.as_deref(), Some("Fix sidebar overflow"));
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].model, "claude-sonnet-4-5");
        assert_eq!(reqs[0].input_tokens, 1200);
        assert_eq!(reqs[0].output_tokens, 350);
        assert_eq!(reqs[0].cache_read_tokens, 4000);
        assert_eq!(reqs[0].total_tokens, 5550);
    }

    #[test]
    fn unreadable_cursor_db_returns_error_on_scan() {
        let dir = tempdir().unwrap();
        let bad_db = dir.path().join("state.vscdb");
        std::fs::write(&bad_db, b"corrupted sqlite").unwrap();
        assert!(collect_cursor_sessions_from_db(&bad_db).is_err());
    }
}
