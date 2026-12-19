//! Codex 会话文件解析器
//!
//! 解析 `~/.codex/sessions/**/rollout-*.jsonl` 格式的 Codex 会话日志，
//! 提取 token_count 差分事实和会话元信息。

use super::meta::{LocalRequestRecord, SessionFile, SessionMeta};
use super::shared::{
    bounded_duration_ms, estimate_local_output_tps, extract_fast_line_timestamp_ms,
    extract_project_name, extract_timestamp, extract_timestamp_ms, parse_u64_from_value,
    truncate_string,
};
use super::source::{ParsedSessionData, SessionSource, SourceSnapshot, SourceUpdateMode};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// rollout 身份缓存：path → identity。
///
/// session_meta 行在 rollout 文件创建时写入且随后不变（追加事件不影响前 20
/// 行），身份对同一路径是稳定的；缓存后每轮扫描只需 stat，不再打开每个
/// rollout 文件读头部（数百个文件的 open+read 是扫描热点）。
/// 读取失败/头部尚无 session_meta（刚创建还没 flush）不缓存，下轮重试。
static CODEX_IDENTITY_CACHE: OnceLock<Mutex<HashMap<PathBuf, CodexRolloutIdentity>>> =
    OnceLock::new();

fn codex_identity_cache() -> &'static Mutex<HashMap<PathBuf, CodexRolloutIdentity>> {
    CODEX_IDENTITY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn inspect_codex_rollout_identity_cached(path: &Path) -> Option<CodexRolloutIdentity> {
    {
        let cache = codex_identity_cache()
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Some(identity) = cache.get(path) {
            return Some(identity.clone());
        }
    }
    let identity = inspect_codex_rollout_identity(path)?;
    let mut cache = codex_identity_cache()
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    cache.insert(path.to_path_buf(), identity.clone());
    Some(identity)
}

pub(super) struct CodexSource;

impl SessionSource for CodexSource {
    fn tool_id(&self) -> &'static str {
        super::constants::TOOL_CODEX
    }

    fn scan(&self) -> SourceSnapshot {
        let mut sessions = Vec::new();
        if let Some(codex_home) = codex_home_dir() {
            sessions.extend(collect_codex_home_session_files(&codex_home));
        }
        // 额外扫描 WSL 发行版内的 Codex sessions（仅 Windows，且 wslScan 开启时）。
        #[cfg(windows)]
        if let Some(cfg) = super::wsl::scan_config_if_enabled() {
            for root in super::wsl::codex_session_roots(&cfg) {
                if root.exists() {
                    if let Some(codex_home) = root.parent() {
                        sessions.extend(collect_codex_home_session_files(codex_home));
                    }
                }
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.last_modified));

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
        let data = try_parse_codex_session_file(session)?;
        Ok(ParsedSessionData {
            meta: data.meta,
            requests: data.requests,
        })
    }
}

/// Codex 解析结果，供 scanner.rs 消费。
pub(super) struct CodexParsedData {
    pub(super) meta: SessionMeta,
    pub(super) requests: Vec<LocalRequestRecord>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct CodexCumulativeTokens {
    input: u64,
    output: u64,
    reasoning: u64,
    cache_create: u64,
    cache_read: u64,
}

#[derive(Clone, Debug)]
pub(super) struct CodexRolloutIdentity {
    pub(super) root_session_id: String,
    pub(super) cwd: Option<String>,
    pub(super) is_subagent: bool,
    /// When this rollout is a fork, the Unix timestamp (seconds) at which the fork was
    /// created. All replayed events from the original session carry this same outer
    /// timestamp, so we can skip them to avoid double-counting.
    pub(super) fork_start_ts: Option<i64>,
}

pub(super) fn collect_codex_session_files(root: &Path) -> Vec<SessionFile> {
    #[derive(Default)]
    struct SessionGroupBuilder {
        session_id: String,
        project_path: String,
        primary_file_path: Option<String>,
        transcript_paths: Vec<String>,
        file_size: u64,
        last_modified: i64,
        fingerprint: u64,
    }

    let mut groups: HashMap<String, SessionGroupBuilder> = HashMap::new();

    for path in collect_codex_rollout_files(root) {
        let Some(identity) = inspect_codex_rollout_identity_cached(&path) else {
            continue;
        };

        let metadata = std::fs::metadata(path.as_path()).ok();
        let file_size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
        if file_size < 10 {
            continue;
        }

        let last_modified = metadata
            .and_then(|m| m.modified().ok())
            .map(|t| {
                t.duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64
            })
            .unwrap_or(0);

        let unique_id = format!(
            "{}::{}",
            super::constants::TOOL_CODEX,
            identity.root_session_id
        );
        let project_name = identity
            .cwd
            .as_deref()
            .and_then(extract_project_name)
            .unwrap_or_default();
        let group = groups
            .entry(unique_id.clone())
            .or_insert_with(|| SessionGroupBuilder {
                session_id: unique_id.clone(),
                project_path: project_name.to_string(),
                ..Default::default()
            });

        let path_string = path.to_string_lossy().to_string();
        if group.primary_file_path.is_none() || !identity.is_subagent {
            group.primary_file_path = Some(path_string.clone());
        }
        group.transcript_paths.push(path_string.clone());
        group.file_size += file_size;
        group.last_modified = group.last_modified.max(last_modified);

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path_string.hash(&mut hasher);
        file_size.hash(&mut hasher);
        last_modified.hash(&mut hasher);
        group.fingerprint ^= hasher.finish();
    }

    groups
        .into_values()
        .map(|mut group| {
            group.transcript_paths.sort();
            SessionFile {
                session_id: group.session_id,
                tool: super::constants::TOOL_CODEX.to_string(),
                project_path: group.project_path,
                file_path: group
                    .primary_file_path
                    .or_else(|| group.transcript_paths.first().cloned())
                    .unwrap_or_default(),
                transcript_paths: group.transcript_paths,
                file_size: group.file_size,
                last_modified: group.last_modified,
                fingerprint: group.fingerprint,
            }
        })
        .filter(|session| !session.file_path.is_empty() && !session.transcript_paths.is_empty())
        .collect()
}

fn codex_home_dir() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
}

fn collect_codex_home_session_files(codex_home: &Path) -> Vec<SessionFile> {
    let sessions_root = codex_home.join("sessions");
    let archived_root = codex_home.join("archived_sessions");
    let mut sessions = collect_codex_session_files(&sessions_root);
    let active_relative_paths: BTreeSet<PathBuf> = sessions
        .iter()
        .flat_map(|session| session.transcript_paths.iter())
        .filter_map(|path| Path::new(path).strip_prefix(&sessions_root).ok())
        .map(Path::to_path_buf)
        .collect();

    for mut archived in collect_codex_session_files(&archived_root) {
        archived.transcript_paths.retain(|path| {
            Path::new(path)
                .strip_prefix(&archived_root)
                .map(|relative| !active_relative_paths.contains(relative))
                .unwrap_or(true)
        });
        if archived.transcript_paths.is_empty() {
            continue;
        }
        archived.file_path = archived
            .transcript_paths
            .first()
            .cloned()
            .unwrap_or_default();
        archived.file_size = archived
            .transcript_paths
            .iter()
            .filter_map(|path| fs::metadata(path).ok().map(|metadata| metadata.len()))
            .sum();
        sessions.push(archived);
    }
    let mut by_session = HashMap::<String, SessionFile>::new();
    for mut session in sessions {
        let Some(existing) = by_session.get_mut(&session.session_id) else {
            by_session.insert(session.session_id.clone(), session);
            continue;
        };
        existing.file_size += session.file_size;
        existing.last_modified = existing.last_modified.max(session.last_modified);
        existing.fingerprint ^= session.fingerprint;
        existing
            .transcript_paths
            .append(&mut session.transcript_paths);
        existing.transcript_paths.sort();
        existing.transcript_paths.dedup();
    }
    by_session.into_values().collect()
}

