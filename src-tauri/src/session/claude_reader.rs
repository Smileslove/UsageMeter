//! Claude Code 本地 transcript 读取模块
//!
//! 负责发现 `~/.claude/projects` 下的会话文件组，并解析为统一会话摘要与请求事实。

use super::meta::{LocalRequestRecord, SessionFile, SessionMeta};
use super::shared::{
    bounded_duration_ms, estimate_local_output_tps, extract_fast_line_timestamp_ms, extract_model,
    extract_project_name, extract_timestamp_ms, extract_u64_by_keys, truncate_string,
};
use super::source::{ParsedSessionData, SessionSource, SourceSnapshot, SourceUpdateMode};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

pub(super) struct ClaudeSource;

impl SessionSource for ClaudeSource {
    fn tool_id(&self) -> &'static str {
        super::constants::TOOL_CLAUDE_CODE
    }

    fn scan(&self) -> SourceSnapshot {
        let mut sessions = Vec::new();
        let mut roots = Vec::new();
        if let Some(custom_dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
            roots.push(PathBuf::from(custom_dir).join("projects"));
        }
        if let Some(home) = dirs::home_dir() {
            roots.push(home.join(".claude").join("projects"));
            roots.push(home.join(".config").join("claude").join("projects"));
        }
        let mut seen_roots = BTreeSet::new();
        for root in roots {
            let key = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            if seen_roots.insert(key) && root.exists() {
                sessions.extend(collect_claude_session_files_from_root(&root));
            }
        }
        // 额外扫描 WSL 发行版内的 Claude transcript（仅 Windows，且 wslScan 开启时）。
        #[cfg(windows)]
        if let Some(cfg) = super::wsl::scan_config_if_enabled() {
            for root in super::wsl::claude_projects_roots(&cfg) {
                if root.exists() {
                    sessions.extend(collect_claude_session_files_from_root(&root));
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
        let (meta, requests) = try_parse_claude_session_file(session)?;
        Ok(ParsedSessionData { meta, requests })
    }
}

pub(super) fn collect_claude_session_files_from_root(projects_root: &Path) -> Vec<SessionFile> {
    #[derive(Default)]
    struct SessionGroupBuilder {
        project_path: String,
        session_id: String,
        primary_file_path: Option<String>,
        transcript_paths: Vec<String>,
        file_size: u64,
        last_modified: i64,
        fingerprint: u64,
    }

    let Ok(entries) = fs::read_dir(projects_root) else {
        return Vec::new();
    };

    let mut groups: HashMap<String, SessionGroupBuilder> = HashMap::new();

    for entry in entries.flatten() {
        let project_path = entry.path();
        if !project_path.is_dir() {
            continue;
        }

        let project_name = project_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let jsonl_files = collect_jsonl_files(&project_path);

        for path in jsonl_files {
            let Some(raw_session_id) = derive_root_session_id(&project_path, &path) else {
                continue;
            };

            let metadata = fs::metadata(&path).ok();
            let file_size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
            if file_size < 100 {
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

            let unique_id = format!("{project_name}::{raw_session_id}");
            let group = groups
                .entry(unique_id.clone())
                .or_insert_with(|| SessionGroupBuilder {
                    project_path: project_name.to_string(),
                    session_id: unique_id.clone(),
                    ..Default::default()
                });

            let path_string = path.to_string_lossy().to_string();
            if is_primary_transcript(&project_path, &path) {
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
    }

    let mut sessions: Vec<SessionFile> = groups
        .into_values()
        .map(|mut group| {
            group.transcript_paths.sort();
            SessionFile {
                session_id: group.session_id,
                tool: super::constants::TOOL_CLAUDE_CODE.to_string(),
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
        .collect();

    sessions.sort_by_key(|session| std::cmp::Reverse(session.last_modified));
    sessions
}

pub(super) fn parse_claude_session_file(
    session: &SessionFile,
) -> (SessionMeta, Vec<LocalRequestRecord>) {
    try_parse_claude_session_file(session).unwrap_or_else(|_| {
        (
            SessionMeta {
                session_id: session.session_id.clone(),
                tool: session.tool.clone(),
                file_path: session.file_path.clone(),
                file_size: session.file_size,
                last_modified: session.last_modified,
                source: "jsonl".to_string(),
                ..Default::default()
            },
            Vec::new(),
        )
    })
}

fn try_parse_claude_session_file(
    session: &SessionFile,
) -> Result<(SessionMeta, Vec<LocalRequestRecord>), String> {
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
        source: "jsonl".to_string(),
        message_ids: Vec::new(),
        explicit_estimated_cost: None,
        scope: None,
        ..Default::default()
    };

    let mut first_user_message: Option<String> = None;
    let mut last_user_message: Option<String> = None;
    let mut cwd_found: Option<String> = None;
    let mut custom_title_found: Option<String> = None;
    let mut ai_title_found: Option<String> = None;
    let mut summary_title_found: Option<String> = None;
    let mut slug_found: Option<String> = None;
    let mut models_set: BTreeSet<String> = BTreeSet::new();
    let mut earliest_timestamp: Option<i64> = None;
    let mut latest_timestamp: Option<i64> = None;
    let mut request_map: HashMap<String, ParsedRequest> = HashMap::new();

    for transcript_path in &session.transcript_paths {
        let is_primary = transcript_path == &session.file_path;
        let file_handle = match fs::File::open(transcript_path) {
            Ok(file) => file,
            Err(err) => {
                if is_primary {
                    return Err(format!("failed to open claude transcript {transcript_path}: {err}"));
                }
                continue;
            }
        };
        let mut reader = BufReader::new(file_handle);
        let is_subagent = is_subagent_transcript(session, transcript_path);
        // Forked subagent transcripts start with `fork-context-ref` followed by
        // copied parent replies until the fork's first user prompt. Skip those
        // copied replies to avoid double-counting parent usage.
        let mut fork_head = false;
        let mut last_asked_ms: Option<i64> = None;

        // 复用行缓冲并跳过无关噪音事件及超大无 usage 的工具结果行，降低大文件解析 CPU/内存占用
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
            let is_noise_event = (trimmed.contains("\"type\":\"progress\"")
                || trimmed.contains("\"type\": \"progress\"")
                || trimmed.contains("\"type\":\"file-history-snapshot\"")
                || trimmed.contains("\"type\": \"file-history-snapshot\"")
                || trimmed.contains("\"type\":\"queue-operation\"")
                || trimmed.contains("\"type\": \"queue-operation\""))
                && !trimmed.contains("\"usage\"")
                && !trimmed.contains("\"customTitle\"")
                && !trimmed.contains("\"relocatedCwd\"");
            if is_noise_event {
                continue;
            }
            // 超大（>2MB）且不含 usage / 标题 / cwd 的行多为 base64 图片或巨型 tool_result，
            // 快速提取时间戳维持耗时口径后直接跳过完整 JSON 解析。
            if trimmed.len() > 2 * 1024 * 1024
                && !trimmed.contains("\"usage\"")
                && !trimmed.contains("\"custom-title\"")
                && !trimmed.contains("\"ai-title\"")
                && !trimmed.contains("\"relocated\"")
            {
                if let Some(ts_ms) = extract_fast_line_timestamp_ms(trimmed) {
                    let ts = ts_ms / 1000;
                    earliest_timestamp = Some(earliest_timestamp.map(|c| c.min(ts)).unwrap_or(ts));
                    latest_timestamp = Some(latest_timestamp.map(|c| c.max(ts)).unwrap_or(ts));
                    if trimmed.contains("\"type\":\"user\"")
                        || trimmed.contains("\"type\": \"user\"")
                        || trimmed.contains("\"type\":\"human\"")
                        || trimmed.contains("\"type\": \"human\"")
                    {
                        fork_head = false;
                        last_asked_ms = Some(ts_ms);
                    }
                }
                continue;
            }

            let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                continue;
            };

            let ts_ms = extract_claude_timestamp_ms(&json);
            if let Some(ts) = ts_ms.map(|ms| ms / 1000) {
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
            }

            let msg_type = json.get("type").and_then(|value| value.as_str());
            if msg_type == Some("fork-context-ref") {
                fork_head = true;
                continue;
            }
            if msg_type == Some("user") || msg_type == Some("human") {
                fork_head = false;
                if ts_ms.is_some() {
                    last_asked_ms = ts_ms;
                }
            }

            if is_primary {
                if msg_type == Some("relocated") {
                    if let Some(relocated_cwd) = json
                        .get("relocatedCwd")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        cwd_found = Some(relocated_cwd.to_string());
                    }
                    continue;
                }

                if cwd_found.is_none() {
                    if let Some(cwd) = json
                        .get("cwd")
                        .and_then(|value| value.as_str())
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                    {
                        cwd_found = Some(cwd.to_string());
                    }
                }

                match msg_type {
                    Some("custom-title") => {
                        if let Some(title) = non_empty_str(json.get("customTitle")) {
                            custom_title_found = Some(title);
                        }
                    }
                    Some("ai-title") => {
                        if let Some(title) = non_empty_str(json.get("aiTitle")) {
                            ai_title_found = Some(title);
                        }
                    }
                    Some("summary") => {
                        if summary_title_found.is_none() {
                            if let Some(summary) = non_empty_str(json.get("summary")) {
                                summary_title_found = Some(summary);
                            }
                        }
                    }
                    _ => {
                        if let Some(title) = non_empty_str(json.get("customTitle")) {
                            custom_title_found = Some(title);
                        }
                        if slug_found.is_none() {
                            if let Some(slug) = non_empty_str(json.get("slug")) {
                                slug_found = Some(slug);
                            }
                        }
                    }
                }

                if msg_type == Some("user") || msg_type == Some("human") {
                    if let Some(text) = extract_user_text(&json) {
                        if first_user_message.is_none() && !is_system_message(&text) {
                            first_user_message = Some(text.clone());
                        }
                        if !is_system_message(&text) {
                            last_user_message = Some(text);
                        }
                    }
                }
            }

            if fork_head {
                continue;
            }

            if let Some(model) = extract_claude_model(&json) {
                if model != "<synthetic>" {
                    models_set.insert(model);
                }
            }

            let Some(mut request) = extract_request_record(&json, session, is_subagent) else {
                continue;
            };
            let duration_ms = bounded_duration_ms(last_asked_ms, ts_ms);
            request.record.duration_ms = duration_ms;
            request.record.output_tokens_per_second =
                estimate_local_output_tps(request.record.output_tokens, duration_ms, None);
            let request_key = resolve_claude_request_key(&request_map, &request);
            request_map
                .entry(request_key)
                .and_modify(|existing| {
                    if should_replace_request(existing, &request) {
                        *existing = request.clone();
                    }
                })
                .or_insert(request);
        }
    }

    let mut requests: Vec<LocalRequestRecord> = request_map
        .into_values()
        .map(|request| request.record)
        .collect();
    requests.sort_by_key(|request| request.timestamp);

    meta.cwd = cwd_found.clone();
    meta.project_name = cwd_found
        .as_ref()
        .and_then(|cwd| extract_project_name(cwd))
        .or_else(|| Some(session.project_path.clone()).filter(|value| !value.is_empty()));
    meta.topic = first_user_message.map(|text| truncate_string(&text, 50));
    meta.last_prompt = last_user_message.map(|text| truncate_string(&text, 100));
    meta.session_name = custom_title_found
        .or(ai_title_found)
        .or(summary_title_found)
        .or(slug_found);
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
    }

    Ok((meta, requests))
}

fn collect_jsonl_files(project_path: &Path) -> Vec<PathBuf> {
    let mut queue = VecDeque::from([project_path.to_path_buf()]);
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

            if entry_path
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| ext.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
            {
                files.push(entry_path);
            }
        }
    }

    files
}

fn derive_root_session_id(project_path: &Path, transcript_path: &Path) -> Option<String> {
    let relative = transcript_path.strip_prefix(project_path).ok()?;
    let components: Vec<String> = relative
        .components()
        .map(|comp| comp.as_os_str().to_string_lossy().to_string())
        .collect();

    if components.len() == 1 {
        let stem = Path::new(&components[0])
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_string);
        if components[0].starts_with("agent-") {
            return recorded_session_id(transcript_path).or(stem);
        }
        return stem.or_else(|| recorded_session_id(transcript_path));
    }

    if let Some(subagent_index) = components
        .iter()
        .position(|component| component == "subagents")
    {
        if subagent_index >= 1 {
            return Some(components[subagent_index - 1].clone());
        }
    }

    if components.len() >= 2 {
        return components.get(components.len() - 2).cloned();
    }

    None
}

