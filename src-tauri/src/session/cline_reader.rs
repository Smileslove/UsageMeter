//! Cline / Roo Code 本地会话读取模块（纯本地，不涉及代理或官方额度）
//!
//! 同时支持两类本地存储格式：
//! 1. **Cline CLI v3** (`~/.cline/data/sessions/<id>/<id>.messages.json` + `<id>.json` + 子代理 `*.messages.json`)
//!    - 支持 `$CLINE_SESSION_DATA_DIR` / `$CLINE_DATA_DIR` / `$CLINE_DIR` 环境变量覆盖
//!    - 支持 `metadata.fork.forkedAt` 截断，避免 fork 会话重复计入分叉前历史消息
//!    - AI SDK 语义：`inputTokens` 包含缓存，扣除 `cacheReadTokens + cacheWriteTokens` 归一化为非缓存输入
//! 2. **Cline / Roo Code / Kilo Code IDE 扩展** (`<IDE>/User/globalStorage/<ext_id>/tasks/<task_id>/ui_messages.json`)
//!    - 自动扫描 macOS / Windows / Linux 下 VS Code、VS Code Insiders、Cursor、Windsurf、VSCodium 的扩展目录
//!    - 解析 `say == "api_req_started"` 载荷中的精确 `tokensIn`、`tokensOut`、`cacheWrites`、`cacheReads` 与 `cost`

use super::constants::TOOL_CLINE;
use super::meta::{LocalRequestRecord, SessionFile, SessionMeta};
use super::shared::{
    extract_project_name, parse_u64_from_value, truncate_string,
};
use super::source::{ParsedSessionData, SessionSource, SourceSnapshot, SourceUpdateMode};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const CLINE_SOURCE_KIND: &str = "cline_local";
const CLINE_FALLBACK_MODEL: &str = "cline";

const IDE_APP_NAMES: &[&str] = &[
    "Code",
    "Code - Insiders",
    "Cursor",
    "Windsurf",
    "VSCodium",
];

const IDE_EXTENSION_IDS: &[(&str, &str)] = &[
    ("saoudrizwan.claude-dev", "cline-ext"),
    ("rooveterinaryinc.roo-cline", "roo"),
    ("kilocode.kilo-code", "kilo"),
];

pub(super) struct ClineSource;

#[derive(Debug, Clone)]
enum ClineRoot {
    CliSessions(PathBuf),
    IdeTasks { scope: String, path: PathBuf },
}

impl SessionSource for ClineSource {
    fn tool_id(&self) -> &'static str {
        TOOL_CLINE
    }

    fn scan(&self) -> SourceSnapshot {
        let roots = discover_cline_roots();
        let sessions = collect_cline_sessions_from_roots(&roots);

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
        let (meta, requests) = parse_cline_session_file(session)?;
        Ok(ParsedSessionData { meta, requests })
    }
}

fn discover_cline_roots() -> Vec<ClineRoot> {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();

    // 1. Cline CLI v3 sessions 目录
    if let Some(cli_dir) = resolve_cline_cli_sessions_dir() {
        if cli_dir.is_dir() {
            let key = fs::canonicalize(&cli_dir).unwrap_or_else(|_| cli_dir.clone());
            if seen.insert(key) {
                roots.push(ClineRoot::CliSessions(cli_dir));
            }
        }
    }

    // 2. VS Code / Cursor / Windsurf / VSCodium 下的 Cline / Roo Code / Kilo Code 扩展任务目录
    if let Some(config_base) = dirs::config_dir() {
        for app in IDE_APP_NAMES {
            let storage = config_base.join(app).join("User").join("globalStorage");
            if !storage.is_dir() {
                continue;
            }
            for (ext_id, ext_scope) in IDE_EXTENSION_IDS {
                let tasks_dir = storage.join(ext_id).join("tasks");
                if !tasks_dir.is_dir() {
                    continue;
                }
                let key = fs::canonicalize(&tasks_dir).unwrap_or_else(|_| tasks_dir.clone());
                if seen.insert(key) {
                    let app_slug = app.to_ascii_lowercase().replace(' ', "-");
                    roots.push(ClineRoot::IdeTasks {
                        scope: format!("{ext_scope}:{app_slug}"),
                        path: tasks_dir,
                    });
                }
            }
        }
    }

    roots
}

