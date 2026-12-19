//! Antigravity 本地会话读取模块（纯本地，不涉及代理/官方 API 额度查询）
//!
//! 同时兼容 Antigravity Desktop App / Insiders 与 Antigravity CLI (`agy`) / ACP 的本地存储：
//! - `~/.gemini/antigravity`
//! - `~/.gemini/antigravity-insiders`
//! - `~/.gemini/antigravity-cli`
//! - `~/.gemini/antigravity-acp`
//! - 以及可选环境变量 `ANTIGRAVITY_HOME` 指定的自定义根目录
//!
//! 每个会话优先从 `<root>/conversations/<id>.db` 读取 Cortex protobuf 元数据：
//! - `gen_metadata.data`：真实服务模型 ID（并规范化 Google 部署后缀如 `gemini-3.8-flash-n`）
//! - `steps.metadata`：精确 token（input/output/cache_create/cache_read）、`response_id` 去重、
//!   精确首字延迟（`viewable_at - created_at`）、总耗时（`finished_generating_at - created_at`）与解码速率
//!
//! 同时结合：
//! - `<root>/conversation_summaries.db`：标题、预览、工作区路径（`workspace_uris`）与子代理归属
//! - `<root>/brain/<id>/.system_generated/logs/transcript_full.jsonl`：用户提示词（topic / last_prompt），
//!   并在 `.db` 缺失或无用量记录时作为逐请求回退数据源。

use super::constants::TOOL_ANTIGRAVITY;
use super::meta::{LocalRequestRecord, SessionFile, SessionMeta};
use super::shared::{
    bounded_duration_ms, estimate_local_output_tps, extract_project_name, extract_timestamp_ms,
    truncate_string,
};
use super::source::{ParsedSessionData, SessionSource, SourceSnapshot, SourceUpdateMode};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const ANTIGRAVITY_SOURCE_KIND: &str = "antigravity_local";
const ANTIGRAVITY_FALLBACK_MODEL: &str = "antigravity";
const MAX_TRANSCRIPT_LINE_BYTES: usize = 8 * 1024 * 1024;
const SQLITE_BUSY_TIMEOUT_MS: u64 = 150;

pub(super) struct AntigravitySource;

#[derive(Debug, Clone)]
struct AntigravityRoot {
    scope: &'static str,
    path: PathBuf,
}

#[derive(Debug, Clone, Default)]
struct ConversationSummary {
    title: Option<String>,
    preview: Option<String>,
    cwd: Option<String>,
    is_subagent: bool,
}

#[derive(Debug, Clone, Default)]
struct StepUsageCall {
    step_idx: i64,
    created_ms: i64,
    began_ms: i64,
    viewable_ms: Option<i64>,
    finished_ms: Option<i64>,
    input_tokens: u64,
    output_tokens: u64,
    cache_create_tokens: u64,
    cache_read_tokens: u64,
    response_id: String,
    model: String,
}

#[derive(Debug, Clone, Copy, Default)]
struct StepTiming {
    began_ms: Option<i64>,
    viewable_ms: Option<i64>,
    finished_ms: Option<i64>,
}

#[derive(Debug, Default)]
struct DbConversationData {
    calls: Vec<StepUsageCall>,
    step_models: HashMap<i64, String>,
    step_timings: HashMap<i64, StepTiming>,
}

#[derive(Debug, Default)]
struct TranscriptFallbackData {
    first_prompt: Option<String>,
    last_prompt: Option<String>,
    calls: Vec<StepUsageCall>,
}

impl SessionSource for AntigravitySource {
    fn tool_id(&self) -> &'static str {
        TOOL_ANTIGRAVITY
    }

    fn scan(&self) -> SourceSnapshot {
        let roots = discover_antigravity_roots();
        let sessions = collect_antigravity_sessions_from_roots(&roots);

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for session in &sessions {
            session.session_id.hash(&mut hasher);
            session.fingerprint.hash(&mut hasher);
        }

        SourceSnapshot {
            source_id: self.tool_id(),
            update_mode: SourceUpdateMode::PerSession,
            sessions,
            scan_fingerprint: hasher.finish(),
        }
    }

    fn parse(&self, session: &SessionFile) -> Result<ParsedSessionData, String> {
        let (meta, requests) = parse_antigravity_session_file(session)?;
        Ok(ParsedSessionData { meta, requests })
    }
}

fn discover_antigravity_roots() -> Vec<AntigravityRoot> {
    let mut candidates = Vec::new();
    if let Some(custom_home) = std::env::var_os("ANTIGRAVITY_HOME").filter(|v| !v.is_empty()) {
        candidates.push(AntigravityRoot {
            scope: "custom",
            path: PathBuf::from(custom_home),
        });
    }
    if let Some(home) = dirs::home_dir() {
        let gemini = home.join(".gemini");
        candidates.push(AntigravityRoot {
            scope: "",
            path: gemini.join("antigravity"),
        });
        candidates.push(AntigravityRoot {
            scope: "insiders",
            path: gemini.join("antigravity-insiders"),
        });
        candidates.push(AntigravityRoot {
            scope: "cli",
            path: gemini.join("antigravity-cli"),
        });
        candidates.push(AntigravityRoot {
            scope: "acp",
            path: gemini.join("antigravity-acp"),
        });
    }

    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for root in candidates {
        if !root.path.is_dir() {
            continue;
        }
        let key = fs::canonicalize(&root.path).unwrap_or_else(|_| root.path.clone());
        if seen.insert(key) {
            out.push(root);
        }
    }
    out
}

