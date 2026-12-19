use crate::session::opencode_reader::OpenCodeMessageSnapshot;
use serde_json::Value;

pub(in crate::session) fn parse_message_snapshot(
    storage_id: &str,
    source_path: &str,
    raw_session_id: &str,
    raw_message_id: &str,
    data: &Value,
    fallback_time_updated_ms: i64,
    source_kind: &'static str,
) -> Option<OpenCodeMessageSnapshot> {
    parse_message_snapshot_with_role(
        storage_id,
        source_path,
        raw_session_id,
        raw_message_id,
        data,
        fallback_time_updated_ms,
        source_kind,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::session) fn parse_v2_message_snapshot(
    storage_id: &str,
    source_path: &str,
    raw_session_id: &str,
    raw_message_id: &str,
    message_type: &str,
    data: &Value,
    fallback_time_updated_ms: i64,
    source_kind: &'static str,
) -> Option<OpenCodeMessageSnapshot> {
    if !matches!(message_type, "assistant" | "compaction") {
        return None;
    }
    parse_message_snapshot_with_role(
        storage_id,
        source_path,
        raw_session_id,
        raw_message_id,
        data,
        fallback_time_updated_ms,
        source_kind,
        Some("assistant"),
    )
}

#[allow(clippy::too_many_arguments)]
fn parse_message_snapshot_with_role(
    storage_id: &str,
    source_path: &str,
    raw_session_id: &str,
    raw_message_id: &str,
    data: &Value,
    fallback_time_updated_ms: i64,
    source_kind: &'static str,
    role_override: Option<&str>,
) -> Option<OpenCodeMessageSnapshot> {
    let role = role_override.unwrap_or_else(|| {
        data.get("role")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
    });
    if role != "assistant" {
        return None;
    }

    let canonical_session_id =
        canonical_opencode_session_id_for_storage(storage_id, raw_session_id);
    let message_id = if raw_message_id.is_empty() {
        data.get("id")
            .or_else(|| data.get("messageID"))
            .or_else(|| data.get("messageId"))
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .trim()
            .to_string()
    } else {
        raw_message_id.trim().to_string()
    };
    if canonical_session_id.trim().is_empty() || message_id.trim().is_empty() {
        return None;
    }

    let tokens = data.get("tokens").and_then(Value::as_object);
    let input_tokens = tokens
        .and_then(|tokens| tokens.get("input"))
        .map(to_non_negative_u64)
        .unwrap_or(0);
    let reasoning_tokens = tokens
        .and_then(|tokens| tokens.get("reasoning"))
        .map(to_non_negative_u64)
        .unwrap_or(0);
    // 上游 opencode 的 raw tokens.output 不含 reasoning（reasoning 单列在 tokens.reasoning），
    // 因此这里把 reasoning 并入 output_tokens，使字段口径与 meta.rs 一致：
    // output_tokens 含 reasoning，total_tokens = input + cache_read + cache_write + output
    // （不把 reasoning 单列成 total 的加项）。
    // 注意：若上游将来把 reasoning 并入 output 字段，此处的相加必须移除，否则会双计。
    let output_tokens = tokens
        .and_then(|tokens| tokens.get("output"))
        .map(to_non_negative_u64)
        .unwrap_or(0)
        + reasoning_tokens;
    let cache_read_tokens = tokens
        .and_then(|tokens| tokens.get("cache"))
        .and_then(|cache| cache.get("read"))
        .map(to_non_negative_u64)
        .unwrap_or(0);
    let cache_create_tokens = tokens
        .and_then(|tokens| tokens.get("cache"))
        .and_then(|cache| cache.get("write"))
        .map(to_non_negative_u64)
        .unwrap_or(0);
    let total_tokens = input_tokens + output_tokens + cache_read_tokens + cache_create_tokens;
    let explicit_cost = data
        .get("cost")
        .and_then(|value| value.as_f64())
        .filter(|cost| cost.is_finite() && *cost > 0.0);
    if total_tokens == 0 && explicit_cost.unwrap_or(0.0) <= 0.0 {
        return None;
    }

    let timestamp_ms = extract_opencode_timestamp_ms(data).unwrap_or(fallback_time_updated_ms);
    if timestamp_ms <= 0 {
        return None;
    }
    let timestamp_sec = timestamp_ms / 1000;
    let duration_ms = extract_opencode_duration_ms(data);

    let provider_id = data
        .get("providerID")
        .or_else(|| data.get("providerId"))
        .or_else(|| data.get("provider"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let model_id = data
        .get("modelID")
        .or_else(|| data.get("modelId"))
        .or_else(|| data.get("model").filter(|value| value.is_string()))
        .or_else(|| {
            data.get("model")
                .and_then(|value| value.as_object())
                .and_then(|model| model.get("id"))
        })
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let provider_id = provider_id.or_else(|| {
        data.get("model")
            .and_then(|value| value.as_object())
            .and_then(|model| model.get("providerID"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
    });
    let model = normalize_model_string(provider_id.as_deref(), model_id.as_deref());
    let cwd = data
        .pointer("/path/cwd")
        .or_else(|| data.pointer("/path/cwdPath"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let title = data
        .get("title")
        .or_else(|| data.get("sessionTitle"))
        .and_then(|value| value.as_str())
        .map(str::to_string);

    Some(OpenCodeMessageSnapshot {
        source_path: source_path.to_string(),
        canonical_session_id,
        raw_message_id: message_id,
        timestamp_sec,
        model,
        cwd,
        title,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_create_tokens,
        cache_read_tokens,
        total_tokens,
        explicit_cost,
        duration_ms,
        source_kind,
    })
}

pub(in crate::session) fn normalize_model_string(
    provider_id: Option<&str>,
    model_id: Option<&str>,
) -> String {
    match (provider_id, model_id) {
        (_, Some(model)) if !model.is_empty() => model.to_string(),
        (Some(provider), None) if !provider.is_empty() => provider.to_string(),
        _ => "unknown".to_string(),
    }
}

#[allow(dead_code)]
pub(in crate::session) fn canonical_opencode_session_id(raw_session_id: &str) -> String {
    canonical_opencode_session_id_for_storage("native", raw_session_id)
}

pub(in crate::session) fn canonical_opencode_session_id_for_storage(
    storage_id: &str,
    raw_session_id: &str,
) -> String {
    let storage_id = if storage_id.trim().is_empty() {
        "native"
    } else {
        storage_id.trim()
    };
    if raw_session_id.starts_with(&format!("opencode::{storage_id}::")) {
        raw_session_id.to_string()
    } else if let Some(legacy) = raw_session_id.strip_prefix("opencode::") {
        format!("opencode::{}::{}", storage_id, legacy)
    } else {
        format!("opencode::{}::{}", storage_id, raw_session_id)
    }
}

fn extract_opencode_timestamp_ms(data: &Value) -> Option<i64> {
    let created = data
        .pointer("/time/created")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    if created > 0 {
        return Some(created);
    }
    let completed = data
        .pointer("/time/completed")
        .and_then(|value| value.as_i64())
        .unwrap_or(0);
    (completed > 0).then_some(completed)
}

fn extract_opencode_duration_ms(data: &Value) -> Option<u64> {
    let created = data
        .pointer("/time/created")
        .and_then(|value| value.as_i64())
        .filter(|&v| v > 0)?;
    let completed = data
        .pointer("/time/completed")
        .and_then(|value| value.as_i64())
        .filter(|&v| v > 0)?;
    crate::session::shared::bounded_duration_ms(Some(created), Some(completed))
}

fn to_non_negative_u64(value: &Value) -> u64 {
    value
        .as_i64()
        .map(|v| v.max(0) as u64)
        .or_else(|| value.as_u64())
        .unwrap_or(0)
}