fn resolve_cline_cli_sessions_dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("CLINE_SESSION_DATA_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let Some(v) = std::env::var_os("CLINE_DATA_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v).join("sessions"));
    }
    if let Some(v) = std::env::var_os("CLINE_DIR").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v).join("data").join("sessions"));
    }
    dirs::home_dir().map(|h| h.join(".cline").join("data").join("sessions"))
}

fn collect_cline_sessions_from_roots(roots: &[ClineRoot]) -> Vec<SessionFile> {
    let mut sessions = Vec::new();

    for root in roots {
        match root {
            ClineRoot::CliSessions(dir) => collect_cli_sessions(dir, &mut sessions),
            ClineRoot::IdeTasks { scope, path } => collect_ide_tasks(scope, path, &mut sessions),
        }
    }

    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_modified));
    sessions
}

fn collect_cli_sessions(sessions_dir: &Path, out: &mut Vec<SessionFile>) {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(raw_id) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if raw_id.is_empty() || raw_id.starts_with('.') {
            continue;
        }

        let main_messages = dir.join(format!("{raw_id}.messages.json"));
        let manifest = dir.join(format!("{raw_id}.json"));

        let mut msg_files: Vec<PathBuf> = Vec::new();
        if let Ok(files) = fs::read_dir(&dir) {
            for f in files.flatten() {
                let p = f.path();
                if p.is_file()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".messages.json"))
                {
                    msg_files.push(p);
                }
            }
        }
        if msg_files.is_empty() {
            continue;
        }
        msg_files.sort();

        let session_id = format!("{TOOL_CLINE}::cli:{raw_id}");
        let mut transcript_paths = Vec::new();
        let mut total_size = 0u64;
        let mut last_modified = 0i64;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        session_id.hash(&mut hasher);

        for p in &msg_files {
            let stamp = file_stamp(p);
            total_size = total_size.saturating_add(stamp.0);
            last_modified = last_modified.max(stamp.1 / 1_000_000_000);
            stamp.hash(&mut hasher);
            transcript_paths.push(p.to_string_lossy().to_string());
        }
        if manifest.is_file() {
            let stamp = file_stamp(&manifest);
            total_size = total_size.saturating_add(stamp.0);
            last_modified = last_modified.max(stamp.1 / 1_000_000_000);
            stamp.hash(&mut hasher);
            transcript_paths.push(manifest.to_string_lossy().to_string());
        }

        if total_size == 0 {
            continue;
        }

        let primary = if main_messages.is_file() {
            main_messages
        } else {
            msg_files[0].clone()
        };

        out.push(SessionFile {
            session_id,
            tool: TOOL_CLINE.to_string(),
            project_path: String::new(),
            file_path: primary.to_string_lossy().to_string(),
            transcript_paths,
            file_size: total_size,
            last_modified,
            fingerprint: hasher.finish(),
        });
    }
}

fn collect_ide_tasks(scope: &str, tasks_dir: &Path, out: &mut Vec<SessionFile>) {
    let Ok(entries) = fs::read_dir(tasks_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let task_dir = entry.path();
        if !task_dir.is_dir() {
            continue;
        }
        let Some(task_id) = task_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if task_id.is_empty() || task_id.starts_with('.') {
            continue;
        }
        let ui_messages = task_dir.join("ui_messages.json");
        if !ui_messages.is_file() {
            continue;
        }
        let stamp = file_stamp(&ui_messages);
        if stamp.0 < 10 {
            continue;
        }

        let session_id = format!("{TOOL_CLINE}::{scope}:{task_id}");
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        session_id.hash(&mut hasher);
        stamp.hash(&mut hasher);

        let mut transcript_paths = vec![ui_messages.to_string_lossy().to_string()];
        let meta_file = task_dir.join("task_metadata.json");
        if meta_file.is_file() {
            let meta_stamp = file_stamp(&meta_file);
            meta_stamp.hash(&mut hasher);
            transcript_paths.push(meta_file.to_string_lossy().to_string());
        }

        out.push(SessionFile {
            session_id,
            tool: TOOL_CLINE.to_string(),
            project_path: String::new(),
            file_path: ui_messages.to_string_lossy().to_string(),
            transcript_paths,
            file_size: stamp.0,
            last_modified: stamp.1 / 1_000_000_000,
            fingerprint: hasher.finish(),
        });
    }
}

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