fn collect_antigravity_sessions_from_roots(roots: &[AntigravityRoot]) -> Vec<SessionFile> {
    #[derive(Default)]
    struct EntryPaths {
        db_path: Option<PathBuf>,
        transcript_path: Option<PathBuf>,
    }

    let mut sessions = Vec::new();

    for root in roots {
        let mut by_conv: BTreeMap<String, EntryPaths> = BTreeMap::new();

        // 1. 扫描 conversations/<id>.db
        let conv_dir = root.path.join("conversations");
        if let Ok(entries) = fs::read_dir(&conv_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !file_name.ends_with(".db") {
                    continue;
                }
                let conv_id = file_name[..file_name.len() - 3].to_string();
                if conv_id.is_empty() {
                    continue;
                }
                by_conv.entry(conv_id).or_default().db_path = Some(path);
            }
        }

        // 2. 扫描 brain/<id>/.system_generated/logs/transcript_full.jsonl
        let brain_dir = root.path.join("brain");
        if let Ok(entries) = fs::read_dir(&brain_dir) {
            for entry in entries.flatten() {
                let conv_dir_path = entry.path();
                if !conv_dir_path.is_dir() {
                    continue;
                }
                let Some(conv_id) = conv_dir_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if conv_id.is_empty() || conv_id.starts_with('.') {
                    continue;
                }
                let transcript_path = conv_dir_path
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript_full.jsonl");
                if transcript_path.is_file() {
                    by_conv
                        .entry(conv_id.to_string())
                        .or_default()
                        .transcript_path = Some(transcript_path);
                }
            }
        }

        if by_conv.is_empty() {
            continue;
        }

        // 按会话单独读取 conversation_summaries.db 摘要指纹，避免单个会话更新导致全量缓存失效
        let summary_fingerprints =
            load_conversation_summary_fingerprints(&root.path.join("conversation_summaries.db"));

        for (conv_id, entry) in by_conv {
            let scoped_id = if root.scope.is_empty() {
                conv_id.clone()
            } else {
                format!("{}:{}", root.scope, conv_id)
            };
            let session_id = format!("{TOOL_ANTIGRAVITY}::{scoped_id}");

            let mut transcript_paths = Vec::new();
            let mut total_size = 0u64;
            let mut last_modified = 0i64;
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            session_id.hash(&mut hasher);
            summary_fingerprints
                .get(&conv_id)
                .copied()
                .unwrap_or(0)
                .hash(&mut hasher);

            if let Some(db_path) = &entry.db_path {
                let db_stamp = file_stamp(db_path);
                let wal_stamp = file_stamp(&wal_path_for(db_path));
                total_size = total_size
                    .saturating_add(db_stamp.0)
                    .saturating_add(wal_stamp.0);
                last_modified = last_modified
                    .max(db_stamp.1 / 1_000_000_000)
                    .max(wal_stamp.1 / 1_000_000_000);
                db_stamp.hash(&mut hasher);
                wal_stamp.hash(&mut hasher);
                transcript_paths.push(db_path.to_string_lossy().to_string());
            }

            if let Some(tr_path) = &entry.transcript_path {
                let tr_stamp = file_stamp(tr_path);
                total_size = total_size.saturating_add(tr_stamp.0);
                last_modified = last_modified.max(tr_stamp.1 / 1_000_000_000);
                tr_stamp.hash(&mut hasher);
                transcript_paths.push(tr_path.to_string_lossy().to_string());
            }

            if total_size == 0 || transcript_paths.is_empty() {
                continue;
            }

            let file_path = entry
                .db_path
                .as_ref()
                .or(entry.transcript_path.as_ref())
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();

            sessions.push(SessionFile {
                session_id,
                tool: TOOL_ANTIGRAVITY.to_string(),
                project_path: String::new(),
                file_path,
                transcript_paths,
                file_size: total_size,
                last_modified,
                fingerprint: hasher.finish(),
            });
        }
    }

    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_modified));
    sessions
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

/// 返回 `(file_size, modified_unix_nanos)`，不存在时返回 `(0, 0)`。
fn file_stamp(path: &Path) -> (u64, i64) {
    let Ok(meta) = fs::metadata(path) else {
        return (0, 0);
    };
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    (size, mtime_ns)
}