/// 解析一个 Codex 会话（包括所有关联 rollout 文件），返回元数据和请求事实。
pub(super) fn parse_codex_session_file(session: &SessionFile) -> CodexParsedData {
    try_parse_codex_session_file(session).unwrap_or_else(|_| CodexParsedData {
        meta: SessionMeta {
            session_id: session.session_id.clone(),
            tool: session.tool.clone(),
            file_path: session.file_path.clone(),
            file_size: session.file_size,
            last_modified: session.last_modified,
            source: "codex_rollout".to_string(),
            ..Default::default()
        },
        requests: Vec::new(),
    })
}

fn try_parse_codex_session_file(session: &SessionFile) -> Result<CodexParsedData, String> {
    let mut meta = SessionMeta {
        session_id: session.session_id.clone(),
        tool: session.tool.clone(),
        cwd: None,
        project_name: None,
        topic: None,
        last_prompt: None,
        session_name: None,
        file_path: session.file_path.clone(),
        file_size: session.file_size,
        last_modified: session.last_modified,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_create_tokens: 0,
        total_cache_read_tokens: 0,
        models: Vec::new(),
        message_count: 0,
        start_time: 0,
        end_time: 0,
        source: "codex_rollout".to_string(),
        message_ids: Vec::new(),
        explicit_estimated_cost: None,
        scope: None,
        ..Default::default()
    };

    let mut first_user_message: Option<String> = None;
    let mut last_message_summary: Option<String> = None;
    let mut cwd_found: Option<String> = None;
    let mut session_name_found: Option<String> = None;
    let mut models_set: BTreeSet<String> = BTreeSet::new();
    let mut earliest_timestamp: Option<i64> = None;
    let mut latest_timestamp: Option<i64> = None;
    let mut total_reasoning_tokens = 0_u64;
    let mut requests: Vec<LocalRequestRecord> = Vec::new();
    let mut seen_response_ids: HashSet<String> = HashSet::new();
    let mut event_index: u64 = 0;
    let mut first_user_message_ts: Option<i64> = None;
    let mut last_message_summary_ts: Option<i64> = None;

    for transcript_path in &session.transcript_paths {
        let file_identity = inspect_codex_rollout_identity_cached(Path::new(transcript_path));
        let is_subagent_file = file_identity
            .as_ref()
            .map(|identity| identity.is_subagent)
            .unwrap_or(false);
        // For forked rollouts, all events with ts < fork_start_ts are replays of the
        // original session's history and must be skipped to avoid double-counting.
        let fork_start_ts: Option<i64> = file_identity
            .as_ref()
            .and_then(|identity| identity.fork_start_ts);
        let mut subagent_usage_started = !is_subagent_file;
        let mut prev_total: Option<CodexCumulativeTokens> = None;
        let mut current_model: String = "unknown".to_string();
        // Track unpaired usage between `token_usage_record` and `token_count`
        // emitted for the same turn so hybrid rollouts never double-count.
        let mut pending_record_raw: Option<CodexCumulativeTokens> = None;
        let mut pending_count_entry: Option<(usize, CodexCumulativeTokens)> = None;
        // Track request timing: Codex `task_complete` gives exact `duration_ms` and
        // `time_to_first_token_ms` for single-call turns; otherwise estimate duration
        // from the last input/turn boundary timestamp to the response timestamp.
        let mut last_asked_ms: Option<i64> = None;
        let mut current_turn_id: Option<String> = None;
        let mut turn_calls: HashMap<String, (usize, usize)> = HashMap::new();

        let Some(mut reader) = open_codex_rollout_reader(Path::new(transcript_path)) else {
            if transcript_path == &session.file_path {
                return Err(format!("failed to open codex rollout: {transcript_path}"));
            }
            continue;
        };

        // 复用行缓冲并在完整反序列化前做轻量字节预筛，跳过超大工具输出/reasoning 噪音行
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(bytes_read) = reader.read_line(&mut line) else {
                break;
            };
            if bytes_read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // 快速跳过超大非消息类 response_item（如 function_call_output / custom_tool_call_output / reasoning / function_call）
            let is_fast_skippable_response_item = trimmed.contains("\"response_item\"")
                && !trimmed.contains("\"token_count\"")
                && !trimmed.contains("\"token_usage_record\"")
                && !trimmed.contains("\"compaction_response_id\"")
                && !trimmed.contains("\"type\":\"message\"")
                && !trimmed.contains("\"type\": \"message\"");
            if is_fast_skippable_response_item {
                if let Some(ts_ms) = extract_fast_line_timestamp_ms(trimmed) {
                    let ts = ts_ms / 1000;
                    earliest_timestamp = Some(earliest_timestamp.map(|c| c.min(ts)).unwrap_or(ts));
                    latest_timestamp = Some(latest_timestamp.map(|c| c.max(ts)).unwrap_or(ts));
                    if trimmed.contains("\"function_call_output\"")
                        || trimmed.contains("\"custom_tool_call_output\"")
                    {
                        last_asked_ms = Some(ts_ms);
                    }
                }
                continue;
            }

            let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };

            let ts_ms = extract_timestamp_ms(&json);
            let ts = ts_ms
                .map(|ms| ms / 1000)
                .unwrap_or(session.last_modified);
            earliest_timestamp = Some(
                earliest_timestamp
                    .map(|current| current.min(ts))
                    .unwrap_or(ts),
            );
            latest_timestamp = Some(
                latest_timestamp
                    .map(|current| current.max(ts))
                    .unwrap_or(ts),
            );

            let event_type = json
                .get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            match event_type {
                "session_meta" => {
                    if let Some(payload) = json.get("payload") {
                        if is_codex_subagent(payload.get("source")) {
                            continue;
                        }
                        if session_name_found.is_none() && !is_subagent_file {
                            session_name_found = extract_codex_session_name(payload);
                        }
                        if cwd_found.is_none() {
                            cwd_found = payload
                                .get("cwd")
                                .and_then(|value| value.as_str())
                                .map(|value| value.to_string());
                        }
                        if let Some(model) = payload
                            .get("model")
                            .or_else(|| payload.get("model_provider"))
                            .and_then(|value| value.as_str())
                        {
                            let normalized = normalize_model_name(model);
                            if !normalized.is_empty() {
                                models_set.insert(normalized);
                            }
                        }
                    }
                }
                "turn_context" => {
                    pending_record_raw = None;
                    pending_count_entry = None;
                    if let Some(payload) = json.get("payload") {
                        if let Some(turn_id) = payload
                            .get("turn_id")
                            .and_then(|value| value.as_str())
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            current_turn_id = Some(turn_id.to_string());
                        }
                        if cwd_found.is_none() {
                            cwd_found = payload
                                .get("cwd")
                                .and_then(|value| value.as_str())
                                .map(|value| value.to_string());
                        }
                        if let Some(model) = payload
                            .get("model")
                            .or_else(|| payload.get("info").and_then(|info| info.get("model")))
                            .and_then(|value| value.as_str())
                        {
                            let normalized = normalize_model_name(model);
                            if !normalized.is_empty() {
                                current_model = normalized.clone();
                                models_set.insert(normalized);
                            }
                        }
                    }
                }
                "token_usage_record" => {
                    let Some(payload) = json.get("payload") else {
                        continue;
                    };
                    if let Some(model) = payload.get("model").and_then(|value| value.as_str()) {
                        let normalized = normalize_model_name(model);
                        if !normalized.is_empty() {
                            current_model = normalized.clone();
                            models_set.insert(normalized);
                        }
                    }
                    let is_fork_replay =
                        fork_start_ts.map(|fork_ts| ts <= fork_ts).unwrap_or(false);
                    if !subagent_usage_started || is_fork_replay {
                        continue;
                    }
                    let Some(raw_usage) = payload
                        .get("usage")
                        .and_then(parse_codex_cumulative_tokens)
                    else {
                        continue;
                    };
                    let response_id = payload
                        .get("response_id")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    if let Some(resp_id) = response_id {
                        if !seen_response_ids.insert(resp_id.to_string()) {
                            continue;
                        }
                    }
                    if let Some((prev_idx, prev_raw)) = pending_count_entry.take() {
                        if prev_raw == raw_usage {
                            if let Some(resp_id) = response_id {
                                if let Some(existing) = requests.get_mut(prev_idx) {
                                    existing.message_id =
                                        format!("codex:{}:resp:{}", session.session_id, resp_id);
                                }
                            }
                            continue;
                        }
                    }
                    let normalized = normalize_codex_delta(raw_usage.clone());
                    let total_tokens = normalized.input
                        + normalized.output
                        + normalized.cache_read
                        + normalized.cache_create;
                    if total_tokens == 0 {
                        continue;
                    }
                    let turn_id = payload
                        .get("turn_id")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string)
                        .or_else(|| current_turn_id.clone());
                    let duration_ms = bounded_duration_ms(last_asked_ms, ts_ms);
                    let output_tokens_per_second =
                        estimate_local_output_tps(normalized.output, duration_ms, None);
                    if ts_ms.is_some() {
                        last_asked_ms = ts_ms;
                    }
                    event_index += 1;
                    let message_id = response_id
                        .map(|resp_id| format!("codex:{}:resp:{}", session.session_id, resp_id))
                        .unwrap_or_else(|| format!("codex:{}:{}", session.session_id, event_index));
                    let inserted_idx = requests.len();
                    requests.push(LocalRequestRecord {
                        session_id: session.session_id.clone(),
                        tool: session.tool.clone(),
                        timestamp: ts,
                        message_id,
                        input_tokens: normalized.input,
                        output_tokens: normalized.output,
                        reasoning_tokens: normalized.reasoning,
                        cache_create_tokens: normalized.cache_create,
                        cache_read_tokens: normalized.cache_read,
                        total_tokens,
                        model: current_model.clone(),
                        is_subagent: is_subagent_file,
                        duration_ms,
                        output_tokens_per_second,
                        ..Default::default()
                    });
                    if let Some(tid) = turn_id {
                        turn_calls
                            .entry(tid)
                            .and_modify(|(count, _)| *count += 1)
                            .or_insert((1, inserted_idx));
                    }
                    pending_record_raw = Some(raw_usage);
                }
                "compacted" => {
                    let Some(payload) = json.get("payload") else {
                        continue;
                    };
                    let is_fork_replay =
                        fork_start_ts.map(|fork_ts| ts <= fork_ts).unwrap_or(false);
                    if !subagent_usage_started || is_fork_replay {
                        continue;
                    }
                    let Some(compaction_resp_id) = payload
                        .get("compaction_response_id")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    else {
                        continue;
                    };
                    let Some(record) = payload.get("latest_token_usage_record") else {
                        continue;
                    };
                    let record_resp_id = record
                        .get("response_id")
                        .and_then(|value| value.as_str())
                        .map(str::trim);
                    if record_resp_id != Some(compaction_resp_id) {
                        continue;
                    }
                    let Some(raw_usage) = record
                        .get("usage")
                        .and_then(parse_codex_cumulative_tokens)
                    else {
                        continue;
                    };
                    if !seen_response_ids.insert(compaction_resp_id.to_string()) {
                        continue;
                    }
                    let normalized = normalize_codex_delta(raw_usage);
                    let total_tokens = normalized.input
                        + normalized.output
                        + normalized.cache_read
                        + normalized.cache_create;
                    if total_tokens == 0 {
                        continue;
                    }
                    event_index += 1;
                    requests.push(LocalRequestRecord {
                        session_id: session.session_id.clone(),
                        tool: session.tool.clone(),
                        timestamp: ts,
                        message_id: format!(
                            "codex:{}:resp:{}",
                            session.session_id, compaction_resp_id
                        ),
                        input_tokens: normalized.input,
                        output_tokens: normalized.output,
                        reasoning_tokens: normalized.reasoning,
                        cache_create_tokens: normalized.cache_create,
                        cache_read_tokens: normalized.cache_read,
                        total_tokens,
                        model: current_model.clone(),
                        is_subagent: is_subagent_file,
                        ..Default::default()
                    });
                }
                "response_item" => {
                    if let Some(payload) = json.get("payload") {
                        let item_type = payload.get("type").and_then(|value| value.as_str());
                        if matches!(
                            item_type,
                            Some("function_call_output" | "custom_tool_call_output")
                        ) && ts_ms.is_some()
                        {
                            last_asked_ms = ts_ms;
                        }
                        if item_type == Some("message") {
                            let role = payload.get("role").and_then(|value| value.as_str());
                            if role == Some("user") {
                                pending_record_raw = None;
                                pending_count_entry = None;
                                if ts_ms.is_some() {
                                    last_asked_ms = ts_ms;
                                }
                            }
                            let text =
                                extract_codex_response_item_text(payload).unwrap_or_default();
                            if !text.trim().is_empty() {
                                if role == Some("user")
                                    && !is_subagent_file
                                    && !is_codex_system_message(&text)
                                    && first_user_message_ts
                                        .map(|current| ts < current)
                                        .unwrap_or(true)
                                {
                                    first_user_message = Some(text.clone());
                                    first_user_message_ts = Some(ts);
                                }
                                if !is_subagent_file
                                    && !is_codex_system_message(&text)
                                    && last_message_summary_ts
                                        .map(|current| ts >= current)
                                        .unwrap_or(true)
                                {
                                    last_message_summary = Some(text);
                                    last_message_summary_ts = Some(ts);
                                }
                            }
                        }
                    }
                }
                "event_msg" => {
                    let Some(payload) = json.get("payload") else {
                        continue;
                    };
                    match payload.get("type").and_then(|value| value.as_str()) {
                        Some("task_started") => {
                            if is_subagent_file {
                                subagent_usage_started = true;
                            }
                            if let Some(turn_id) = payload
                                .get("turn_id")
                                .and_then(|value| value.as_str())
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                            {
                                current_turn_id = Some(turn_id.to_string());
                            }
                            if ts_ms.is_some() {
                                last_asked_ms = ts_ms;
                            }
                            pending_record_raw = None;
                            pending_count_entry = None;
                            continue;
                        }
                        Some("task_complete") => {
                            let turn_id = payload
                                .get("turn_id")
                                .and_then(|value| value.as_str())
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string)
                                .or_else(|| current_turn_id.clone());
                            if let Some(tid) = turn_id {
                                if let Some(&(1, first_idx)) = turn_calls.get(&tid) {
                                    let exact_duration = payload
                                        .get("duration_ms")
                                        .and_then(parse_u64_from_value)
                                        .filter(|&v| v > 0);
                                    let exact_ttft = payload
                                        .get("time_to_first_token_ms")
                                        .and_then(parse_u64_from_value)
                                        .filter(|&v| v > 0);
                                    if let Some(req) = requests.get_mut(first_idx) {
                                        if let Some(dur) = exact_duration {
                                            req.duration_ms = Some(dur);
                                        }
                                        if let Some(ttft) = exact_ttft {
                                            req.ttft_ms = Some(ttft);
                                        }
                                        req.output_tokens_per_second = estimate_local_output_tps(
                                            req.output_tokens,
                                            req.duration_ms,
                                            req.ttft_ms,
                                        );
                                    }
                                }
                            }
                            continue;
                        }
                        Some("thread_settings_applied") => {
                            if let Some(settings) = payload.get("thread_settings") {
                                if cwd_found.is_none() {
                                    cwd_found = settings
                                        .get("cwd")
                                        .and_then(|value| value.as_str())
                                        .filter(|value| !value.trim().is_empty())
                                        .map(str::to_string);
                                }
                                if let Some(model) =
                                    settings.get("model").and_then(|value| value.as_str())
                                {
                                    let normalized = normalize_model_name(model);
                                    if !normalized.is_empty() {
                                        current_model = normalized.clone();
                                        models_set.insert(normalized);
                                    }
                                }
                            }
                            continue;
                        }
                        Some("user_message") => {
                            pending_record_raw = None;
                            pending_count_entry = None;
                            if ts_ms.is_some() {
                                last_asked_ms = ts_ms;
                            }
                            if !is_subagent_file {
                                if let Some(text) =
                                    payload.get("message").and_then(|value| value.as_str())
                                {
                                    if !text.trim().is_empty() && !is_codex_system_message(text) {
                                        if first_user_message_ts
                                            .map(|current| ts < current)
                                            .unwrap_or(true)
                                        {
                                            first_user_message = Some(text.to_string());
                                            first_user_message_ts = Some(ts);
                                        }
                                        if last_message_summary_ts
                                            .map(|current| ts >= current)
                                            .unwrap_or(true)
                                        {
                                            last_message_summary = Some(text.to_string());
                                            last_message_summary_ts = Some(ts);
                                        }
                                    }
                                }
                            }
                            continue;
                        }
                        Some("token_count") => {}
                        _ => continue,
                    }
                    let Some(info) = payload.get("info") else {
                        continue;
                    };
                    if info.is_null() {
                        continue;
                    }

                    if let Some(model) = info
                        .get("model")
                        .or_else(|| info.get("model_name"))
                        .or_else(|| payload.get("model"))
                        .and_then(|value| value.as_str())
                    {
                        let normalized = normalize_model_name(model);
                        if !normalized.is_empty() {
                            current_model = normalized.clone();
                            models_set.insert(normalized);
                        }
                    }

                    let total_usage = info.get("total_token_usage");
                    let last_usage = info.get("last_token_usage");
                    let total = total_usage.and_then(parse_codex_cumulative_tokens);
                    let last = last_usage.and_then(parse_codex_cumulative_tokens);

                    if !subagent_usage_started {
                        if let Some(current_total) = total.as_ref() {
                            prev_total = Some(current_total.clone());
                        }
                        continue;
                    }

                    // Fork replay handling: events at or before fork_start_ts are history
                    // replayed from the original session. Advance prev_total to establish
                    // the correct baseline so the first genuinely new event's delta is
                    // computed accurately — but do NOT emit a request record for them.
                    let is_fork_replay =
                        fork_start_ts.map(|fork_ts| ts <= fork_ts).unwrap_or(false);
                    if is_fork_replay {
                        if let Some(current_total) = total {
                            prev_total = Some(current_total);
                        }
                        continue;
                    }

                    let delta = if let Some(current_total) = total.clone() {
                        let previous_total = prev_total.replace(current_total.clone());
                        if previous_total.as_ref() == Some(&current_total) {
                            None
                        } else if let Some(last_usage) = last {
                            Some(last_usage)
                        } else if previous_total.as_ref().is_some_and(|previous| {
                            codex_total_rolled_back(previous, &current_total)
                        }) {
                            Some(current_total)
                        } else {
                            Some(compute_codex_delta(previous_total.as_ref(), &current_total))
                        }
                    } else {
                        last.clone()
                    };

                    let Some(delta) = delta else {
                        continue;
                    };

                    if pending_record_raw.as_ref() == Some(&delta) {
                        pending_record_raw = None;
                        continue;
                    }
                    pending_record_raw = None;

                    let normalized = normalize_codex_delta(delta.clone());
                    let total_tokens = normalized.input
                        + normalized.output
                        + normalized.cache_read
                        + normalized.cache_create;
                    if total_tokens == 0 {
                        continue;
                    }

                    let duration_ms = bounded_duration_ms(last_asked_ms, ts_ms);
                    let output_tokens_per_second =
                        estimate_local_output_tps(normalized.output, duration_ms, None);
                    if ts_ms.is_some() {
                        last_asked_ms = ts_ms;
                    }
                    event_index += 1;

                    let inserted_idx = requests.len();
                    requests.push(LocalRequestRecord {
                        session_id: session.session_id.clone(),
                        tool: session.tool.clone(),
                        timestamp: ts,
                        message_id: format!("codex:{}:{}", session.session_id, event_index),
                        input_tokens: normalized.input,
                        output_tokens: normalized.output,
                        reasoning_tokens: normalized.reasoning,
                        cache_create_tokens: normalized.cache_create,
                        cache_read_tokens: normalized.cache_read,
                        total_tokens,
                        model: current_model.clone(),
                        is_subagent: is_subagent_file,
                        duration_ms,
                        output_tokens_per_second,
                        ..Default::default()
                    });
                    if let Some(tid) = current_turn_id.clone() {
                        turn_calls
                            .entry(tid)
                            .and_modify(|(count, _)| *count += 1)
                            .or_insert((1, inserted_idx));
                    }
                    pending_count_entry = Some((inserted_idx, delta));
                }
                _ => {}
            }
        }
    }

    meta.cwd = cwd_found.clone();
    meta.project_name = cwd_found
        .as_ref()
        .and_then(|cwd| extract_project_name(cwd))
        .or_else(|| Some(session.project_path.clone()).filter(|value| !value.is_empty()));
    meta.topic = first_user_message.map(|text| truncate_string(&text, 50));
    meta.last_prompt = last_message_summary.map(|text| truncate_string(&text, 100));
    meta.session_name = session_name_found;
    meta.models = models_set.into_iter().collect();
    meta.start_time = earliest_timestamp.unwrap_or(session.last_modified);
    meta.end_time = latest_timestamp.unwrap_or(session.last_modified);
    meta.message_count = requests.len() as u64;
    meta.message_ids = requests
        .iter()
        .map(|request| request.message_id.clone())
        .collect();

    for request in &requests {
        meta.total_input_tokens += request.input_tokens;
        meta.total_output_tokens += request.output_tokens;
        meta.total_cache_create_tokens += request.cache_create_tokens;
        meta.total_cache_read_tokens += request.cache_read_tokens;
        total_reasoning_tokens += request.reasoning_tokens;
    }
    meta.total_reasoning_tokens = total_reasoning_tokens;

    Ok(CodexParsedData { meta, requests })
}