pub(super) fn parse_cline_session_file(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
    if session.file_path.ends_with("ui_messages.json") {
        parse_ide_task_session(session)
    } else {
        parse_cli_session(session)
    }
}

/// 解析 Cline CLI v3 会话目录（`<id>.json` manifest + `<id>.messages.json` + 子代理 `*.messages.json`）。
fn parse_cli_session(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
    let primary_path = Path::new(&session.file_path);
    let session_dir = primary_path.parent();
    let raw_id = session_dir
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or(&session.session_id);

    // 1. 读取 manifest (<id>.json)
    let mut cwd: Option<String> = None;
    let mut session_name: Option<String> = None;
    let mut manifest_prompt: Option<String> = None;
    let mut forked_at_ms: Option<i64> = None;

    if let Some(dir) = session_dir {
        let manifest_path = dir.join(format!("{raw_id}.json"));
        if let Ok(raw) = fs::read_to_string(&manifest_path) {
            if let Ok(json) = serde_json::from_str::<Value>(&raw) {
                cwd = json
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                session_name = json
                    .get("metadata")
                    .and_then(|m| m.get("title"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                manifest_prompt = json
                    .get("prompt")
                    .and_then(Value::as_str)
                    .and_then(clean_cline_prompt);
                forked_at_ms = json
                    .get("metadata")
                    .and_then(|m| m.get("fork"))
                    .and_then(|f| f.get("forkedAt"))
                    .and_then(Value::as_str)
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.timestamp_millis());
            }
        }
    }

    // 2. 遍历所有 *.messages.json（主会话 + 子代理）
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
    let mut first_user_prompt: Option<String> = None;
    let mut last_user_prompt: Option<String> = None;

    let msg_paths: Vec<PathBuf> = session
        .transcript_paths
        .iter()
        .filter(|p| p.ends_with(".messages.json"))
        .map(PathBuf::from)
        .collect();

    for path in msg_paths {
        let raw = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let doc: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
        let Some(messages) = doc.get("messages").and_then(Value::as_array) else {
            continue;
        };

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("messages");
        let is_subagent = file_name != format!("{raw_id}.messages.json");

        for (idx, msg) in messages.iter().enumerate() {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            let ts_ms = msg.get("ts").and_then(Value::as_i64).unwrap_or(0);

            if role == "user" && !is_subagent {
                if let Some(prompt) = extract_cline_message_text(msg.get("content"))
                    .and_then(|s| clean_cline_prompt(&s))
                {
                    if first_user_prompt.is_none() {
                        first_user_prompt = Some(prompt.clone());
                    }
                    last_user_prompt = Some(prompt);
                }
            }

            if let Some(cutoff) = forked_at_ms {
                if ts_ms > 0 && ts_ms < cutoff {
                    continue;
                }
            }

            if role != "assistant" {
                continue;
            }
            let Some(metrics) = msg.get("metrics") else {
                continue;
            };
            let raw_input = metrics
                .get("inputTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let output = metrics
                .get("outputTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let cache_read = metrics
                .get("cacheReadTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let cache_create = metrics
                .get("cacheWriteTokens")
                .and_then(parse_u64_from_value)
                .unwrap_or(0);
            let input = raw_input
                .saturating_sub(cache_read)
                .saturating_sub(cache_create);
            let total_tokens = input
                .saturating_add(output)
                .saturating_add(cache_create)
                .saturating_add(cache_read);
            if total_tokens == 0 {
                continue;
            }

            let model = msg
                .get("modelInfo")
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(CLINE_FALLBACK_MODEL)
                .to_string();
            if seen_models.insert(model.clone()) {
                models.push(model.clone());
            }

            let ts_secs = if ts_ms > 10_000_000_000 {
                ts_ms / 1000
            } else if ts_ms > 0 {
                ts_ms
            } else {
                session.last_modified
            };
            if ts_secs > 0 {
                start_time = start_time.min(ts_secs);
                end_time = end_time.max(ts_secs);
            }

            let message_id = format!("cline:{raw_id}:{file_name}:{idx}:{ts_ms}");
            message_ids.push(message_id.clone());

            total_input = total_input.saturating_add(input);
            total_output = total_output.saturating_add(output);
            total_cache_create = total_cache_create.saturating_add(cache_create);
            total_cache_read = total_cache_read.saturating_add(cache_read);

            requests.push(LocalRequestRecord {
                provider_evidence: None,
                session_id: session.session_id.clone(),
                tool: TOOL_CLINE.to_string(),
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
                is_subagent,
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
        start_time = session.last_modified;
    }
    if end_time == 0 {
        end_time = session.last_modified;
    }

    let project_name = cwd.as_deref().and_then(extract_project_name);
    let topic = manifest_prompt
        .or(first_user_prompt)
        .or_else(|| session_name.clone())
        .map(|s| truncate_string(&s, 50));
    let last_prompt = last_user_prompt.map(|s| truncate_string(&s, 100));

    let meta = SessionMeta {
        session_id: session.session_id.clone(),
        tool: TOOL_CLINE.to_string(),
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
        source: CLINE_SOURCE_KIND.to_string(),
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

/// 解析 VS Code / Cursor / Windsurf 扩展的 `tasks/<task_id>/ui_messages.json`（Cline / Roo Code / Kilo Code）。
fn parse_ide_task_session(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
    let ui_path = Path::new(&session.file_path);
    let raw = fs::read_to_string(ui_path)
        .map_err(|e| format!("failed to read {}: {e}", ui_path.display()))?;
    let messages: Vec<Value> = serde_json::from_str(&raw)
        .map_err(|e| format!("failed to parse {}: {e}", ui_path.display()))?;

    let task_id = ui_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or(&session.session_id);

    // 尝试从同目录 task_metadata.json 读取模型/工作区
    let mut default_model: Option<String> = None;
    let mut cwd: Option<String> = None;
    if let Some(dir) = ui_path.parent() {
        let meta_path = dir.join("task_metadata.json");
        if let Ok(meta_raw) = fs::read_to_string(&meta_path) {
            if let Ok(meta_json) = serde_json::from_str::<Value>(&meta_raw) {
                default_model = meta_json
                    .get("model_usage")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.last())
                    .and_then(|m| m.get("model_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                cwd = meta_json
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
        }
    }

    let mut requests = Vec::new();
    let mut models = Vec::new();
    let mut seen_models = BTreeSet::new();
    let mut message_ids = Vec::new();
    let mut total_input = 0u64;
    let mut total_output = 0u64;
    let mut total_cache_create = 0u64;
    let mut total_cache_read = 0u64;
    let mut total_explicit_cost = 0.0f64;
    let mut has_explicit_cost = false;
    let mut start_time = i64::MAX;
    let mut end_time = 0i64;
    let mut first_prompt: Option<String> = None;
    let mut last_prompt: Option<String> = None;

    for (idx, msg) in messages.iter().enumerate() {
        let msg_type = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let say = msg.get("say").and_then(Value::as_str).unwrap_or("");
        let ts_ms = msg.get("ts").and_then(Value::as_i64).unwrap_or(0);

        if msg_type == "say" && say == "text" {
            if let Some(text) = msg.get("text").and_then(Value::as_str).and_then(clean_cline_prompt)
            {
                if first_prompt.is_none() {
                    first_prompt = Some(text.clone());
                }
                last_prompt = Some(text);
            }
            continue;
        }

        if msg_type != "say" || say != "api_req_started" {
            continue;
        }
        let Some(text_raw) = msg.get("text").and_then(Value::as_str) else {
            continue;
        };
        let Ok(payload) = serde_json::from_str::<Value>(text_raw) else {
            continue;
        };

        let input = payload
            .get("tokensIn")
            .and_then(parse_u64_from_value)
            .unwrap_or(0);
        let output = payload
            .get("tokensOut")
            .and_then(parse_u64_from_value)
            .unwrap_or(0);
        let cache_create = payload
            .get("cacheWrites")
            .and_then(parse_u64_from_value)
            .unwrap_or(0);
        let cache_read = payload
            .get("cacheReads")
            .and_then(parse_u64_from_value)
            .unwrap_or(0);
        let total_tokens = input
            .saturating_add(output)
            .saturating_add(cache_create)
            .saturating_add(cache_read);
        if total_tokens == 0 {
            continue;
        }

        let explicit_cost = payload
            .get("cost")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c > 0.0);
        if let Some(c) = explicit_cost {
            total_explicit_cost += c;
            has_explicit_cost = true;
        }

        let model = payload
            .get("model")
            .or_else(|| payload.get("modelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| default_model.clone())
            .unwrap_or_else(|| CLINE_FALLBACK_MODEL.to_string());
        if seen_models.insert(model.clone()) {
            models.push(model.clone());
        }

        let ts_secs = if ts_ms > 10_000_000_000 {
            ts_ms / 1000
        } else if ts_ms > 0 {
            ts_ms
        } else {
            session.last_modified
        };
        if ts_secs > 0 {
            start_time = start_time.min(ts_secs);
            end_time = end_time.max(ts_secs);
        }

        let message_id = format!("cline-ide:{task_id}:{idx}:{ts_ms}");
        message_ids.push(message_id.clone());

        total_input = total_input.saturating_add(input);
        total_output = total_output.saturating_add(output);
        total_cache_create = total_cache_create.saturating_add(cache_create);
        total_cache_read = total_cache_read.saturating_add(cache_read);

        requests.push(LocalRequestRecord {
            provider_evidence: None,
            session_id: session.session_id.clone(),
            tool: TOOL_CLINE.to_string(),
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
            explicit_estimated_cost: explicit_cost,
            source_file_present: None,
            duration_ms: None,
            ttft_ms: None,
            output_tokens_per_second: None,
        });
    }

    if start_time == i64::MAX {
        start_time = session.last_modified;
    }
    if end_time == 0 {
        end_time = session.last_modified;
    }

    let project_name = cwd.as_deref().and_then(extract_project_name);
    let meta = SessionMeta {
        session_id: session.session_id.clone(),
        tool: TOOL_CLINE.to_string(),
        cwd,
        project_path: None,
        project_name,
        topic: first_prompt.map(|s| truncate_string(&s, 50)),
        last_prompt: last_prompt.map(|s| truncate_string(&s, 100)),
        session_name: None,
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
        source: CLINE_SOURCE_KIND.to_string(),
        message_ids,
        explicit_estimated_cost: has_explicit_cost.then_some(total_explicit_cost),
        total_reasoning_tokens: 0,
        total_elapsed_ms: 0,
        explicit_cost: None,
        explicit_cost_currency: None,
        usage_sources: BTreeMap::new(),
        estimated: false,
    };

    Ok((meta, requests))
}

fn extract_cline_message_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = item.get("text").and_then(Value::as_str) {
                    parts.push(t);
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn clean_cline_prompt(raw: &str) -> Option<String> {
    // 剥离 <user_input ...> / </user_input> / <task> 等包装标签
    let mut cleaned = raw.trim().to_string();
    for tag in ["<task>", "</task>", "</user_input>", "</user_command>"] {
        cleaned = cleaned.replace(tag, " ");
    }
    while let Some(start) = cleaned.find("<user_input") {
        if let Some(end_rel) = cleaned[start..].find('>') {
            cleaned.replace_range(start..start + end_rel + 1, " ");
        } else {
            break;
        }
    }
    let collapsed = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_cline_cli_session_with_fork_cutoff_and_cache_normalization() {
        let dir = tempdir().unwrap();
        let sess_dir = dir.path().join("sess-fork-1");
        fs::create_dir_all(&sess_dir).unwrap();

        fs::write(
            sess_dir.join("sess-fork-1.json"),
            r#"{
                "session_id": "sess-fork-1",
                "started_at": "2026-04-01T10:00:00Z",
                "cwd": "/Users/alice/Code/UsageMeter",
                "prompt": "<user_input mode=\"act\">Refactor parser</user_input>",
                "metadata": {
                    "title": "Parser Refactor",
                    "fork": { "forkedAt": "2026-04-01T10:05:00Z" }
                }
            }"#,
        )
        .unwrap();

        let before_fork_ms = chrono::DateTime::parse_from_rfc3339("2026-04-01T10:02:00Z")
            .unwrap()
            .timestamp_millis();
        let after_fork_ms = chrono::DateTime::parse_from_rfc3339("2026-04-01T10:06:00Z")
            .unwrap()
            .timestamp_millis();

        let messages = format!(
            r#"{{
                "messages": [
                    {{
                        "role": "assistant",
                        "ts": {before_fork_ms},
                        "modelInfo": {{ "id": "claude-sonnet-4-5" }},
                        "metrics": {{ "inputTokens": 9999, "outputTokens": 500, "cacheReadTokens": 0, "cacheWriteTokens": 0 }}
                    }},
                    {{
                        "role": "assistant",
                        "ts": {after_fork_ms},
                        "modelInfo": {{ "id": "claude-sonnet-4-5" }},
                        "metrics": {{ "inputTokens": 1000, "outputTokens": 200, "cacheReadTokens": 600, "cacheWriteTokens": 100 }}
                    }}
                ]
            }}"#
        );
        fs::write(sess_dir.join("sess-fork-1.messages.json"), messages).unwrap();

        let sessions =
            collect_cline_sessions_from_roots(&[ClineRoot::CliSessions(dir.path().to_path_buf())]);
        assert_eq!(sessions.len(), 1);
        let (meta, reqs) = parse_cline_session_file(&sessions[0]).unwrap();
        assert_eq!(meta.session_name.as_deref(), Some("Parser Refactor"));
        assert_eq!(meta.project_name.as_deref(), Some("UsageMeter"));
        assert_eq!(meta.topic.as_deref(), Some("Refactor parser"));
        // Pre-fork message excluded
        assert_eq!(reqs.len(), 1);
        // non-cache input = 1000 - 600 - 100 = 300
        assert_eq!(reqs[0].input_tokens, 300);
        assert_eq!(reqs[0].output_tokens, 200);
        assert_eq!(reqs[0].cache_read_tokens, 600);
        assert_eq!(reqs[0].cache_create_tokens, 100);
        assert_eq!(reqs[0].total_tokens, 1200);
    }

    #[test]
    fn parses_ide_extension_ui_messages_for_cline_and_roo_code() {
        let dir = tempdir().unwrap();
        let task_dir = dir.path().join("1743500000000");
        fs::create_dir_all(&task_dir).unwrap();

        fs::write(
            task_dir.join("task_metadata.json"),
            r#"{"cwd":"/Users/alice/Code/App","model_usage":[{"model_id":"claude-3-7-sonnet"}]}"#,
        )
        .unwrap();

        let ui_messages = r#"[
            {"ts": 1743500001000, "type": "say", "say": "text", "text": "<task>Fix login bug</task>"},
            {"ts": 1743500005000, "type": "say", "say": "api_req_started", "text": "{\"tokensIn\":1500,\"tokensOut\":400,\"cacheWrites\":200,\"cacheReads\":8000,\"cost\":0.032}"}
        ]"#;
        fs::write(task_dir.join("ui_messages.json"), ui_messages).unwrap();

        let sessions = collect_cline_sessions_from_roots(&[ClineRoot::IdeTasks {
            scope: "roo:code".to_string(),
            path: dir.path().to_path_buf(),
        }]);
        assert_eq!(sessions.len(), 1);
        let (meta, reqs) = parse_cline_session_file(&sessions[0]).unwrap();
        assert_eq!(meta.topic.as_deref(), Some("Fix login bug"));
        assert_eq!(meta.project_name.as_deref(), Some("App"));
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].model, "claude-3-7-sonnet");
        assert_eq!(reqs[0].input_tokens, 1500);
        assert_eq!(reqs[0].output_tokens, 400);
        assert_eq!(reqs[0].cache_create_tokens, 200);
        assert_eq!(reqs[0].cache_read_tokens, 8000);
        assert_eq!(reqs[0].explicit_estimated_cost, Some(0.032));
    }
}