fn is_primary_transcript(project_path: &Path, transcript_path: &Path) -> bool {
    transcript_path
        .strip_prefix(project_path)
        .ok()
        .map(|relative| {
            let components = relative.components().count();
            let is_regular_root_file = components == 1;
            let is_chat_file = components == 2
                && transcript_path.file_name().and_then(|name| name.to_str()) == Some("chat.jsonl");
            (is_regular_root_file || is_chat_file) && !is_flat_agent_transcript(transcript_path)
        })
        .unwrap_or(false)
}

fn is_subagent_transcript(session: &SessionFile, transcript_path: &str) -> bool {
    transcript_path != session.file_path || is_flat_agent_transcript(Path::new(transcript_path))
}

fn is_flat_agent_transcript(transcript_path: &Path) -> bool {
    transcript_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.starts_with("agent-"))
}

fn extract_request_record(
    json: &serde_json::Value,
    session: &SessionFile,
    is_subagent: bool,
) -> Option<ParsedRequest> {
    let message = claude_message(json)?;

    let raw_model = message
        .get("model")
        .and_then(|value| value.as_str())
        .map(str::trim);
    if raw_model == Some("<synthetic>") {
        return None;
    }

    let model = extract_claude_model(json);
    if model.as_deref() == Some("<synthetic>") {
        return None;
    }

    let request_id = extract_claude_request_id(json);
    let message_id = message
        .get("id")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| request_id.clone())?;

    let usage = extract_token_usage(json)?;
    let total_tokens = usage.input + usage.output + usage.cache_create + usage.cache_read;
    if total_tokens == 0 {
        return None;
    }

    let timestamp = extract_claude_timestamp(json).unwrap_or(session.last_modified);

    Some(ParsedRequest {
        record: LocalRequestRecord {
            session_id: session.session_id.clone(),
            tool: session.tool.clone(),
            timestamp,
            message_id,
            input_tokens: usage.input,
            output_tokens: usage.output,
            cache_create_tokens: usage.cache_create,
            cache_read_tokens: usage.cache_read,
            total_tokens,
            model: model.unwrap_or_else(|| "unknown".to_string()),
            is_subagent,
            ..Default::default()
        },
        request_id,
        is_sidechain: extract_bool(json, "isSidechain"),
    })
}