// ── 文件枚举 ──────────────────────────────────────────────────────────────────

fn open_codex_rollout_reader(path: &Path) -> Option<Box<dyn BufRead>> {
    let file = fs::File::open(path).ok()?;
    let is_zst = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.ends_with(".jsonl.zst"));
    if is_zst {
        let decoder = zstd::stream::read::Decoder::new(file).ok()?;
        Some(Box::new(BufReader::new(decoder)))
    } else {
        Some(Box::new(BufReader::new(file)))
    }
}

pub(super) fn collect_codex_rollout_files(root: &Path) -> Vec<PathBuf> {
    let mut queue = VecDeque::from([root.to_path_buf()]);
    let mut files = Vec::new();

    while let Some(path) = queue.pop_front() {
        let Ok(read_dir) = fs::read_dir(&path) else {
            continue;
        };

        for entry in read_dir.flatten() {
            let entry_path = entry.path();
            if entry_path.is_dir() {
                queue.push_back(entry_path);
                continue;
            }

            let is_rollout = entry_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| {
                    name.starts_with("rollout-")
                        && (name.ends_with(".jsonl") || name.ends_with(".jsonl.zst"))
                })
                .unwrap_or(false);

            if is_rollout {
                files.push(entry_path);
            }
        }
    }

    files
}