fn open_sqlite_readonly(path: &Path) -> Result<Connection, String> {
    if !path.is_file() {
        return Err(format!("sqlite database not found: {}", path.display()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
    Ok(conn)
}

pub(super) fn parse_antigravity_session_file(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
    let mut db_path: Option<PathBuf> = None;
    let mut transcript_path: Option<PathBuf> = None;

    for raw_path in &session.transcript_paths {
        let path = PathBuf::from(raw_path);
        if raw_path.ends_with(".db") {
            db_path = Some(path);
        } else if raw_path.ends_with(".jsonl") {
            transcript_path = Some(path);
        }
    }
    if db_path.is_none() && session.file_path.ends_with(".db") {
        db_path = Some(PathBuf::from(&session.file_path));
    }
    if transcript_path.is_none() && session.file_path.ends_with(".jsonl") {
        transcript_path = Some(PathBuf::from(&session.file_path));
    }

    let (root_dir, raw_conv_id) =
        infer_root_and_conv_id(db_path.as_deref(), transcript_path.as_deref(), &session.session_id);

    let summary = root_dir
        .as_deref()
        .and_then(|root| read_conversation_summary(&root.join("conversation_summaries.db"), &raw_conv_id))
        .unwrap_or_default();

    let mut db_error: Option<String> = None;
    let db_data = match db_path.as_deref() {
        Some(path) => match read_conversation_db(path) {
            Ok(data) => data,
            Err(err) => {
                db_error = Some(err);
                DbConversationData::default()
            }
        },
        None => DbConversationData::default(),
    };

    let transcript_data = transcript_path
        .as_deref()
        .map(|path| parse_transcript_jsonl(path, db_data.calls.is_empty()))
        .unwrap_or_default();

    // 当 .db 读取失败（如 WAL checkpoint 期间 SQLITE_BUSY）且无 transcript 回退调用时，
    // 返回 Err 让上游保留已缓存事实，避免将历史会话临时清空为 0。
    if let Some(err) = db_error {
        if transcript_data.calls.is_empty() {
            return Err(err);
        }
    }

    // 优先使用 conversations/<id>.db 的精确记录；若缺失则回退到 transcript_full.jsonl 并用 db 补充模型/耗时
    let calls: Vec<StepUsageCall> = if !db_data.calls.is_empty() {
        db_data.calls
    } else {
        transcript_data
            .calls
            .into_iter()
            .map(|mut call| {
                if let Some(served_model) = db_data.step_models.get(&call.step_idx) {
                    call.model = served_model.clone();
                } else if !call.model.is_empty() {
                    call.model = normalize_gemini_deployment(&call.model);
                }
                if let Some(timing) = db_data.step_timings.get(&call.step_idx) {
                    if let Some(began) = timing.began_ms {
                        call.began_ms = began;
                    }
                    call.viewable_ms = timing.viewable_ms;
                    call.finished_ms = timing.finished_ms;
                }
                call
            })
            .collect()
    };

    let mut total_input = 0u64;
    let mut total_output = 0u64;
    let mut total_cache_create = 0u64;
    let mut total_cache_read = 0u64;
    let mut models: Vec<String> = Vec::new();
    let mut seen_models: BTreeSet<String> = BTreeSet::new();
    let mut message_ids: Vec<String> = Vec::new();
    let mut start_time = i64::MAX;
    let mut end_time = 0i64;
    let mut requests = Vec::with_capacity(calls.len());

    for call in calls {
        let total_tokens = call
            .input_tokens
            .saturating_add(call.output_tokens)
            .saturating_add(call.cache_create_tokens)
            .saturating_add(call.cache_read_tokens);
        if total_tokens == 0 {
            continue;
        }

        let ts_secs = call.created_ms / 1000;
        if ts_secs > 0 {
            start_time = start_time.min(ts_secs);
            end_time = end_time.max(ts_secs);
        }

        let model = if call.model.trim().is_empty() {
            ANTIGRAVITY_FALLBACK_MODEL.to_string()
        } else {
            call.model.trim().to_string()
        };
        if seen_models.insert(model.clone()) {
            models.push(model.clone());
        }

        let duration_ms = bounded_duration_ms(Some(call.began_ms), call.finished_ms);
        let ttft_ms = bounded_duration_ms(Some(call.began_ms), call.viewable_ms)
            .filter(|&ttft| duration_ms.map_or(true, |dur| ttft <= dur));
        let output_tokens_per_second =
            estimate_local_output_tps(call.output_tokens, duration_ms, ttft_ms);

        // 有 response_id 时不带会话前缀，使分支/复制会话可跨会话自动去重
        let message_id = if !call.response_id.is_empty() {
            format!("ag:resp:{}", call.response_id)
        } else {
            format!("ag:{}:step:{}", raw_conv_id, call.step_idx)
        };
        message_ids.push(message_id.clone());

        total_input = total_input.saturating_add(call.input_tokens);
        total_output = total_output.saturating_add(call.output_tokens);
        total_cache_create = total_cache_create.saturating_add(call.cache_create_tokens);
        total_cache_read = total_cache_read.saturating_add(call.cache_read_tokens);

        requests.push(LocalRequestRecord {
            provider_evidence: None,
            session_id: session.session_id.clone(),
            tool: TOOL_ANTIGRAVITY.to_string(),
            timestamp: ts_secs,
            message_id,
            input_tokens: call.input_tokens,
            output_tokens: call.output_tokens,
            reasoning_tokens: 0,
            cache_create_tokens: call.cache_create_tokens,
            cache_read_tokens: call.cache_read_tokens,
            total_tokens,
            request_count: 1,
            model,
            is_subagent: summary.is_subagent,
            request_key: None,
            explicit_estimated_cost: None,
            source_file_present: None,
            duration_ms,
            ttft_ms,
            output_tokens_per_second,
        });
    }

    if start_time == i64::MAX {
        start_time = session.last_modified;
    }
    if end_time == 0 {
        end_time = session.last_modified;
    }

    let cwd = summary.cwd;
    let project_name = cwd.as_deref().and_then(extract_project_name);
    let session_name = summary.title.filter(|s| !s.is_empty());
    let topic = summary
        .preview
        .filter(|s| !s.is_empty())
        .or(transcript_data.first_prompt)
        .or_else(|| session_name.clone())
        .map(|s| truncate_string(&s, 50));
    let last_prompt = transcript_data
        .last_prompt
        .map(|s| truncate_string(&s, 100));

    let meta = SessionMeta {
        session_id: session.session_id.clone(),
        tool: TOOL_ANTIGRAVITY.to_string(),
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
        source: ANTIGRAVITY_SOURCE_KIND.to_string(),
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

fn infer_root_and_conv_id(
    db_path: Option<&Path>,
    transcript_path: Option<&Path>,
    session_id: &str,
) -> (Option<PathBuf>, String) {
    if let Some(db) = db_path {
        let conv_id = db
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let root = db
            .parent()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        if !conv_id.is_empty() {
            return (root, conv_id);
        }
    }
    if let Some(tr) = transcript_path {
        // <root>/brain/<conv_id>/.system_generated/logs/transcript_full.jsonl
        let conv_dir = tr
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent());
        let conv_id = conv_dir
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let root = conv_dir
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        if !conv_id.is_empty() {
            return (root, conv_id);
        }
    }
    let fallback_id = session_id
        .rsplit_once("::")
        .map(|(_, id)| id)
        .unwrap_or(session_id)
        .rsplit_once(':')
        .map(|(_, id)| id)
        .unwrap_or(session_id)
        .to_string();
    (None, fallback_id)
}

/// 一次性读取 `conversation_summaries.db` 中每个会话的摘要指纹，
/// 避免单次写入 `conversation_summaries.db-wal` 触发所有历史会话全量重解析。
fn load_conversation_summary_fingerprints(summaries_db: &Path) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(conn) = open_sqlite_readonly(summaries_db) else {
        return out;
    };

    let cols = conversation_summary_columns(&conn);
    if !cols.contains("conversation_id") {
        return out;
    }

    let sel_title = if cols.contains("title") { "title" } else { "''" };
    let sel_preview = if cols.contains("preview") { "preview" } else { "''" };
    let sel_uris = if cols.contains("workspace_uris") {
        "workspace_uris"
    } else {
        "''"
    };
    let sel_parent = if cols.contains("parent_conversation_id") {
        "parent_conversation_id"
    } else {
        "''"
    };

    let sql = format!(
        "SELECT conversation_id, COALESCE({sel_title}, ''), COALESCE({sel_preview}, ''), COALESCE({sel_uris}, ''), COALESCE({sel_parent}, '') \
         FROM conversation_summaries"
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    }) else {
        return out;
    };

    for row in rows.flatten() {
        let (conv_id, title, preview, uris, parent) = row;
        if conv_id.is_empty() {
            continue;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        title.hash(&mut hasher);
        preview.hash(&mut hasher);
        uris.hash(&mut hasher);
        parent.hash(&mut hasher);
        out.insert(conv_id, hasher.finish());
    }
    out
}

fn conversation_summary_columns(conn: &Connection) -> BTreeSet<String> {
    let mut cols = BTreeSet::new();
    if let Ok(mut stmt) = conn.prepare("PRAGMA table_info(conversation_summaries)") {
        if let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) {
            for col in rows.flatten() {
                cols.insert(col);
            }
        }
    }
    cols
}

/// 从 `conversation_summaries.db` 读取单个会话的标题、预览、工作区路径及子代理归属。
fn read_conversation_summary(summaries_db: &Path, conv_id: &str) -> Option<ConversationSummary> {
    let conn = open_sqlite_readonly(summaries_db).ok()?;

    let cols = conversation_summary_columns(&conn);
    if !cols.contains("conversation_id") {
        return None;
    }

    let sel_title = if cols.contains("title") { "title" } else { "''" };
    let sel_preview = if cols.contains("preview") { "preview" } else { "''" };
    let sel_uris = if cols.contains("workspace_uris") {
        "workspace_uris"
    } else {
        "''"
    };
    let sel_parent = if cols.contains("parent_conversation_id") {
        "parent_conversation_id"
    } else {
        "''"
    };

    let sql = format!(
        "SELECT COALESCE({sel_title}, ''), COALESCE({sel_preview}, ''), COALESCE({sel_uris}, ''), COALESCE({sel_parent}, '') \
         FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1"
    );
    let mut stmt = conn.prepare(&sql).ok()?;
    let (title, preview, workspace_uris, parent_id): (String, String, String, String) = stmt
        .query_row([conv_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .ok()?;

    let title = clean_non_empty(&title);
    let preview = clean_non_empty(&preview);
    let cwd = parse_first_workspace_uri(&workspace_uris);
    let is_subagent = !parent_id.trim().is_empty();

    Some(ConversationSummary {
        title,
        preview,
        cwd,
        is_subagent,
    })
}

fn clean_non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_first_workspace_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let uris: Vec<String> = serde_json::from_str(trimmed).ok()?;
    for uri in uris {
        if let Some(path) = decode_file_uri(&uri) {
            return Some(path);
        }
    }
    None
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = if let Some(r) = trimmed.strip_prefix("file://localhost") {
        r
    } else if let Some(r) = trimmed.strip_prefix("file://") {
        r
    } else if trimmed.starts_with('/') || trimmed.contains(":\\") {
        return Some(trimmed.to_string());
    } else {
        return None;
    };

    let decoded = percent_decode(rest);
    // Windows file:///C:/Users/... -> C:/Users/...
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        Some(decoded[1..].to_string())
    } else if !decoded.is_empty() {
        Some(decoded)
    } else {
        None
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 读取 `<root>/conversations/<id>.db`，解析 `gen_metadata` 与 `steps.metadata` protobuf。
fn read_conversation_db(db_path: &Path) -> Result<DbConversationData, String> {
    let conn = open_sqlite_readonly(db_path)?;
    let mut data = DbConversationData::default();
    let mut gen_models: HashMap<i64, String> = HashMap::new();

    if let Ok(mut stmt) = conn.prepare("SELECT idx, data FROM gen_metadata WHERE data IS NOT NULL")
    {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        }) {
            for row in rows.flatten() {
                let (idx, blob) = row;
                if let Some(model) = decode_gen_metadata_model(&blob) {
                    if let Some(step_idx) = decode_gen_metadata_step(&blob) {
                        data.step_models.insert(step_idx, model.clone());
                    }
                    gen_models.insert(idx, model);
                }
            }
        }
    }

    let mut stmt = match conn
        .prepare("SELECT idx, metadata FROM steps WHERE metadata IS NOT NULL ORDER BY idx")
    {
        Ok(stmt) => stmt,
        Err(err) => {
            let msg = err.to_string();
            if msg.contains("no such table") {
                return Ok(data);
            }
            return Err(format!("failed to prepare steps query in {}: {msg}", db_path.display()));
        }
    };
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(|e| format!("failed to query steps in {}: {e}", db_path.display()))?;

    let mut by_response: HashMap<String, usize> = HashMap::new();

    for row in rows {
        let (step_idx, blob) =
            row.map_err(|e| format!("failed to read step row in {}: {e}", db_path.display()))?;
        let parsed = decode_step_metadata(&blob);

        if let Some(model) = gen_models.get(&parsed.gen_idx) {
            data.step_models.insert(step_idx, model.clone());
        }
        if parsed.created_ms.is_some()
            || parsed.viewable_ms.is_some()
            || parsed.finished_ms.is_some()
        {
            data.step_timings.insert(
                step_idx,
                StepTiming {
                    began_ms: parsed.created_ms,
                    viewable_ms: parsed.viewable_ms,
                    finished_ms: parsed.finished_ms,
                },
            );
        }

        let Some(mut call) = parsed.usage_call else {
            continue;
        };
        call.step_idx = step_idx;
        if let Some(model) = gen_models.get(&parsed.gen_idx) {
            call.model = model.clone();
        } else if let Some(model) = data.step_models.get(&step_idx) {
            call.model = model.clone();
        }

        if !call.response_id.is_empty() {
            if let Some(&existing_idx) = by_response.get(&call.response_id) {
                let prev = &data.calls[existing_idx];
                if prev.began_ms > 0 {
                    call.began_ms = prev.began_ms;
                    if prev.viewable_ms.is_some() {
                        call.viewable_ms = prev.viewable_ms;
                    }
                }
                data.calls[existing_idx] = call;
                continue;
            }
            by_response.insert(call.response_id.clone(), data.calls.len());
        }

        data.calls.push(call);
    }

    Ok(data)
}

#[derive(Default)]
struct DecodedStepMetadata {
    created_ms: Option<i64>,
    viewable_ms: Option<i64>,
    finished_ms: Option<i64>,
    gen_idx: i64,
    usage_call: Option<StepUsageCall>,
}

/// 解码 `exa.cortex_pb.CortexStepMetadata` protobuf：
/// - field 1: `created_at` (Timestamp)
/// - field 6: `viewable_at` (Timestamp)
/// - field 7: `finished_generating_at` (Timestamp)
/// - field 9: usage submessage (2=input, 3=output, 4=cache_create, 5=cache_read, 11=response_id)
/// - field 20: generator ref submessage (3=gen_idx)
fn decode_step_metadata(bytes: &[u8]) -> DecodedStepMetadata {
    let mut out = DecodedStepMetadata::default();
    let mut usage_bytes: Option<&[u8]> = None;

    let ok = pb_walk(bytes, |field_num, varint, slice| match field_num {
        1 => {
            if let Some(d) = slice {
                out.created_ms = pb_decode_timestamp_ms(d);
            }
        }
        6 => {
            if let Some(d) = slice {
                out.viewable_ms = pb_decode_timestamp_ms(d);
            }
        }
        7 => {
            if let Some(d) = slice {
                out.finished_ms = pb_decode_timestamp_ms(d);
            }
        }
        9 => {
            if let Some(d) = slice {
                usage_bytes = Some(d);
            }
        }
        20 => {
            if let Some(d) = slice {
                let _ = pb_walk(d, |n, v, s| {
                    if n == 3 && s.is_none() {
                        out.gen_idx = v as i64;
                    }
                });
            }
        }
        _ => {
            let _ = varint;
        }
    });

    if !ok {
        return out;
    }

    let (Some(usage), Some(created_ms)) = (usage_bytes, out.created_ms) else {
        return out;
    };

    let mut call = StepUsageCall {
        created_ms,
        began_ms: created_ms,
        viewable_ms: out.viewable_ms,
        finished_ms: out.finished_ms,
        ..Default::default()
    };

    let usage_ok = pb_walk(usage, |field_num, varint, slice| match (field_num, slice) {
        (2, None) => call.input_tokens = varint,
        (3, None) => call.output_tokens = varint,
        (4, None) => call.cache_create_tokens = varint,
        (5, None) => call.cache_read_tokens = varint,
        (11, Some(d)) => {
            if let Ok(s) = std::str::from_utf8(d) {
                call.response_id = s.trim().to_string();
            }
        }
        _ => {}
    });

    if usage_ok
        && (call.input_tokens > 0
            || call.output_tokens > 0
            || call.cache_create_tokens > 0
            || call.cache_read_tokens > 0)
    {
        out.usage_call = Some(call);
    }

    out
}

/// 解码 `gen_metadata.data`：field 1 子消息中的 field 19（回退 21、22）为模型名称。
fn decode_gen_metadata_model(bytes: &[u8]) -> Option<String> {
    let mut named: [Option<String>; 3] = [None, None, None];
    let _ = pb_walk(bytes, |field_num, _, slice| {
        if field_num != 1 {
            return;
        }
        let Some(inner) = slice else {
            return;
        };
        let _ = pb_walk(inner, |n, _, d| {
            let Some(raw) = d else {
                return;
            };
            let Ok(text) = std::str::from_utf8(raw) else {
                return;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.len() > 200 {
                return;
            }
            match n {
                19 => named[0] = Some(trimmed.to_string()),
                21 => named[1] = Some(trimmed.to_string()),
                22 => named[2] = Some(trimmed.to_string()),
                _ => {}
            }
        });
    });

    for candidate in named.into_iter().flatten() {
        return Some(normalize_gemini_deployment(&candidate));
    }
    None
}

/// 解码 `gen_metadata.data` 中 field 1.20 map entry 的 `last_step_index` -> `step = n + 1`。
fn decode_gen_metadata_step(bytes: &[u8]) -> Option<i64> {
    let mut step = None;
    let _ = pb_walk(bytes, |field_num, _, slice| {
        if field_num != 1 {
            return;
        }
        let Some(inner) = slice else {
            return;
        };
        let _ = pb_walk(inner, |n, _, d| {
            if n != 20 {
                return;
            }
            let Some(entry) = d else {
                return;
            };
            let mut key = "";
            let mut val = "";
            let _ = pb_walk(entry, |k, _, v| {
                if let Some(raw) = v {
                    if let Ok(text) = std::str::from_utf8(raw) {
                        match k {
                            1 => key = text,
                            2 => val = text,
                            _ => {}
                        }
                    }
                }
            });
            if key == "last_step_index" {
                if let Ok(parsed) = val.trim().parse::<i64>() {
                    if parsed >= 0 {
                        step = Some(parsed + 1);
                    }
                }
            }
        });
    });
    step
}

/// 规范化 Google Antigravity 内部部署后缀（如 `gemini-3.8-flash-n` -> `gemini-3.8-flash`）。
fn normalize_gemini_deployment(model: &str) -> String {
    let trimmed = model.trim();
    if let Some((base, suffix)) = trimmed.rsplit_once('-') {
        if suffix.len() == 1
            && suffix.as_bytes()[0].is_ascii_lowercase()
            && base.starts_with("gemini-")
            && base.len() > "gemini-".len()
        {
            return base.to_string();
        }
    }
    trimmed.to_string()
}

/// 解码 `google.protobuf.Timestamp` 为毫秒时间戳。
fn pb_decode_timestamp_ms(bytes: &[u8]) -> Option<i64> {
    let mut sec = 0u64;
    let mut nanos = 0u64;
    if !pb_walk(bytes, |field_num, varint, slice| {
        if slice.is_some() {
            return;
        }
        match field_num {
            1 => sec = varint,
            2 => nanos = varint,
            _ => {}
        }
    }) {
        return None;
    }
    if sec == 0 || sec > (1u64 << 40) || nanos >= 1_000_000_000 {
        return None;
    }
    Some((sec as i64).saturating_mul(1000) + (nanos / 1_000_000) as i64)
}

/// 轻量零依赖 Protobuf wire-format 遍历器（支持 varint、length-delimited，跳过 64-bit / 32-bit 定长字段）。
fn pb_walk<'a, F>(mut buf: &'a [u8], mut on_field: F) -> bool
where
    F: FnMut(u32, u64, Option<&'a [u8]>),
{
    while !buf.is_empty() {
        let Some((tag, consumed)) = read_uvarint(buf) else {
            return false;
        };
        buf = &buf[consumed..];
        let field_num = (tag >> 3) as u32;
        if field_num == 0 {
            return false;
        }
        match tag & 7 {
            0 => {
                let Some((val, n)) = read_uvarint(buf) else {
                    return false;
                };
                buf = &buf[n..];
                on_field(field_num, val, None);
            }
            1 => {
                if buf.len() < 8 {
                    return false;
                }
                buf = &buf[8..];
            }
            2 => {
                let Some((len, n)) = read_uvarint(buf) else {
                    return false;
                };
                buf = &buf[n..];
                let len = len as usize;
                if len > buf.len() {
                    return false;
                }
                let data = &buf[..len];
                buf = &buf[len..];
                on_field(field_num, 0, Some(data));
            }
            5 => {
                if buf.len() < 4 {
                    return false;
                }
                buf = &buf[4..];
            }
            _ => return false,
        }
    }
    true
}

fn read_uvarint(buf: &[u8]) -> Option<(u64, usize)> {
    let mut x = 0u64;
    let mut s = 0u32;
    for (i, &b) in buf.iter().enumerate() {
        if i >= 10 {
            return None;
        }
        if b < 0x80 {
            if i == 9 && b > 1 {
                return None;
            }
            return Some((x | ((b as u64) << s), i + 1));
        }
        x |= ((b & 0x7f) as u64) << s;
        s += 7;
    }
    None
}

/// 解析 `transcript_full.jsonl`：提取首/尾用户提示词，并在 `collect_calls` 为 true 时回退提取逐 step 用量。
fn parse_transcript_jsonl(path: &Path, collect_calls: bool) -> TranscriptFallbackData {
    let mut result = TranscriptFallbackData::default();
    let Ok(file) = File::open(path) else {
        return result;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut step_to_idx: HashMap<i64, usize> = HashMap::new();

    loop {
        line.clear();
        let Ok(n) = reader.read_line(&mut line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if line.len() > MAX_TRANSCRIPT_LINE_BYTES {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let is_user_line =
            trimmed.contains("\"USER_EXPLICIT\"") || trimmed.contains("\"USER_INPUT\"");
        let is_model_usage = collect_calls
            && (trimmed.contains("\"output_tokens\"")
                || trimmed.contains("\"input_tokens\"")
                || trimmed.contains("\"cache_read_tokens\""));
        if !is_user_line && !is_model_usage {
            continue;
        }

        let Ok(json) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if is_user_line {
            if let Some(prompt) = extract_user_prompt(&json) {
                if result.first_prompt.is_none() {
                    result.first_prompt = Some(prompt.clone());
                }
                result.last_prompt = Some(prompt);
            }
        }

        if is_model_usage {
            if let Some(call) = parse_transcript_model_call(&json) {
                if let Some(&existing_idx) = step_to_idx.get(&call.step_idx) {
                    result.calls[existing_idx] = call;
                } else {
                    step_to_idx.insert(call.step_idx, result.calls.len());
                    result.calls.push(call);
                }
            }
        }
    }

    result
}

fn extract_user_prompt(json: &Value) -> Option<String> {
    let source = json.get("source").and_then(Value::as_str).unwrap_or("");
    let kind = json.get("type").and_then(Value::as_str).unwrap_or("");
    if source != "USER_EXPLICIT" && kind != "USER_INPUT" {
        return None;
    }
    let content = json.get("content").and_then(Value::as_str)?;
    let inner = if let Some(start) = content.find("<USER_REQUEST>") {
        let rest = &content[start + "<USER_REQUEST>".len()..];
        rest.split("</USER_REQUEST>").next().unwrap_or(rest)
    } else {
        content
    };
    let collapsed = inner
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    clean_non_empty(&collapsed)
}

fn parse_transcript_model_call(json: &Value) -> Option<StepUsageCall> {
    if json.get("source").and_then(Value::as_str) != Some("MODEL") {
        return None;
    }
    let step_idx = json.get("step_index").and_then(Value::as_i64)?;
    let created_ms = extract_timestamp_ms(json)?;
    let input_tokens = json
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = json
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_read_tokens = json
        .get("cache_read_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_create_tokens = json
        .get("cache_create_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if input_tokens == 0
        && output_tokens == 0
        && cache_read_tokens == 0
        && cache_create_tokens == 0
    {
        return None;
    }
    let model = json
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    Some(StepUsageCall {
        step_idx,
        created_ms,
        began_ms: created_ms,
        viewable_ms: None,
        finished_ms: None,
        input_tokens,
        output_tokens,
        cache_create_tokens,
        cache_read_tokens,
        response_id: String::new(),
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::tempdir;

    fn pb_encode_uvarint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn pb_field_varint(num: u32, v: u64, out: &mut Vec<u8>) {
        pb_encode_uvarint(((num as u64) << 3) | 0, out);
        pb_encode_uvarint(v, out);
    }

    fn pb_field_bytes(num: u32, data: &[u8], out: &mut Vec<u8>) {
        pb_encode_uvarint(((num as u64) << 3) | 2, out);
        pb_encode_uvarint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn pb_timestamp(secs: u64, nanos: u64) -> Vec<u8> {
        let mut buf = Vec::new();
        pb_field_varint(1, secs, &mut buf);
        if nanos > 0 {
            pb_field_varint(2, nanos, &mut buf);
        }
        buf
    }

    fn pb_gen_metadata(model: &str, last_step_index: Option<i64>) -> Vec<u8> {
        let mut inner = Vec::new();
        pb_field_bytes(19, model.as_bytes(), &mut inner);
        if let Some(step) = last_step_index {
            let mut kv = Vec::new();
            pb_field_bytes(1, b"last_step_index", &mut kv);
            pb_field_bytes(2, step.to_string().as_bytes(), &mut kv);
            pb_field_bytes(20, &kv, &mut inner);
        }
        let mut outer = Vec::new();
        pb_field_bytes(1, &inner, &mut outer);
        outer
    }

    fn pb_step_metadata(
        created: (u64, u64),
        viewable: Option<(u64, u64)>,
        finished: Option<(u64, u64)>,
        tokens: (u64, u64, u64, u64),
        response_id: &str,
        gen_idx: Option<u64>,
    ) -> Vec<u8> {
        let mut buf = Vec::new();
        pb_field_bytes(1, &pb_timestamp(created.0, created.1), &mut buf);
        if let Some((s, ns)) = viewable {
            pb_field_bytes(6, &pb_timestamp(s, ns), &mut buf);
        }
        if let Some((s, ns)) = finished {
            pb_field_bytes(7, &pb_timestamp(s, ns), &mut buf);
        }
        let mut usage = Vec::new();
        pb_field_varint(2, tokens.0, &mut usage);
        pb_field_varint(3, tokens.1, &mut usage);
        pb_field_varint(4, tokens.2, &mut usage);
        pb_field_varint(5, tokens.3, &mut usage);
        if !response_id.is_empty() {
            pb_field_bytes(11, response_id.as_bytes(), &mut usage);
        }
        pb_field_bytes(9, &usage, &mut buf);
        if let Some(gen) = gen_idx {
            let mut gen_ref = Vec::new();
            pb_field_varint(3, gen, &mut gen_ref);
            pb_field_bytes(20, &gen_ref, &mut buf);
        }
        buf
    }

    #[test]
    fn normalizes_google_gemini_deployment_suffix() {
        assert_eq!(
            normalize_gemini_deployment("gemini-3.8-flash-n"),
            "gemini-3.8-flash"
        );
        assert_eq!(
            normalize_gemini_deployment("gemini-4-argon-d"),
            "gemini-4-argon"
        );
        assert_eq!(
            normalize_gemini_deployment("gemini-2.5-pro"),
            "gemini-2.5-pro"
        );
        assert_eq!(
            normalize_gemini_deployment("claude-sonnet-4-5"),
            "claude-sonnet-4-5"
        );
    }

    #[test]
    fn decodes_file_uris_for_posix_and_windows() {
        assert_eq!(
            decode_file_uri("file:///Users/alice/My%20Project"),
            Some("/Users/alice/My Project".to_string())
        );
        assert_eq!(
            decode_file_uri("file:///C:/Users/alice/repo"),
            Some("C:/Users/alice/repo".to_string())
        );
    }

    #[test]
    fn parses_conversation_db_with_response_dedupe_and_exact_timing() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("conversations")).unwrap();
        let conv_id = "11111111-2222-3333-4444-555555555555";

        // conversation_summaries.db
        let sum_conn = Connection::open(root.join("conversation_summaries.db")).unwrap();
        sum_conn
            .execute(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    workspace_uris TEXT,
                    parent_conversation_id TEXT
                )",
                [],
            )
            .unwrap();
        sum_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    conv_id,
                    "Add Antigravity Reader",
                    "Implement local Antigravity usage parsing",
                    r#"["file:///Users/alice/Code/UsageMeter"]"#,
                    ""
                ],
            )
            .unwrap();
        drop(sum_conn);

        // conversations/<id>.db
        let db_path = root.join("conversations").join(format!("{conv_id}.db"));
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE gen_metadata (idx INTEGER PRIMARY KEY, data BLOB)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB)",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO gen_metadata (idx, data) VALUES (0, ?1)",
            params![pb_gen_metadata("gemini-3.8-flash-n", Some(0))],
        )
        .unwrap();

        // Step 1 & Step 2 share resp-1: Step 2 replaces tokens but preserves Step 1's began & viewable time.
        let step1 = pb_step_metadata(
            (1_770_000_000, 0),
            Some((1_770_000_001, 200_000_000)), // TTFT = 1200ms
            Some((1_770_000_003, 200_000_000)),
            (500, 40, 0, 100),
            "resp-1",
            None, // defaults to gen 0
        );
        let step2 = pb_step_metadata(
            (1_770_000_002, 0),
            Some((1_770_000_002, 500_000_000)),
            Some((1_770_000_005, 200_000_000)), // total = 5200ms, decode = 4000ms
            (500, 200, 50, 100),
            "resp-1",
            Some(0),
        );
        conn.execute("INSERT INTO steps VALUES (1, ?1)", params![step1])
            .unwrap();
        conn.execute("INSERT INTO steps VALUES (2, ?1)", params![step2])
            .unwrap();
        drop(conn);

        let roots = vec![AntigravityRoot {
            scope: "",
            path: root.to_path_buf(),
        }];
        let sessions = collect_antigravity_sessions_from_roots(&roots);
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].session_id,
            format!("antigravity::{conv_id}")
        );

        let (meta, requests) = parse_antigravity_session_file(&sessions[0]).unwrap();
        assert_eq!(meta.session_name.as_deref(), Some("Add Antigravity Reader"));
        assert_eq!(meta.cwd.as_deref(), Some("/Users/alice/Code/UsageMeter"));
        assert_eq!(meta.project_name.as_deref(), Some("UsageMeter"));
        assert_eq!(requests.len(), 1);

        let req = &requests[0];
        assert_eq!(req.message_id, "ag:resp:resp-1");
        assert_eq!(req.model, "gemini-3.8-flash");
        assert_eq!(req.input_tokens, 500);
        assert_eq!(req.output_tokens, 200);
        assert_eq!(req.cache_create_tokens, 50);
        assert_eq!(req.cache_read_tokens, 100);
        assert_eq!(req.total_tokens, 850);
        assert_eq!(req.ttft_ms, Some(1200));
        assert_eq!(req.duration_ms, Some(5200));
        // decode time = 5200 - 1200 = 4000ms => 200 / 4.0 = 50.0 tok/s
        assert!((req.output_tokens_per_second.unwrap() - 50.0).abs() < 1e-6);
    }

    #[test]
    fn falls_back_to_transcript_jsonl_and_extracts_prompts() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let conv_id = "cli-session-abc";
        let logs_dir = root
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        let transcript = logs_dir.join("transcript_full.jsonl");
        let content = concat!(
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-04-01T10:00:00Z","content":"<USER_REQUEST>\n帮我分析 Antigravity 本地日志\n</USER_REQUEST>"}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-04-01T10:00:02Z","model":"gemini-3.8-flash-n","input_tokens":700,"cache_read_tokens":300,"output_tokens":50}"#,
            "\n",
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-04-01T10:00:05Z","model":"gemini-3.8-flash-n","input_tokens":700,"cache_read_tokens":300,"output_tokens":120}"#,
            "\n",
            r#"{"step_index":2,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-04-01T10:01:00Z","content":"继续实现测试"}"#,
            "\n"
        );
        fs::write(&transcript, content).unwrap();

        let roots = vec![AntigravityRoot {
            scope: "cli",
            path: root.to_path_buf(),
        }];
        let sessions = collect_antigravity_sessions_from_roots(&roots);
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].session_id,
            "antigravity::cli:cli-session-abc"
        );

        let (meta, requests) = parse_antigravity_session_file(&sessions[0]).unwrap();
        assert_eq!(meta.topic.as_deref(), Some("帮我分析 Antigravity 本地日志"));
        assert_eq!(meta.last_prompt.as_deref(), Some("继续实现测试"));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].model, "gemini-3.8-flash");
        assert_eq!(requests[0].input_tokens, 700);
        assert_eq!(requests[0].cache_read_tokens, 300);
        assert_eq!(requests[0].output_tokens, 120);
        assert_eq!(requests[0].total_tokens, 1120);
    }

    #[test]
    fn summary_update_only_invalidates_target_conversation_fingerprint() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("conversations")).unwrap();

        for id in ["conv-a", "conv-b"] {
            let conn = Connection::open(root.join("conversations").join(format!("{id}.db"))).unwrap();
            conn.execute(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB)",
                [],
            )
            .unwrap();
        }

        let sum_conn = Connection::open(root.join("conversation_summaries.db")).unwrap();
        sum_conn
            .execute(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    preview TEXT,
                    workspace_uris TEXT,
                    parent_conversation_id TEXT
                )",
                [],
            )
            .unwrap();
        sum_conn
            .execute(
                "INSERT INTO conversation_summaries VALUES ('conv-a', 'Old A', '', '', ''), ('conv-b', 'Keep B', '', '', '')",
                [],
            )
            .unwrap();

        let roots = vec![AntigravityRoot {
            scope: "",
            path: root.to_path_buf(),
        }];
        let before: HashMap<String, u64> = collect_antigravity_sessions_from_roots(&roots)
            .into_iter()
            .map(|s| (s.session_id, s.fingerprint))
            .collect();

        // Update only conv-a's summary row
        sum_conn
            .execute(
                "UPDATE conversation_summaries SET title = 'New A' WHERE conversation_id = 'conv-a'",
                [],
            )
            .unwrap();
        drop(sum_conn);

        let after: HashMap<String, u64> = collect_antigravity_sessions_from_roots(&roots)
            .into_iter()
            .map(|s| (s.session_id, s.fingerprint))
            .collect();

        assert_ne!(
            before.get("antigravity::conv-a"),
            after.get("antigravity::conv-a")
        );
        assert_eq!(
            before.get("antigravity::conv-b"),
            after.get("antigravity::conv-b")
        );
    }

    #[test]
    fn unreadable_db_without_transcript_returns_error_to_preserve_cache() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("conversations")).unwrap();
        let bad_db = root.join("conversations").join("corrupt-conv.db");
        fs::write(&bad_db, b"not a valid sqlite database").unwrap();

        let roots = vec![AntigravityRoot {
            scope: "",
            path: root.to_path_buf(),
        }];
        let sessions = collect_antigravity_sessions_from_roots(&roots);
        assert_eq!(sessions.len(), 1);
        assert!(parse_antigravity_session_file(&sessions[0]).is_err());
    }

    #[test]
    fn forked_conversations_share_global_response_message_id() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("conversations")).unwrap();

        for conv_id in ["orig-conv", "fork-conv"] {
            let conn =
                Connection::open(root.join("conversations").join(format!("{conv_id}.db"))).unwrap();
            conn.execute(
                "CREATE TABLE steps (idx INTEGER PRIMARY KEY, metadata BLOB)",
                [],
            )
            .unwrap();
            let step = pb_step_metadata(
                (1_770_000_000, 0),
                None,
                None,
                (100, 50, 0, 0),
                "shared-resp-42",
                None,
            );
            conn.execute("INSERT INTO steps VALUES (1, ?1)", params![step])
                .unwrap();
        }

        let roots = vec![AntigravityRoot {
            scope: "",
            path: root.to_path_buf(),
        }];
        let sessions = collect_antigravity_sessions_from_roots(&roots);
        assert_eq!(sessions.len(), 2);

        let (_, reqs_0) = parse_antigravity_session_file(&sessions[0]).unwrap();
        let (_, reqs_1) = parse_antigravity_session_file(&sessions[1]).unwrap();
        assert_eq!(reqs_0[0].message_id, "ag:resp:shared-resp-42");
        assert_eq!(reqs_0[0].message_id, reqs_1[0].message_id);
    }

    #[test]
    fn transcript_fallback_accepts_full_cache_hit_without_input_tokens_field() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let logs_dir = root
            .join("brain")
            .join("cache-hit-conv")
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript = logs_dir.join("transcript_full.jsonl");
        fs::write(
            &transcript,
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-04-01T10:00:05Z","model":"gemini-3.8-flash","cache_read_tokens":900,"output_tokens":60}"#,
        )
        .unwrap();

        let roots = vec![AntigravityRoot {
            scope: "cli",
            path: root.to_path_buf(),
        }];
        let sessions = collect_antigravity_sessions_from_roots(&roots);
        let (_, requests) = parse_antigravity_session_file(&sessions[0]).unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].input_tokens, 0);
        assert_eq!(requests[0].cache_read_tokens, 900);
        assert_eq!(requests[0].output_tokens, 60);
        assert_eq!(requests[0].total_tokens, 960);
    }
}