#[derive(Clone)]
struct ParsedRequest {
    record: LocalRequestRecord,
    request_id: Option<String>,
    is_sidechain: bool,
}

fn resolve_claude_request_key(
    request_map: &HashMap<String, ParsedRequest>,
    candidate: &ParsedRequest,
) -> String {
    let base_id = &candidate.record.message_id;
    let Some(req_id) = candidate.request_id.as_deref() else {
        return base_id.clone();
    };
    if let Some(existing) = request_map.get(base_id) {
        if let Some(existing_req_id) = existing.request_id.as_deref() {
            if existing_req_id != req_id {
                return format!("{base_id}::{req_id}");
            }
        }
    }
    base_id.clone()
}

fn non_empty_str(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn extract_claude_request_id(json: &serde_json::Value) -> Option<String> {
    non_empty_str(json.get("requestId"))
        .or_else(|| non_empty_str(json.pointer("/data/message/requestId")))
}

fn should_replace_request(existing: &ParsedRequest, candidate: &ParsedRequest) -> bool {
    if existing.is_sidechain != candidate.is_sidechain {
        return existing.is_sidechain;
    }
    candidate.record.total_tokens > existing.record.total_tokens
        || (candidate.record.total_tokens == existing.record.total_tokens
            && candidate.record.timestamp > existing.record.timestamp)
}

fn claude_message(json: &serde_json::Value) -> Option<&serde_json::Value> {
    if let Some(message) = json.get("message") {
        if json.get("type").and_then(|value| value.as_str()) == Some("assistant")
            || message.get("usage").is_some()
        {
            return Some(message);
        }
    }

    json.pointer("/data/message/message")
}

fn extract_claude_model(json: &serde_json::Value) -> Option<String> {
    claude_message(json)
        .and_then(|message| extract_model(&serde_json::json!({ "message": message })))
}

fn extract_claude_timestamp_ms(json: &serde_json::Value) -> Option<i64> {
    extract_timestamp_ms(json).or_else(|| {
        json.pointer("/data/message/timestamp")
            .and_then(|value| extract_timestamp_ms(&serde_json::json!({ "timestamp": value })))
    })
}

fn extract_claude_timestamp(json: &serde_json::Value) -> Option<i64> {
    extract_claude_timestamp_ms(json).map(|ms| ms / 1000)
}

fn extract_bool(json: &serde_json::Value, key: &str) -> bool {
    json.get(key)
        .or_else(|| json.pointer(&format!("/data/message/{key}")))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn recorded_session_id(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let value = json
            .get("sessionId")
            .or_else(|| json.pointer("/data/sessionId"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if let Some(value) = value {
            return Some(value.to_string());
        }
    }
    None
}

fn is_system_message(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.starts_with("<local-command-caveat>") || trimmed.contains("<local-command-caveat>") {
        return true;
    }
    if trimmed.starts_with("<command-name>") || trimmed.contains("<command-name>") {
        return true;
    }
    if trimmed.starts_with("<local-command-stdout>") || trimmed.contains("<local-command-stdout>") {
        return true;
    }
    if trimmed.starts_with("<system-reminder>") || trimmed.contains("<system-reminder>") {
        return true;
    }
    trimmed.chars().count() < 3
}

fn extract_user_text(json: &serde_json::Value) -> Option<String> {
    if let Some(message) = json.get("message") {
        if let Some(content) = message.get("content").and_then(|value| value.as_str()) {
            return Some(content.to_string());
        }

        if let Some(content_arr) = message.get("content").and_then(|value| value.as_array()) {
            for item in content_arr {
                if item.get("type").and_then(|value| value.as_str()) == Some("text") {
                    if let Some(text) = item.get("text").and_then(|value| value.as_str()) {
                        return Some(text.to_string());
                    }
                }
            }
        }
    }

    None
}

struct TokenUsage {
    input: u64,
    output: u64,
    cache_create: u64,
    cache_read: u64,
}

fn extract_token_usage(json: &serde_json::Value) -> Option<TokenUsage> {
    let usage = json
        .get("message")
        .and_then(|message| message.get("usage"))
        .or_else(|| json.get("usage"));

    usage
        .and_then(|value| extract_token_usage_from_value(value, true))
        .or_else(|| find_nested_token_usage(json))
}

fn extract_token_usage_from_value(
    value: &serde_json::Value,
    allow_short_aliases: bool,
) -> Option<TokenUsage> {
    let mut input_keys = vec!["input_tokens", "inputTokens"];
    let mut output_keys = vec!["output_tokens", "outputTokens"];
    if allow_short_aliases {
        input_keys.push("input");
        output_keys.push("output");
    }

    let input = extract_u64_by_keys(value, &input_keys);
    let output = extract_u64_by_keys(value, &output_keys);
    let mut cache_create = extract_u64_by_keys(
        value,
        &[
            "cache_creation_input_tokens",
            "cacheCreationInputTokens",
            "cache_create_tokens",
            "cacheCreateTokens",
        ],
    );
    if let Some(creation) = value.get("cache_creation").filter(|v| v.is_object()) {
        let ephemeral_5m = extract_u64_by_keys(creation, &["ephemeral_5m_input_tokens"]);
        let ephemeral_1h = extract_u64_by_keys(creation, &["ephemeral_1h_input_tokens"]);
        cache_create = cache_create.max(ephemeral_5m.saturating_add(ephemeral_1h));
    }
    let cache_read = extract_u64_by_keys(
        value,
        &[
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "cache_read_tokens",
            "cacheReadTokens",
        ],
    );

    if input > 0 || output > 0 || cache_create > 0 || cache_read > 0 {
        Some(TokenUsage {
            input,
            output,
            cache_create,
            cache_read,
        })
    } else {
        None
    }
}

fn find_nested_token_usage(value: &serde_json::Value) -> Option<TokenUsage> {
    if let Some(usage) = extract_token_usage_from_value(value, false) {
        return Some(usage);
    }

    match value {
        serde_json::Value::Array(items) => items.iter().find_map(find_nested_token_usage),
        serde_json::Value::Object(map) => map.values().find_map(find_nested_token_usage),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::constants::TOOL_CLAUDE_CODE;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn test_derive_root_session_id() {
        let project = Path::new("/tmp/projects/my-project");
        let top_level = Path::new("/tmp/projects/my-project/abc-session.jsonl");
        let chat_file = Path::new("/tmp/projects/my-project/abc-session/chat.jsonl");
        let subagent = Path::new("/tmp/projects/my-project/abc-session/subagents/agent-1.jsonl");

        assert_eq!(
            derive_root_session_id(project, top_level),
            Some("abc-session".to_string())
        );
        assert_eq!(
            derive_root_session_id(project, chat_file),
            Some("abc-session".to_string())
        );
        assert!(is_primary_transcript(project, chat_file));
        assert_eq!(
            derive_root_session_id(project, subagent),
            Some("abc-session".to_string())
        );
    }

    #[test]
    fn test_derive_root_session_id_uses_recorded_session_for_flat_agent() {
        let tmpdir = tempdir().unwrap();
        let project = tmpdir.path().join("my-project");
        fs::create_dir_all(&project).unwrap();
        let agent = project.join("agent-1234.jsonl");
        fs::write(
            &agent,
            r#"{"type":"assistant","sessionId":"parent-session","message":{"id":"m","usage":{"input_tokens":1,"output_tokens":1}}}"#,
        )
        .unwrap();

        assert_eq!(
            derive_root_session_id(&project, &agent),
            Some("parent-session".to_string())
        );
        assert!(!is_primary_transcript(&project, &agent));
        assert!(is_flat_agent_transcript(&agent));

        let nested = project.join("parent-session").join("subagents");
        fs::create_dir_all(&nested).unwrap();
        let nested_agent = nested.join("agent-child.jsonl");
        fs::write(
            &nested_agent,
            r#"{"sessionId":"child-session","type":"assistant"}"#,
        )
        .unwrap();
        assert_eq!(
            derive_root_session_id(&project, &nested_agent),
            Some("parent-session".to_string())
        );
    }

    #[test]
    fn test_extract_token_usage_supports_multiple_key_styles() {
        let json = serde_json::json!({
            "message": {
                "usage": {
                    "inputTokens": 10,
                    "outputTokens": 20,
                    "cacheCreationInputTokens": 3,
                    "cacheReadTokens": 4
                }
            }
        });

        let usage = extract_token_usage(&json).unwrap();
        assert_eq!(usage.input, 10);
        assert_eq!(usage.output, 20);
        assert_eq!(usage.cache_create, 3);
        assert_eq!(usage.cache_read, 4);
    }

    #[test]
    fn test_extract_token_usage_falls_back_to_nested_payload_tokens() {
        let json = serde_json::json!({
            "type": "assistant",
            "message": {
                "id": "msg_123"
            },
            "payload": {
                "metrics": {
                    "input_tokens": 42,
                    "output_tokens": 24,
                    "cache_creation_input_tokens": 5,
                    "cache_read_input_tokens": 6
                }
            }
        });

        let usage = extract_token_usage(&json).unwrap();
        assert_eq!(usage.input, 42);
        assert_eq!(usage.output, 24);
        assert_eq!(usage.cache_create, 5);
        assert_eq!(usage.cache_read, 6);
    }

    #[test]
    fn test_extract_token_usage_prefers_nested_payload_when_standard_usage_is_empty() {
        let json = serde_json::json!({
            "message": {
                "usage": {
                    "input_tokens": 0,
                    "output_tokens": 0
                }
            },
            "payload": {
                "usage_breakdown": {
                    "input_tokens": 11,
                    "output_tokens": 7
                }
            }
        });

        let usage = extract_token_usage(&json).unwrap();
        assert_eq!(usage.input, 11);
        assert_eq!(usage.output, 7);
        assert_eq!(usage.cache_create, 0);
        assert_eq!(usage.cache_read, 0);
    }

    #[test]
    fn test_extract_token_usage_does_not_treat_generic_input_output_fields_as_usage() {
        let json = serde_json::json!({
            "payload": {
                "stats": {
                    "input": 10,
                    "output": 20
                }
            }
        });

        assert!(extract_token_usage(&json).is_none());
    }

    #[test]
    fn test_parse_direct_usage_without_message_type() {
        let tmpdir = tempdir().unwrap();
        let session_path = tmpdir.path().join("chat.jsonl");
        fs::write(
            &session_path,
            r#"{"timestamp":"2026-01-01T00:00:00Z","message":{"id":"msg-1","model":"claude-sonnet-4","usage":{"input_tokens":3,"output_tokens":2}}}"#,
        )
        .unwrap();
        let session = SessionFile {
            session_id: "project::session".to_string(),
            tool: TOOL_CLAUDE_CODE.to_string(),
            project_path: "project".to_string(),
            file_path: session_path.to_string_lossy().to_string(),
            transcript_paths: vec![session_path.to_string_lossy().to_string()],
            file_size: fs::metadata(&session_path).unwrap().len(),
            last_modified: 1_700_000_000,
            fingerprint: 1,
        };

        let (_, requests) = parse_claude_session_file(&session);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].total_tokens, 5);
    }

    #[test]
    fn test_parse_claude_session_file_keeps_latest_request_variant() {
        let tmpdir = tempdir().unwrap();
        let project_dir = tmpdir.path().join("project-a");
        fs::create_dir_all(&project_dir).unwrap();
        let session_path = project_dir.join("session-1.jsonl");
        let mut file = fs::File::create(&session_path).unwrap();

        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:01Z",
                "message": {
                    "id": "msg-1",
                    "model": "claude-sonnet-4",
                    "usage": { "inputTokens": 10, "outputTokens": 5 }
                }
            })
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:02Z",
                "message": {
                    "id": "msg-1",
                    "model": "claude-sonnet-4",
                    "usage": { "inputTokens": 10, "outputTokens": 8 }
                }
            })
        )
        .unwrap();

        let session = SessionFile {
            session_id: "project-a::session-1".to_string(),
            tool: TOOL_CLAUDE_CODE.to_string(),
            project_path: "project-a".to_string(),
            file_path: session_path.to_string_lossy().to_string(),
            transcript_paths: vec![session_path.to_string_lossy().to_string()],
            file_size: fs::metadata(&session_path).unwrap().len(),
            last_modified: 1_700_000_000,
            fingerprint: 1,
        };

        let (meta, requests) = parse_claude_session_file(&session);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].output_tokens, 8);
        assert_eq!(meta.message_count, 1);
    }

    #[test]
    fn test_parse_claude_session_file_supports_agent_progress_and_prefers_main_chain() {
        let tmpdir = tempdir().unwrap();
        let project_dir = tmpdir.path().join("project-a");
        fs::create_dir_all(&project_dir).unwrap();
        let session_path = project_dir.join("session-1.jsonl");
        let mut file = fs::File::create(&session_path).unwrap();

        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "progress",
                "data": { "message": {
                    "timestamp": "2026-01-01T00:00:01Z",
                    "isSidechain": true,
                    "message": {
                        "id": "msg-1",
                        "model": "claude-sonnet-4",
                        "usage": { "input_tokens": 10, "output_tokens": 90 }
                    }
                }}
            })
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            serde_json::json!({
                "type": "assistant",
                "timestamp": "2026-01-01T00:00:02Z",
                "message": {
                    "id": "msg-1",
                    "model": "claude-sonnet-4",
                    "usage": { "input_tokens": 10, "output_tokens": 8 }
                }
            })
        )
        .unwrap();

        let session = SessionFile {
            session_id: "project-a::session-1".to_string(),
            tool: TOOL_CLAUDE_CODE.to_string(),
            project_path: "project-a".to_string(),
            file_path: session_path.to_string_lossy().to_string(),
            transcript_paths: vec![session_path.to_string_lossy().to_string()],
            file_size: fs::metadata(&session_path).unwrap().len(),
            last_modified: 1_700_000_000,
            fingerprint: 1,
        };

        let (meta, requests) = parse_claude_session_file(&session);
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].output_tokens, 8);
        assert_eq!(requests[0].model, "claude-sonnet-4");
        assert_eq!(meta.start_time, 1_767_225_601);
    }

    #[test]
    fn test_parse_claude_skips_synthetic_fork_head_and_handles_relocated_and_titles() {
        let tmpdir = tempdir().unwrap();
        let project_dir = tmpdir.path().join("project-a");
        fs::create_dir_all(&project_dir).unwrap();
        let session_path = project_dir.join("session-new.jsonl");
        let mut file = fs::File::create(&session_path).unwrap();

        for line in [
            serde_json::json!({"type":"user","timestamp":"2026-10-01T10:00:00Z","cwd":"/work/old-dir","slug":"old-slug","message":{"role":"user","content":"Hello"}}),
            serde_json::json!({"type":"summary","timestamp":"2026-10-01T10:00:01Z","summary":"Auto summary"}),
            serde_json::json!({"type":"ai-title","timestamp":"2026-10-01T10:00:02Z","aiTitle":"AI generated title"}),
            serde_json::json!({"type":"relocated","timestamp":"2026-10-01T10:00:03Z","relocatedCwd":"/work/new-dir"}),
            // Synthetic model must be ignored completely
            serde_json::json!({"type":"assistant","timestamp":"2026-10-01T10:00:04Z","message":{"id":"msg-syn","model":"<synthetic>","usage":{"input_tokens":50,"output_tokens":5}}}),
            // Ephemeral cache_creation breakdown (5m + 1h = 150 > cache_creation_input_tokens = 0)
            serde_json::json!({"type":"assistant","timestamp":"2026-10-01T10:00:05Z","requestId":"req_1","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":100,"output_tokens":40,"cache_creation":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":50},"cache_read_input_tokens":20}}}),
            // Distinct requestId with same message.id must not collapse into req_1
            serde_json::json!({"type":"assistant","timestamp":"2026-10-01T10:00:06Z","requestId":"req_2","message":{"id":"msg-1","model":"claude-opus-4-6","usage":{"input_tokens":10,"output_tokens":5}}}),
            serde_json::json!({"type":"custom-title","timestamp":"2026-10-01T10:00:07Z","customTitle":"Pinned user title"}),
        ] {
            writeln!(file, "{line}").unwrap();
        }

        let subagent_path = project_dir.join("agent-fork.jsonl");
        let mut sub_file = fs::File::create(&subagent_path).unwrap();
        for line in [
            serde_json::json!({"type":"fork-context-ref","timestamp":"2026-10-01T10:01:00Z"}),
            // Parent reply copied before fork's first prompt: must be skipped
            serde_json::json!({"type":"assistant","timestamp":"2026-10-01T10:01:01Z","message":{"id":"msg-parent-copy","model":"claude-opus-4-6","usage":{"input_tokens":999,"output_tokens":99}}}),
            // Fork's own prompt ends fork_head
            serde_json::json!({"type":"user","timestamp":"2026-10-01T10:01:02Z","message":{"role":"user","content":"Explore sub-task"}}),
            // Fork's own reply: must be counted
            serde_json::json!({"type":"assistant","timestamp":"2026-10-01T10:01:03Z","requestId":"req_sub","message":{"id":"msg-sub-1","model":"claude-opus-4-6","usage":{"input_tokens":30,"output_tokens":12}}}),
        ] {
            writeln!(sub_file, "{line}").unwrap();
        }

        let session = SessionFile {
            session_id: "project-a::session-new".to_string(),
            tool: TOOL_CLAUDE_CODE.to_string(),
            project_path: "project-a".to_string(),
            file_path: session_path.to_string_lossy().to_string(),
            transcript_paths: vec![
                session_path.to_string_lossy().to_string(),
                subagent_path.to_string_lossy().to_string(),
            ],
            file_size: 1000,
            last_modified: 1_700_000_000,
            fingerprint: 1,
        };

        let (meta, requests) = parse_claude_session_file(&session);
        assert_eq!(meta.cwd.as_deref(), Some("/work/new-dir"));
        assert_eq!(meta.project_name.as_deref(), Some("new-dir"));
        assert_eq!(meta.session_name.as_deref(), Some("Pinned user title"));
        assert_eq!(meta.models, vec!["claude-opus-4-6".to_string()]);
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].cache_create_tokens, 150);
        assert_eq!(requests[0].cache_read_tokens, 20);
        assert_eq!(requests[1].input_tokens, 10);
        assert_eq!(requests[2].message_id, "msg-sub-1");
        assert!(requests[2].is_subagent);
    }
}
