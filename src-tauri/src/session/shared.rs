use serde_json::Value;

pub(in crate::session) fn extract_project_name(cwd: &str) -> Option<String> {
    if cwd.is_empty() {
        return None;
    }

    let normalized = cwd.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    parts.last().map(|value| value.to_string())
}

pub(in crate::session) fn extract_u64_by_keys(value: &Value, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(parse_u64_from_value))
        .unwrap_or(0)
}

pub(in crate::session) fn parse_u64_from_value(value: &Value) -> Option<u64> {
    if let Some(num) = value.as_u64() {
        return Some(num);
    }
    if let Some(num) = value.as_i64() {
        return Some(num.max(0) as u64);
    }
    if let Some(num) = value.as_f64() {
        return Some(num.max(0.0) as u64);
    }
    None
}

pub(in crate::session) fn extract_model(json: &Value) -> Option<String> {
    let model = json
        .get("message")
        .and_then(|message| message.get("model"))
        .and_then(|value| value.as_str())
        .or_else(|| json.get("model").and_then(|value| value.as_str()));

    let model = model?;
    if model.is_empty() || model == "unknown" {
        return None;
    }
    if model.starts_with('<') && model.ends_with('>') {
        return None;
    }
    Some(model.to_string())
}

/// 本地日志估算单次请求耗时的上限（2 小时），超过则视为会话空闲间隔而非单次推理耗时。
pub(in crate::session) const MAX_LOCAL_REQUEST_DURATION_MS: u64 = 2 * 60 * 60 * 1000;

pub(in crate::session) fn extract_timestamp(json: &Value) -> Option<i64> {
    extract_timestamp_ms(json).map(|ms| ms / 1000)
}

pub(in crate::session) fn extract_timestamp_ms(json: &Value) -> Option<i64> {
    let ts = json
        .get("timestamp")
        .or_else(|| json.get("createdAt"))
        .or_else(|| json.get("created_at"))
        .or_else(|| json.get("time"))
        .or_else(|| json.get("date"));

    let ts = ts?;
    if let Some(num) = ts.as_u64() {
        return Some(if num > 10_000_000_000 {
            num as i64
        } else {
            (num as i64).saturating_mul(1000)
        });
    }
    if let Some(text) = ts.as_str() {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(text) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

/// 在不做完整 JSON 反序列化的前提下，从行首/前部快速提取 `"timestamp":"<RFC3339>"` 的毫秒时间戳。
/// 用于跳过超大 `function_call_output` / `tool_result` 行时仍保留精确的时序边界与耗时基准。
pub(in crate::session) fn extract_fast_line_timestamp_ms(line: &str) -> Option<i64> {
    let prefix = if line.len() > 512 {
        let mut end = 512;
        while end > 0 && !line.is_char_boundary(end) {
            end -= 1;
        }
        &line[..end]
    } else {
        line
    };
    let key_pos = prefix.find("\"timestamp\"")?;
    let rest = &prefix[key_pos + "\"timestamp\"".len()..];
    let colon_pos = rest.find(':')?;
    let val = rest[colon_pos + 1..].trim_start();
    if let Some(after_quote) = val.strip_prefix('"') {
        let end_quote = after_quote.find('"')?;
        let ts_str = &after_quote[..end_quote];
        return chrono::DateTime::parse_from_rfc3339(ts_str)
            .ok()
            .map(|dt| dt.timestamp_millis());
    }
    None
}

/// 根据两个毫秒时间戳估算单次本地请求耗时；仅接受 `(0, 2h]` 范围内的正间隔。
pub(in crate::session) fn bounded_duration_ms(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<u64> {
    let diff = end_ms?.checked_sub(start_ms?)?;
    if diff <= 0 {
        return None;
    }
    let duration_ms = diff as u64;
    (duration_ms <= MAX_LOCAL_REQUEST_DURATION_MS).then_some(duration_ms)
}

/// 估算本地请求的输出速率（tokens/s）。
///
/// - 当具备精确首字延迟 `ttft_ms`（且小于 `duration_ms`）时，以解码时长
///   `duration_ms - ttft_ms` 计算真实生成速率；
/// - 否则以总耗时 `duration_ms` 计算速率下限（与 Magpie Floor 口径一致）。
pub(in crate::session) fn estimate_local_output_tps(
    output_tokens: u64,
    duration_ms: Option<u64>,
    ttft_ms: Option<u64>,
) -> Option<f64> {
    if output_tokens == 0 {
        return None;
    }
    let duration_ms = duration_ms.filter(|&ms| ms > 0 && ms <= MAX_LOCAL_REQUEST_DURATION_MS)?;
    let effective_ms = match ttft_ms {
        Some(ttft) if ttft > 0 && ttft < duration_ms => duration_ms - ttft,
        _ => duration_ms,
    };
    if effective_ms == 0 {
        return None;
    }
    let tps = output_tokens as f64 / (effective_ms as f64 / 1000.0);
    (tps.is_finite() && tps > 0.0).then_some(tps)
}

pub(in crate::session) fn truncate_string(value: &str, max_len: usize) -> String {
    let trimmed = value.trim();
    if trimmed.chars().count() <= max_len {
        trimmed.to_string()
    } else {
        let truncated: String = trimmed.chars().take(max_len).collect();
        format!("{truncated}...")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_line_timestamp_extracts_rfc3339_without_full_json_parse() {
        let line = r#"{"timestamp":"2026-04-01T10:00:02.500Z","type":"response_item","payload":{"type":"function_call_output","output":"huge"}}"#;
        assert_eq!(
            extract_fast_line_timestamp_ms(line),
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-04-01T10:00:02.500Z")
                    .unwrap()
                    .timestamp_millis()
            )
        );
    }

    #[test]
    fn truncate_string_keeps_or_truncates_text() {
        assert_eq!(truncate_string("hello", 10), "hello");
        assert_eq!(truncate_string("hello world", 5), "hello...");
    }

    #[test]
    fn extract_project_name_supports_posix_and_windows_paths() {
        assert_eq!(
            extract_project_name("/Users/test/projects/my-app"),
            Some("my-app".to_string())
        );
        assert_eq!(
            extract_project_name("/home/user/code/UsageMeter"),
            Some("UsageMeter".to_string())
        );
        assert_eq!(
            extract_project_name("C:\\Users\\test\\project"),
            Some("project".to_string())
        );
        assert_eq!(extract_project_name(""), None);
        assert_eq!(extract_project_name("/"), None);
    }
}