pub(super) fn derive_codex_session_id(path: &Path) -> Option<String> {
    let file_name = path.file_name()?.to_string_lossy();
    let stem = file_name
        .strip_suffix(".jsonl.zst")
        .or_else(|| file_name.strip_suffix(".jsonl"))
        .unwrap_or(&file_name);
    if let Some(raw) = stem.strip_prefix("rollout-") {
        return Some(raw.to_string());
    }
    Some(stem.to_string())
}

pub(super) fn inspect_codex_rollout_identity(path: &Path) -> Option<CodexRolloutIdentity> {
    let reader = open_codex_rollout_reader(path)?;

    for line in reader.lines().map_while(Result::ok).take(20) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if json.get("type").and_then(|value| value.as_str()) != Some("session_meta") {
            continue;
        }
        let payload = json.get("payload")?;
        let session_id = payload
            .get("id")
            .or_else(|| payload.get("session_id"))
            .or_else(|| payload.get("sessionId"))
            .and_then(|value| value.as_str())
            .map(|value| value.to_string())
            .or_else(|| derive_codex_session_id(path))?;
        let parent_thread_id = payload
            .get("source")
            .and_then(|source| source.get("subagent"))
            .and_then(|subagent| subagent.get("thread_spawn"))
            .and_then(|spawn| spawn.get("parent_thread_id"))
            .or_else(|| payload.get("parent_thread_id"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let is_subagent = is_codex_subagent(payload.get("source")) || parent_thread_id.is_some();
        let root_session_id = parent_thread_id.unwrap_or_else(|| session_id.clone());
        let cwd = payload
            .get("cwd")
            .and_then(|value| value.as_str())
            .map(|value| value.to_string());

        // When the rollout was forked from another session, Codex replays the entire
        // original session history into the new file, stamping every replayed event
        // with the fork-creation timestamp. We capture that timestamp so the parser
        // can skip those events and avoid double-counting.
        let fork_start_ts = if payload.get("forked_from_id").is_some() {
            extract_timestamp(&json)
        } else {
            None
        };

        return Some(CodexRolloutIdentity {
            root_session_id,
            cwd,
            is_subagent,
            fork_start_ts,
        });
    }

    derive_codex_session_id(path).map(|session_id| CodexRolloutIdentity {
        root_session_id: session_id,
        cwd: None,
        is_subagent: false,
        fork_start_ts: None,
    })
}

/// Return the root session id used by the scanner to group rollout files.
/// Activity indexing must use the same identity rule so a date directory cannot
/// accidentally merge unrelated sessions.
pub(crate) fn codex_rollout_root_session_id(path: &Path) -> Option<String> {
    inspect_codex_rollout_identity_cached(path).map(|identity| identity.root_session_id)
}

// ── 文本提取 ──────────────────────────────────────────────────────────────────

fn extract_codex_session_name(payload: &serde_json::Value) -> Option<String> {
    for key in ["title", "name", "summary", "slug"] {
        let value = payload
            .get(key)
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(value) = value {
            return Some(value.to_string());
        }
    }

    let id_value = payload
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    if looks_like_uuid(id_value) {
        return None;
    }
    Some(id_value.to_string())
}

fn looks_like_uuid(value: &str) -> bool {
    let segments: Vec<&str> = value.split('-').collect();
    if segments.len() != 5 {
        return false;
    }
    let expected = [8, 4, 4, 4, 12];
    segments.iter().zip(expected.iter()).all(|(segment, len)| {
        segment.len() == *len && segment.chars().all(|ch| ch.is_ascii_hexdigit())
    })
}

fn extract_codex_response_item_text(payload: &serde_json::Value) -> Option<String> {
    if let Some(content) = payload.get("content").and_then(|value| value.as_str()) {
        return Some(content.to_string());
    }

    let content = payload.get("content")?.as_array()?;
    let mut text_parts = Vec::new();
    for item in content {
        let item_type = item.get("type").and_then(|value| value.as_str());
        match item_type {
            Some("input_text") | Some("output_text") | Some("text") => {
                if let Some(text) = item.get("text").and_then(|value| value.as_str()) {
                    text_parts.push(text.to_string());
                }
            }
            _ => {}
        }
    }

    if text_parts.is_empty() {
        None
    } else {
        Some(text_parts.join("\n"))
    }
}

fn is_codex_system_message(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with("# AGENTS.md") || trimmed.starts_with("<environment_context>")
}

fn is_codex_subagent(source: Option<&serde_json::Value>) -> bool {
    source
        .and_then(|value| value.as_object())
        .map(|source| source.contains_key("subagent"))
        .unwrap_or(false)
}

// ── 模型名称归一化 ────────────────────────────────────────────────────────────

fn normalize_model_name(raw: &str) -> String {
    let mut name = raw.trim().to_lowercase();
    if let Some(pos) = name.rfind('/') {
        name = name[pos + 1..].to_string();
    }

    if let Some(stripped) = strip_model_date_suffix(&name) {
        name = stripped;
    }

    if name.len() > 9 {
        let parts: Vec<&str> = name.rsplitn(2, '-').collect();
        if parts.len() == 2 {
            let suffix = parts[0];
            if suffix.len() == 8 && suffix.chars().all(|c| c.is_ascii_digit()) {
                name = parts[1].to_string();
            }
        }
    }

    name
}

fn strip_model_date_suffix(name: &str) -> Option<String> {
    let (suffix_start, suffix) = name.char_indices().rev().nth(10).map(|(index, _)| {
        let start = index;
        (start, &name[start..])
    })?;
    let bytes = suffix.as_bytes();
    if bytes.len() != 11
        || bytes[0] != b'-'
        || bytes[5] != b'-'
        || bytes[8] != b'-'
        || !suffix[1..5].chars().all(|c| c.is_ascii_digit())
        || !suffix[6..8].chars().all(|c| c.is_ascii_digit())
        || !suffix[9..11].chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(name[..suffix_start].to_string())
}

// ── Token 差分计算 ────────────────────────────────────────────────────────────

fn parse_codex_cumulative_tokens(value: &serde_json::Value) -> Option<CodexCumulativeTokens> {
    if !value.is_object() {
        return None;
    }

    Some(CodexCumulativeTokens {
        input: value
            .get("input_tokens")
            .and_then(parse_u64_from_value)
            .unwrap_or(0),
        output: value
            .get("output_tokens")
            .and_then(parse_u64_from_value)
            .unwrap_or(0),
        reasoning: value
            .get("reasoning_output_tokens")
            .or_else(|| value.get("reasoning_tokens"))
            .and_then(parse_u64_from_value)
            .unwrap_or(0),
        cache_create: value
            .get("cache_write_input_tokens")
            .or_else(|| value.get("cache_creation_input_tokens"))
            .or_else(|| value.get("cache_create_tokens"))
            .and_then(parse_u64_from_value)
            .unwrap_or(0),
        cache_read: value
            .get("cached_input_tokens")
            .or_else(|| value.get("cache_read_input_tokens"))
            .or_else(|| value.get("cache_read_tokens"))
            .and_then(parse_u64_from_value)
            .unwrap_or(0),
    })
}

fn codex_total_rolled_back(prev: &CodexCumulativeTokens, current: &CodexCumulativeTokens) -> bool {
    current.input < prev.input
        || current.output < prev.output
        || current.cache_create < prev.cache_create
        || current.cache_read < prev.cache_read
}

fn compute_codex_delta(
    prev: Option<&CodexCumulativeTokens>,
    current: &CodexCumulativeTokens,
) -> CodexCumulativeTokens {
    match prev {
        Some(previous) => CodexCumulativeTokens {
            input: current.input.saturating_sub(previous.input),
            output: current.output.saturating_sub(previous.output),
            reasoning: current.reasoning.saturating_sub(previous.reasoning),
            cache_create: current.cache_create.saturating_sub(previous.cache_create),
            cache_read: current.cache_read.saturating_sub(previous.cache_read),
        },
        None => current.clone(),
    }
}

fn normalize_codex_delta(delta: CodexCumulativeTokens) -> CodexCumulativeTokens {
    let cache_read = delta.cache_read.min(delta.input);
    let remaining_input = delta.input.saturating_sub(cache_read);
    let cache_create = delta.cache_create.min(remaining_input);
    CodexCumulativeTokens {
        input: remaining_input.saturating_sub(cache_create),
        output: delta.output,
        reasoning: delta.reasoning.min(delta.output),
        cache_create,
        cache_read,
    }
}

// ── 测试 ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::constants::TOOL_CODEX;
    use crate::session::meta::SessionFile;
    use std::io::Write;
    use tempfile::tempdir;

    fn make_codex_session(session_id: &str, project_path: &str, paths: Vec<String>) -> SessionFile {
        SessionFile {
            session_id: session_id.to_string(),
            tool: TOOL_CODEX.to_string(),
            project_path: project_path.to_string(),
            file_path: paths.first().cloned().unwrap_or_default(),
            transcript_paths: paths,
            file_size: 0,
            last_modified: 0,
            fingerprint: 0,
        }
    }

    #[test]
    fn test_extract_codex_session_name_ignores_uuid_id() {
        let payload = serde_json::json!({
            "id": "019e1048-37a3-72b2-983f-37bb2abd16f6"
        });
        assert_eq!(extract_codex_session_name(&payload), None);
    }

    #[test]
    fn test_normalize_model_name_handles_unicode_without_panicking() {
        let normalized = normalize_model_name("openai/模型-gpt-5-2026-03-05");
        assert_eq!(normalized, "模型-gpt-5");
    }

    #[test]
    fn test_parse_codex_session_file_extracts_delta_requests_and_meta() {
        let temp = tempdir().unwrap();
        let codex_dir = temp.path().join("2026").join("05").join("09");
        fs::create_dir_all(&codex_dir).unwrap();
        let rollout_path = codex_dir.join("rollout-session-1.jsonl");

        {
            let mut file = fs::File::create(&rollout_path).unwrap();
            for line in [
                serde_json::json!({"timestamp":"2026-05-09T10:00:00Z","type":"session_meta","payload":{"id":"session-1","title":"Login bug triage","cwd":"/Users/test/work/project-alpha"}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":"Fix the login bug"}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:02Z","type":"turn_context","payload":{"model":"openai/gpt-5.4-2026-03-05"}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":30}}}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":160,"cached_input_tokens":50,"output_tokens":55}}}}),
            ] {
                writeln!(file, "{}", line).unwrap();
            }
        }

        let path = rollout_path.to_string_lossy().to_string();
        let session = make_codex_session("project-alpha::session-1", "project-alpha", vec![path]);
        let data = parse_codex_session_file(&session);

        assert_eq!(data.meta.tool, "codex");
        assert_eq!(data.meta.project_name, Some("project-alpha".to_string()));
        assert_eq!(data.meta.session_name, Some("Login bug triage".to_string()));
        assert_eq!(data.meta.topic, Some("Fix the login bug".to_string()));
        assert_eq!(data.meta.models, vec!["gpt-5.4".to_string()]);
        assert_eq!(data.meta.message_count, 2);
        assert_eq!(data.requests.len(), 2);
        assert_eq!(data.requests[0].input_tokens, 60);
        assert_eq!(data.requests[0].cache_read_tokens, 40);
        assert_eq!(data.requests[0].output_tokens, 30);
        assert_eq!(data.requests[0].total_tokens, 130);
        assert_eq!(data.requests[1].input_tokens, 50);
        assert_eq!(data.requests[1].cache_read_tokens, 10);
        assert_eq!(data.requests[1].output_tokens, 25);
        assert_eq!(data.requests[1].total_tokens, 85);
        assert_eq!(data.meta.total_input_tokens, 110);
        assert_eq!(data.meta.total_cache_read_tokens, 50);
        assert_eq!(data.meta.total_output_tokens, 55);
    }

    #[test]
    fn test_parse_codex_session_file_falls_back_to_last_token_usage_after_reset() {
        let temp = tempdir().unwrap();
        let codex_dir = temp.path().join("2026").join("05").join("09");
        fs::create_dir_all(&codex_dir).unwrap();
        let rollout_path = codex_dir.join("rollout-session-reset.jsonl");

        {
            let mut file = fs::File::create(&rollout_path).unwrap();
            for line in [
                serde_json::json!({"timestamp":"2026-05-09T10:00:00Z","type":"session_meta","payload":{"id":"session-reset","cwd":"/Users/test/work/project-beta"}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":80,"cached_input_tokens":20,"output_tokens":10}}}}),
                serde_json::json!({"timestamp":"2026-05-09T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30,"cached_input_tokens":5,"output_tokens":4},"last_token_usage":{"input_tokens":30,"cached_input_tokens":5,"output_tokens":4}}}}),
            ] {
                writeln!(file, "{}", line).unwrap();
            }
        }

        let path = rollout_path.to_string_lossy().to_string();
        let session = make_codex_session("project-beta::session-reset", "project-beta", vec![path]);
        let data = parse_codex_session_file(&session);

        assert_eq!(data.requests.len(), 2);
        assert_eq!(data.requests[1].input_tokens, 25);
        assert_eq!(data.requests[1].cache_read_tokens, 5);
        assert_eq!(data.requests[1].output_tokens, 4);
    }

    #[test]
    fn test_parse_codex_uses_last_usage_and_ignores_repeated_totals() {
        let temp = tempdir().unwrap();
        let rollout_path = temp.path().join("rollout-last-usage.jsonl");
        let mut file = fs::File::create(&rollout_path).unwrap();
        for line in [
            serde_json::json!({"timestamp":"2026-05-09T10:00:00Z","type":"session_meta","payload":{"id":"last-usage"}}),
            serde_json::json!({"timestamp":"2026-05-09T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,"reasoning_output_tokens":3},"last_token_usage":{"input_tokens":40,"cached_input_tokens":10,"output_tokens":5,"reasoning_output_tokens":2}}}}),
            serde_json::json!({"timestamp":"2026-05-09T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10,"reasoning_output_tokens":3},"last_token_usage":{"input_tokens":99,"output_tokens":99}}}}),
            serde_json::json!({"timestamp":"2026-05-09T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":30,"output_tokens":20,"reasoning_output_tokens":5},"last_token_usage":{"input_tokens":12,"cached_input_tokens":4,"output_tokens":6,"reasoning_output_tokens":1}}}}),
        ] {
            writeln!(file, "{line}").unwrap();
        }

        let path = rollout_path.to_string_lossy().to_string();
        let data = parse_codex_session_file(&make_codex_session(
            "codex::last-usage",
            "project",
            vec![path],
        ));

        assert_eq!(data.requests.len(), 2);
        assert_eq!(data.requests[0].input_tokens, 30);
        assert_eq!(data.requests[0].cache_read_tokens, 10);
        assert_eq!(data.requests[0].output_tokens, 5);
        assert_eq!(data.requests[0].reasoning_tokens, 2);
        assert_eq!(data.requests[1].input_tokens, 8);
        assert_eq!(data.requests[1].cache_read_tokens, 4);
        assert_eq!(data.requests[1].output_tokens, 6);
        assert_eq!(data.requests[1].reasoning_tokens, 1);
        assert_eq!(data.meta.total_reasoning_tokens, 3);
    }

    #[test]
    fn test_parse_codex_session_file_keeps_each_rollout_independent() {
        let temp = tempdir().unwrap();
        let codex_dir = temp.path().join("2026").join("05").join("09");
        fs::create_dir_all(&codex_dir).unwrap();
        let rollout_a = codex_dir.join("rollout-a.jsonl");
        let rollout_b = codex_dir.join("rollout-b.jsonl");

        {
            let mut file = fs::File::create(&rollout_a).unwrap();
            writeln!(file, "{}", serde_json::json!({"timestamp":"2026-05-09T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":10}}}})).unwrap();
            writeln!(file, "{}", serde_json::json!({"timestamp":"2026-05-09T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"cached_input_tokens":30,"output_tokens":20}}}})).unwrap();
        }
        {
            let mut file = fs::File::create(&rollout_b).unwrap();
            writeln!(file, "{}", serde_json::json!({"timestamp":"2026-05-09T10:01:00Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":5}}}})).unwrap();
        }

        let path_a = rollout_a.to_string_lossy().to_string();
        let path_b = rollout_b.to_string_lossy().to_string();
        let session = make_codex_session(
            "project-x::session-multi",
            "project-x",
            vec![path_a, path_b],
        );
        let data = parse_codex_session_file(&session);

        // rollout-a: event1 uses last (100-20=80 input, 10 out), event2 uses delta (50-10=40 input, 10 out)
        // rollout-b: event1 uses last (50-10=40 input, 5 out)
        assert_eq!(data.requests.len(), 3);
        // Each rollout resets prev_total, so they're independent — assert exact per-request values.
        assert_eq!(data.requests[0].input_tokens, 80);
        assert_eq!(data.requests[0].cache_read_tokens, 20);
        assert_eq!(data.requests[0].output_tokens, 10);
        assert_eq!(data.requests[0].total_tokens, 110);

        assert_eq!(data.requests[1].input_tokens, 40);
        assert_eq!(data.requests[1].cache_read_tokens, 10);
        assert_eq!(data.requests[1].output_tokens, 10);
        assert_eq!(data.requests[1].total_tokens, 60);

        assert_eq!(data.requests[2].input_tokens, 40);
        assert_eq!(data.requests[2].cache_read_tokens, 10);
        assert_eq!(data.requests[2].output_tokens, 5);
        assert_eq!(data.requests[2].total_tokens, 55);
    }

    #[test]
    fn test_parse_codex_forked_session_skips_replayed_history() {
        // Validates the fork-replay fix:
        // - The fork rollout begins with the original session's full history (outer ts = fork time).
        // - Only events with ts > fork_start_ts are genuinely new and should be counted.
        // - prev_total must be advanced through the replay so the first new event delta is correct
        //   even when last_token_usage is absent.
        let temp = tempdir().unwrap();
        let dir = temp.path().join("2026").join("06").join("16");
        fs::create_dir_all(&dir).unwrap();

        let fork_ts = "2026-06-16T10:00:00Z"; // fork creation time
        let new_ts = "2026-06-16T10:05:00Z"; // a real new turn, clearly after fork

        let rollout_path = dir.join("rollout-fork-session.jsonl");
        {
            let mut f = fs::File::create(&rollout_path).unwrap();

            // Fork's own session_meta (has forked_from_id, outer ts = fork_ts)
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "timestamp": fork_ts,
                    "type": "session_meta",
                    "payload": {
                        "id": "fork-session-id",
                        "forked_from_id": "original-session-id",
                        "cwd": "/work/project"
                    }
                })
            )
            .unwrap();

            // Replayed history event 1: cumulative 100 input, 30 output (outer ts = fork_ts)
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "timestamp": fork_ts,
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": { "input_tokens": 100, "output_tokens": 30 }
                        }
                    }
                })
            )
            .unwrap();

            // Replayed history event 2: cumulative 200 input, 60 output (outer ts = fork_ts)
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "timestamp": fork_ts,
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": { "input_tokens": 200, "output_tokens": 60 }
                        }
                    }
                })
            )
            .unwrap();

            // First genuine new turn after fork: cumulative grows by 50 input, 20 output.
            // No last_token_usage — the fix must derive delta via prev_total baseline.
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "timestamp": new_ts,
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {
                            "total_token_usage": { "input_tokens": 250, "output_tokens": 80 }
                        }
                    }
                })
            )
            .unwrap();
        }

        let path = rollout_path.to_string_lossy().to_string();
        let session = make_codex_session(
            &format!("{}::fork-session-id", TOOL_CODEX),
            "project",
            vec![path],
        );
        let data = parse_codex_session_file(&session);

        // Only the one genuinely new event should produce a record.
        assert_eq!(
            data.requests.len(),
            1,
            "expected exactly 1 request (the new turn), got {}",
            data.requests.len()
        );

        // Delta = 250-200=50 input (net), 80-60=20 output.
        // normalize_codex_delta may reclassify some input as cache_read; sum them all.
        let total_input = data.requests[0].input_tokens + data.requests[0].cache_read_tokens;
        let total_output = data.requests[0].output_tokens;
        assert_eq!(
            total_input, 50,
            "input delta should be 50, got {total_input}"
        );
        assert_eq!(
            total_output, 20,
            "output delta should be 20, got {total_output}"
        );
    }

    #[test]
    fn test_parse_codex_subagent_skips_replay_and_marks_its_usage() {
        let temp = tempdir().unwrap();
        let rollout_path = temp.path().join("rollout-subagent.jsonl");
        let mut file = fs::File::create(&rollout_path).unwrap();
        for line in [
            serde_json::json!({"timestamp":"2026-06-16T10:00:00Z","type":"session_meta","payload":{"id":"subagent-1","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent-1"}}}}}),
            serde_json::json!({"timestamp":"2026-06-16T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":20},"last_token_usage":{"input_tokens":100,"output_tokens":20}}}}),
            serde_json::json!({"timestamp":"2026-06-16T10:00:02Z","type":"event_msg","payload":{"type":"task_started"}}),
            serde_json::json!({"timestamp":"2026-06-16T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":130,"output_tokens":25},"last_token_usage":{"input_tokens":30,"output_tokens":5}}}}),
        ] {
            writeln!(file, "{line}").unwrap();
        }

        let path = rollout_path.to_string_lossy().to_string();
        let data = parse_codex_session_file(&make_codex_session(
            "codex::parent-1",
            "project",
            vec![path],
        ));

        assert_eq!(data.requests.len(), 1);
        assert_eq!(data.requests[0].input_tokens, 30);
        assert_eq!(data.requests[0].output_tokens, 5);
        assert!(data.requests[0].is_subagent);
    }

    #[test]
    fn test_collect_codex_home_prefers_active_copy_and_includes_archived_only() {
        let temp = tempdir().unwrap();
        let home = temp.path().join("codex-home");
        let active = home.join("sessions/2026/05/09");
        let archived = home.join("archived_sessions/2026/05/09");
        fs::create_dir_all(&active).unwrap();
        fs::create_dir_all(&archived).unwrap();
        let active_copy = active.join("rollout-same.jsonl");
        let archived_copy = archived.join("rollout-same.jsonl");
        let archived_only = archived.join("rollout-archived-only.jsonl");
        for (path, id) in [
            (&active_copy, "same"),
            (&archived_copy, "same"),
            (&archived_only, "archived-only"),
        ] {
            fs::write(
                path,
                format!(
                    "{}\n",
                    serde_json::json!({"type":"session_meta","payload":{"id":id}})
                ),
            )
            .unwrap();
        }

        let sessions = collect_codex_home_session_files(&home);
        assert_eq!(sessions.len(), 2);
        let same = sessions
            .iter()
            .find(|session| session.session_id.ends_with("::same"))
            .unwrap();
        assert_eq!(same.transcript_paths, vec![active_copy.to_string_lossy()]);
        assert!(sessions.iter().any(|session| {
            session
                .transcript_paths
                .iter()
                .any(|path| path == &archived_only.to_string_lossy())
        }));
    }

    #[test]
    fn test_parse_codex_token_usage_record_compaction_and_hybrid_dedupe() {
        let temp = tempdir().unwrap();
        let rollout_path = temp.path().join("rollout-hybrid.jsonl");
        let mut file = fs::File::create(&rollout_path).unwrap();
        for line in [
            serde_json::json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":"hybrid-1","cwd":"/work/app"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:01Z","type":"event_msg","payload":{"type":"thread_settings_applied","thread_settings":{"model":"gpt-5.4-codex"}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Refactor gateway routing"}}),
            // Hybrid turn 1: token_usage_record followed by matching token_count (must not double-count)
            serde_json::json!({"timestamp":"2026-10-01T10:00:03Z","type":"token_usage_record","payload":{"response_id":"resp_1","usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":100,"output_tokens":120,"reasoning_output_tokens":30}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:03Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":100,"output_tokens":120,"reasoning_output_tokens":30},"last_token_usage":{"input_tokens":1000,"cached_input_tokens":400,"cache_write_input_tokens":100,"output_tokens":120,"reasoning_output_tokens":30}}}}),
            // Compaction event with embedded latest_token_usage_record
            serde_json::json!({"timestamp":"2026-10-01T10:00:05Z","type":"compacted","payload":{"compaction_response_id":"resp_cmp_1","latest_token_usage_record":{"response_id":"resp_cmp_1","usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":40}}}}),
            // Duplicate top-level token_usage_record for same compaction_response_id (must dedupe)
            serde_json::json!({"timestamp":"2026-10-01T10:00:05Z","type":"token_usage_record","payload":{"response_id":"resp_cmp_1","usage":{"input_tokens":300,"cached_input_tokens":50,"output_tokens":40}}}),
            // Hybrid turn 2: token_count first, then matching token_usage_record (upgrades message_id without duplicating)
            serde_json::json!({"timestamp":"2026-10-01T10:00:08Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":450,"cache_write_input_tokens":100,"output_tokens":170,"reasoning_output_tokens":40},"last_token_usage":{"input_tokens":200,"cached_input_tokens":50,"output_tokens":50,"reasoning_output_tokens":10}}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:08Z","type":"token_usage_record","payload":{"response_id":"resp_2","usage":{"input_tokens":200,"cached_input_tokens":50,"output_tokens":50,"reasoning_output_tokens":10}}}),
        ] {
            writeln!(file, "{line}").unwrap();
        }

        let path = rollout_path.to_string_lossy().to_string();
        let data = parse_codex_session_file(&make_codex_session(
            "codex::hybrid-1",
            "app",
            vec![path],
        ));

        assert_eq!(data.meta.topic.as_deref(), Some("Refactor gateway routing"));
        assert_eq!(data.meta.models, vec!["gpt-5.4-codex".to_string()]);
        assert_eq!(data.requests.len(), 3);

        // Turn 1: 1000 total input - 400 cache_read - 100 cache_write = 500 uncached input
        assert_eq!(
            data.requests[0].message_id,
            "codex:codex::hybrid-1:resp:resp_1"
        );
        assert_eq!(data.requests[0].input_tokens, 500);
        assert_eq!(data.requests[0].cache_read_tokens, 400);
        assert_eq!(data.requests[0].cache_create_tokens, 100);
        assert_eq!(data.requests[0].output_tokens, 120);
        assert_eq!(data.requests[0].reasoning_tokens, 30);

        // Compaction: 300 - 50 = 250 input, 50 cache_read, 40 output
        assert!(data.requests[1].message_id.ends_with(":resp:resp_cmp_1"));
        assert_eq!(data.requests[1].input_tokens, 250);
        assert_eq!(data.requests[1].cache_read_tokens, 50);
        assert_eq!(data.requests[1].output_tokens, 40);

        // Turn 2: upgraded message_id, 200 - 50 = 150 input, 50 cache_read, 50 output
        assert!(data.requests[2].message_id.ends_with(":resp:resp_2"));
        assert_eq!(data.requests[2].input_tokens, 150);
        assert_eq!(data.requests[2].cache_read_tokens, 50);
        assert_eq!(data.requests[2].output_tokens, 50);
    }

    #[test]
    fn test_parse_codex_zst_rollout_and_input_text_prompt() {
        let temp = tempdir().unwrap();
        let dir = temp.path().join("sessions/2026/10/01");
        fs::create_dir_all(&dir).unwrap();
        let zst_path = dir.join("rollout-zst-1.jsonl.zst");

        let lines = [
            serde_json::json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":"zst-1","cwd":"/work/zstproj"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Inspect compressed rollout"}]}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:02Z","type":"turn_context","payload":{"model":"gpt-5.4"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:03Z","type":"token_usage_record","payload":{"response_id":"resp_zst","usage":{"input_tokens":80,"cached_input_tokens":20,"output_tokens":15}}}),
        ];
        let payload = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let compressed = zstd::stream::encode_all(payload.as_bytes(), 3).unwrap();
        fs::write(&zst_path, compressed).unwrap();

        let sessions = collect_codex_session_files(&temp.path().join("sessions"));
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "codex::zst-1");

        let data = parse_codex_session_file(&sessions[0]);
        assert_eq!(data.meta.topic.as_deref(), Some("Inspect compressed rollout"));
        assert_eq!(data.requests.len(), 1);
        assert_eq!(data.requests[0].input_tokens, 60);
        assert_eq!(data.requests[0].cache_read_tokens, 20);
        assert_eq!(data.requests[0].output_tokens, 15);
    }

    #[test]
    fn test_parse_codex_extracts_exact_task_complete_ttft_and_estimated_floor_speed() {
        let temp = tempdir().unwrap();
        let rollout_path = temp.path().join("rollout-timing.jsonl");
        let mut file = fs::File::create(&rollout_path).unwrap();
        for line in [
            serde_json::json!({"timestamp":"2026-10-01T10:00:00.000Z","type":"session_meta","payload":{"id":"timing-1","cwd":"/work/app"}}),
            // Turn 1: single model call -> task_complete provides exact duration_ms & time_to_first_token_ms
            serde_json::json!({"timestamp":"2026-10-01T10:00:01.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn_1"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:01.100Z","type":"turn_context","payload":{"turn_id":"turn_1","model":"gpt-5.4-codex"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:04.000Z","type":"token_usage_record","payload":{"turn_id":"turn_1","response_id":"resp_t1","usage":{"input_tokens":100,"output_tokens":200}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:04.050Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn_1","duration_ms":2500,"time_to_first_token_ms":500}}),
            // Turn 2: two model calls -> task_complete must NOT overwrite per-call TTFT; use timestamp-derived floor speed
            serde_json::json!({"timestamp":"2026-10-01T10:00:10.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn_2"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:12.000Z","type":"token_usage_record","payload":{"turn_id":"turn_2","response_id":"resp_t2_a","usage":{"input_tokens":100,"output_tokens":100}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:13.000Z","type":"response_item","payload":{"type":"function_call_output","output":"ok"}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:15.000Z","type":"token_usage_record","payload":{"turn_id":"turn_2","response_id":"resp_t2_b","usage":{"input_tokens":120,"output_tokens":80}}}),
            serde_json::json!({"timestamp":"2026-10-01T10:00:15.100Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn_2","duration_ms":5100,"time_to_first_token_ms":400}}),
        ] {
            writeln!(file, "{line}").unwrap();
        }

        let path = rollout_path.to_string_lossy().to_string();
        let data = parse_codex_session_file(&make_codex_session(
            "codex::timing-1",
            "app",
            vec![path],
        ));

        assert_eq!(data.requests.len(), 3);
        // Turn 1: exact duration=2500ms, ttft=500ms -> decode=2000ms -> 200 tok / 2s = 100.0 tok/s
        assert_eq!(data.requests[0].duration_ms, Some(2500));
        assert_eq!(data.requests[0].ttft_ms, Some(500));
        assert!((data.requests[0].output_tokens_per_second.unwrap() - 100.0).abs() < 1e-6);

        // Turn 2 call A: 10:00:10 -> 10:00:12 = 2000ms, no TTFT -> floor speed = 100 / 2s = 50.0 tok/s
        assert_eq!(data.requests[1].duration_ms, Some(2000));
        assert_eq!(data.requests[1].ttft_ms, None);
        assert!((data.requests[1].output_tokens_per_second.unwrap() - 50.0).abs() < 1e-6);

        // Turn 2 call B: 10:00:13 (tool output) -> 10:00:15 = 2000ms, no TTFT -> floor speed = 80 / 2s = 40.0 tok/s
        assert_eq!(data.requests[2].duration_ms, Some(2000));
        assert_eq!(data.requests[2].ttft_ms, None);
        assert!((data.requests[2].output_tokens_per_second.unwrap() - 40.0).abs() < 1e-6);
    }
}
