//! OpenAI-compatible proxy forwarding and usage capture for Codex.

use super::collector::UsageCollector;
use super::request_body::ForwardRequestBody;
use super::sse::SseEventReader;
use super::types::{elapsed_millis, output_tokens_per_second, RequestContext, UsageRecord};
use crate::net::HttpClientFactory;
use async_stream::stream;
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use http_body_util::StreamBody;
use hyper::body::Frame;
use hyper::{header, HeaderMap, Method};
use reqwest::Client;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub type BoxBody = http_body_util::combinators::UnsyncBoxBody<Bytes, std::io::Error>;
const USAGE_MISSING_STATUS_CODE: u16 = 599;
static OPENAI_FALLBACK_MESSAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

pub enum OpenAiForwardResult {
    Streaming {
        status_code: u16,
        headers: Vec<(String, String)>,
        body: BoxBody,
    },
    NonStreaming {
        status_code: u16,
        headers: Vec<(String, String)>,
        content: Vec<u8>,
    },
    UpstreamError {
        status_code: u16,
        headers: Vec<(String, String)>,
        content: Vec<u8>,
    },
}

pub struct OpenAiForwarder {
    client: Client,
    streaming_client: Client,
    usage_collector: Arc<UsageCollector>,
    /// 流式空闲超时：`None` 表示关闭（不设超时）
    streaming_idle_timeout: Option<Duration>,
}

#[derive(Debug, Clone, Default)]
struct OpenAiUsage {
    message_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_create_tokens: u64,
    reasoning_tokens: u64,
}

struct OpenAiStreamFinishGuard {
    recorded: Arc<AtomicBool>,
    usage_candidate: Arc<Mutex<Option<OpenAiUsage>>>,
    first_token_time: Arc<Mutex<Option<Instant>>>,
    collector: Arc<UsageCollector>,
    context: RequestContext,
    status_code: u16,
}

impl Drop for OpenAiStreamFinishGuard {
    fn drop(&mut self) {
        let Some(handle) = tokio::runtime::Handle::try_current().ok() else {
            return;
        };
        let recorded = self.recorded.clone();
        let usage_candidate = self.usage_candidate.clone();
        let first_token_time = self.first_token_time.clone();
        let collector = self.collector.clone();
        let context = self.context.clone();
        let status_code = self.status_code;
        handle.spawn(async move {
            finish_openai_stream_once(
                recorded,
                usage_candidate,
                first_token_time,
                collector,
                context,
                status_code,
                false,
            )
            .await;
        });
    }
}

impl OpenAiForwarder {
    pub fn new(
        usage_collector: Arc<UsageCollector>,
        request_timeout_secs: u64,
        streaming_idle_timeout_secs: u64,
    ) -> Result<Self, String> {
        let builder = Client::builder()
            .timeout(Duration::from_secs(request_timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .http1_title_case_headers()
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_deflate();
        let client = HttpClientFactory::global()
            .apply_proxy_to_builder(builder)
            .build()
            .map_err(|e| format!("Failed to create OpenAI HTTP client: {}", e))?;
        let streaming_client = HttpClientFactory::global()
            .build_streaming_http1(request_timeout_secs, streaming_idle_timeout_secs)?;
        let streaming_idle_timeout = if streaming_idle_timeout_secs > 0 {
            Some(Duration::from_secs(streaming_idle_timeout_secs))
        } else {
            None
        };
        Ok(Self {
            client,
            streaming_client,
            usage_collector,
            streaming_idle_timeout,
        })
    }

    pub async fn forward_with_headers(
        &self,
        method: Method,
        path: &str,
        mut headers: HeaderMap,
        body: ForwardRequestBody,
        mut context: RequestContext,
    ) -> Result<OpenAiForwardResult, String> {
        let target_base_url = context
            .target_base_url
            .clone()
            .ok_or_else(|| "No target base URL found for Codex provider".to_string())?;
        let url = openai_endpoint_url(&target_base_url, path);

        let (body, observation) = match body {
            ForwardRequestBody::Buffered(mut body) => {
                if let Ok(mut json) = serde_json::from_slice::<Value>(&body) {
                    context.model = json
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    context.stream = json
                        .get("stream")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);

                    // Chat Completions only reports usage in the final stream
                    // chunk when include_usage is enabled. Add it while the
                    // request is still buffered so the accounting path does
                    // not depend on every client knowing this provider detail.
                    if context.stream && is_chat_completions_path(path) {
                        ensure_stream_usage_option(&mut json);
                        if let Ok(encoded) = serde_json::to_vec(&json) {
                            body = encoded.into();
                            headers.remove(header::CONTENT_LENGTH);
                        }
                    }
                }
                (body.into(), None)
            }
            ForwardRequestBody::Streaming { body, observation } => (body, observation),
        };

        let prefer_streaming_client =
            observation.is_some() || should_use_streaming_client(&headers, context.stream);

        let method = reqwest::Method::from_bytes(method.as_str().as_bytes())
            .unwrap_or(reqwest::Method::POST);
        let client = if prefer_streaming_client {
            &self.streaming_client
        } else {
            &self.client
        };
        let mut request = client.request(method, &url);
        request = apply_passthrough_headers(request, &headers);
        request = apply_stream_content_length(request, &headers);
        let response = request
            .body(body)
            .send()
            .await
            .map_err(|e| format!("Failed to send Codex request: {}", e))?;
        if let Some(observation) = observation {
            observation.apply_to_context(&mut context);
        }

        let status = response.status();
        let status_code = status.as_u16();
        let upstream_is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.contains("text/event-stream"))
            .unwrap_or(false);
        let response_headers = collect_passthrough_response_headers(response.headers());

        if !status.is_success() {
            let content = response
                .bytes()
                .await
                .map_err(|e| format!("Failed to read Codex error response: {}", e))?
                .to_vec();
            self.record_error(&context, status_code).await;
            return Ok(OpenAiForwardResult::UpstreamError {
                status_code,
                headers: response_headers,
                content,
            });
        }

        if context.stream || upstream_is_sse {
            Ok(OpenAiForwardResult::Streaming {
                status_code,
                headers: response_headers,
                body: self.handle_streaming(response, context).await?,
            })
        } else {
            let bytes = response
                .bytes()
                .await
                .map_err(|e| format!("Failed to read Codex response: {}", e))?;
            self.record_json_response(&bytes, context, status_code)
                .await;
            Ok(OpenAiForwardResult::NonStreaming {
                status_code,
                headers: response_headers,
                content: bytes.to_vec(),
            })
        }
    }

    pub async fn forward_passthrough(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: bytes::Bytes,
        context: RequestContext,
    ) -> Result<OpenAiForwardResult, String> {
        self.forward_passthrough_stream(method, path, headers, body.into(), context)
            .await
    }

    pub async fn forward_passthrough_stream(
        &self,
        method: Method,
        path: &str,
        headers: HeaderMap,
        body: reqwest::Body,
        context: RequestContext,
    ) -> Result<OpenAiForwardResult, String> {
        let target_base_url = context
            .target_base_url
            .clone()
            .ok_or_else(|| "No target base URL found for Codex provider".to_string())?;
        let url = openai_endpoint_url(&target_base_url, path);

        let method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let mut request = self.streaming_client.request(method, &url);
        request = apply_passthrough_headers(request, &headers);
        request = apply_stream_content_length(request, &headers);

        let response = request
            .body(body)
            .send()
            .await
            .map_err(|e| format!("Failed to send Codex passthrough request: {}", e))?;
        let status_code = response.status().as_u16();
        let response_headers = collect_passthrough_response_headers(response.headers());
        let stream = response
            .bytes_stream()
            .map_ok(Frame::data)
            .map_err(|e| std::io::Error::other(e.to_string()));
        Ok(OpenAiForwardResult::Streaming {
            status_code,
            headers: response_headers,
            body: http_body_util::BodyExt::boxed_unsync(StreamBody::new(stream)),
        })
    }

    async fn record_error(&self, context: &RequestContext, status_code: u16) {
        let now = chrono::Utc::now().timestamp_millis();
        let duration_ms = context.start_time.elapsed().as_millis() as u64;
        let mut record = UsageRecord {
            timestamp: now,
            message_id: format!("codex_error_{}_{}", now, status_code),
            model: context.model.clone().unwrap_or_default(),
            session_id: context.session_id.clone(),
            request_start_time: context.start_time_ms,
            request_end_time: now,
            duration_ms,
            status_code,
            api_key_prefix: context.api_key_prefix.clone(),
            request_base_url: context.request_base_url.clone(),
            client_tool: context.client_tool.clone(),
            proxy_profile_id: context.proxy_profile_id.clone(),
            client_detection_method: context.client_detection_method.clone(),
            ..Default::default()
        };
        context.apply_provenance(&mut record);
        record.usage_source = super::types::default_usage_source();
        self.usage_collector.record(record).await;
    }

    async fn record_json_response(&self, bytes: &[u8], context: RequestContext, status_code: u16) {
        let usage = serde_json::from_slice::<Value>(bytes)
            .ok()
            .and_then(|value| parse_openai_usage(&value));
        self.record_usage_optional(usage, context, status_code)
            .await;
    }

    async fn record_usage_optional(
        &self,
        usage: Option<OpenAiUsage>,
        context: RequestContext,
        status_code: u16,
    ) {
        record_usage_with_collector_optional(
            self.usage_collector.clone(),
            usage,
            context,
            status_code,
            None,
            None,
        )
        .await;
    }

    async fn handle_streaming(
        &self,
        response: reqwest::Response,
        context: RequestContext,
    ) -> Result<BoxBody, String> {
        let status_code = response.status().as_u16();
        let collector = self.usage_collector.clone();
        let usage_candidate = Arc::new(Mutex::new(None::<OpenAiUsage>));
        let first_token_time = Arc::new(Mutex::new(None::<Instant>));
        let recorded = Arc::new(AtomicBool::new(false));
        let context_for_finish = context.clone();
        let finish_guard = OpenAiStreamFinishGuard {
            recorded: recorded.clone(),
            usage_candidate: usage_candidate.clone(),
            first_token_time: first_token_time.clone(),
            collector: collector.clone(),
            context: context.clone(),
            status_code,
        };
        let stream = response.bytes_stream();
        // 在 stream! 宏外复制超时配置，避免 &self 逃逸
        let idle_timeout = self.streaming_idle_timeout;

        let passthrough = stream! {
            let _finish_guard = finish_guard;
            let mut reader = SseEventReader::new();
            let mut stream = std::pin::pin!(stream);
            let idle_timeout = idle_timeout;
            let mut completed_normally = false;

            loop {
                let chunk_result = match idle_timeout {
                    Some(timeout) => match tokio::time::timeout(timeout, stream.next()).await {
                        Ok(Some(next)) => next,
                        Ok(None) => {
                            completed_normally = true;
                            break;
                        }
                        Err(_) => {
                            yield Err(std::io::Error::other(
                                "SSE stream idle timeout: no data from upstream",
                            ));
                            break;
                        }
                    },
                None => match stream.next().await {
                    Some(next) => next,
                    None => {
                        completed_normally = true;
                        break;
                    }
                },
                };

                match chunk_result {
                    Ok(bytes) => {
                        // 驱动公共 SSE 解析骨架，仅保留消费回调
                        reader
                            .push_bytes(&bytes, |value| {
                                let first_token_time = first_token_time.clone();
                                let usage_candidate = usage_candidate.clone();
                                async move {
                                    if first_token_candidate(&value) {
                                        let mut first = first_token_time.lock().await;
                                        if first.is_none() {
                                            *first = Some(Instant::now());
                                        }
                                    }
                                    if let Some(usage) = parse_openai_stream_usage_event(&value) {
                                        *usage_candidate.lock().await = Some(usage);
                                    }
                                }
                            })
                            .await;
                        yield Ok(Frame::data(bytes));
                    }
                    Err(e) => {
                        yield Err(std::io::Error::other(e.to_string()));
                        break;
                    }
                }
            }

            // 流尾未以空行结束的最后一个事件（[DONE] 过滤在公共层完成）
            reader
                .finish(|value| {
                    let first_token_time = first_token_time.clone();
                    let usage_candidate = usage_candidate.clone();
                    async move {
                        if first_token_candidate(&value) {
                            let mut first = first_token_time.lock().await;
                            if first.is_none() {
                                *first = Some(Instant::now());
                            }
                        }
                        if let Some(usage) = parse_openai_stream_usage_event(&value) {
                            *usage_candidate.lock().await = Some(usage);
                        }
                    }
                })
                .await;

            finish_openai_stream_once(
                recorded,
                usage_candidate,
                first_token_time,
                collector,
                context_for_finish,
                status_code,
                completed_normally,
            )
            .await;
        };

        Ok(http_body_util::BodyExt::boxed_unsync(StreamBody::new(
            passthrough,
        )))
    }
}

async fn finish_openai_stream_once(
    recorded: Arc<AtomicBool>,
    usage_candidate: Arc<Mutex<Option<OpenAiUsage>>>,
    first_token_time: Arc<Mutex<Option<Instant>>>,
    collector: Arc<UsageCollector>,
    context: RequestContext,
    status_code: u16,
    completed_normally: bool,
) {
    if recorded.swap(true, Ordering::SeqCst) {
        return;
    }
    let usage = usage_candidate.lock().await.take();
    let ttft_ms = first_token_time
        .lock()
        .await
        .map(|instant| elapsed_millis(context.start_time, instant));
    let generation_duration = if completed_normally
        && usage
            .as_ref()
            .map(|usage| usage.output_tokens > 0)
            .unwrap_or(false)
    {
        first_token_time
            .lock()
            .await
            .and_then(|first| Instant::now().checked_duration_since(first))
    } else {
        None
    };
    record_usage_with_collector_optional(
        collector,
        usage,
        context,
        status_code,
        ttft_ms,
        generation_duration,
    )
    .await;
}

async fn record_usage_with_collector(
    collector: Arc<UsageCollector>,
    usage: OpenAiUsage,
    context: RequestContext,
    status_code: u16,
    ttft_ms: Option<u64>,
    generation_duration: Option<Duration>,
) {
    let now = chrono::Utc::now().timestamp_millis();
    let duration_ms = context.start_time.elapsed().as_millis() as u64;
    let output_tokens_per_second =
        output_tokens_per_second(usage.output_tokens, generation_duration);
    let message_id = if usage.message_id.is_empty() {
        next_openai_fallback_message_id(now)
    } else {
        usage.message_id.clone()
    };
    let total_tokens = usage.input_tokens
        + usage.cache_create_tokens
        + usage.cache_read_tokens
        + usage.output_tokens;
    let mut record = UsageRecord {
        timestamp: now,
        message_id,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_create_tokens: usage.cache_create_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        reasoning_tokens: usage.reasoning_tokens,
        total_tokens,
        model: if usage.model.is_empty() {
            context.model.clone().unwrap_or_default()
        } else {
            usage.model
        },
        session_id: context.session_id.clone(),
        request_start_time: context.start_time_ms,
        request_end_time: now,
        duration_ms,
        output_tokens_per_second,
        ttft_ms,
        status_code,
        estimated_cost: 0.0,
        pricing_snapshot_id: None,
        cost_locked: false,
        api_key_prefix: context.api_key_prefix.clone(),
        request_base_url: context.request_base_url.clone(),
        client_tool: context.client_tool.clone(),
        proxy_profile_id: context.proxy_profile_id.clone(),
        client_detection_method: context.client_detection_method.clone(),
        ..Default::default()
    };
    context.apply_provenance(&mut record);
    collector.record(record).await;
}

/// 记录使用量（可选 usage），即使解析失败也创建带状态码的记录
async fn record_usage_with_collector_optional(
    collector: Arc<UsageCollector>,
    usage: Option<OpenAiUsage>,
    context: RequestContext,
    status_code: u16,
    ttft_ms: Option<u64>,
    generation_duration: Option<Duration>,
) {
    match usage {
        Some(usage) => {
            record_usage_with_collector(
                collector,
                usage,
                context,
                status_code,
                ttft_ms,
                generation_duration,
            )
            .await;
        }
        None => {
            let now = chrono::Utc::now().timestamp_millis();
            let duration_ms = context.start_time.elapsed().as_millis() as u64;
            let mut record = UsageRecord {
                timestamp: now,
                message_id: format!("codex_usage_missing_{}_{}", now, status_code),
                input_tokens: 0,
                output_tokens: 0,
                cache_create_tokens: 0,
                cache_read_tokens: 0,
                reasoning_tokens: 0,
                total_tokens: 0,
                model: context.model.clone().unwrap_or_default(),
                session_id: context.session_id.clone(),
                request_start_time: context.start_time_ms,
                request_end_time: now,
                duration_ms,
                output_tokens_per_second: None,
                ttft_ms,
                // The upstream request returned a success status, but without
                // parseable usage the proxy cannot account for tokens
                // truthfully. Mark it as a proxy-side accounting error so
                // default success-only summaries do not silently undercount.
                status_code: if (200..300).contains(&status_code) {
                    USAGE_MISSING_STATUS_CODE
                } else {
                    status_code
                },
                estimated_cost: 0.0,
                pricing_snapshot_id: None,
                cost_locked: false,
                api_key_prefix: context.api_key_prefix.clone(),
                request_base_url: context.request_base_url.clone(),
                client_tool: context.client_tool.clone(),
                proxy_profile_id: context.proxy_profile_id.clone(),
                client_detection_method: context.client_detection_method.clone(),
                ..Default::default()
            };
            context.apply_provenance(&mut record);
            record.usage_source = super::types::default_usage_source();
            collector.record(record).await;
        }
    }
}

fn apply_passthrough_headers(
    mut request: reqwest::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        let name = name.as_str();
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "host"
                | "content-length"
                | "connection"
                | "accept-encoding"
                | "proxy-authorization"
                | "transfer-encoding"
                | "te"
                | "trailer"
                | "upgrade"
        ) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            request = request.header(name, value);
        }
    }
    request
}

fn apply_stream_content_length(
    request: reqwest::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    if let Some(value) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    {
        request.header(reqwest::header::CONTENT_LENGTH, value)
    } else {
        request
    }
}

fn collect_passthrough_response_headers(
    headers: &reqwest::header::HeaderMap,
) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let lower = name.as_str().to_ascii_lowercase();
            if is_hop_by_hop_response_header(&lower) {
                return None;
            }
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect()
}

fn is_hop_by_hop_response_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn openai_endpoint_url(target_base_url: &str, path: &str) -> String {
    let base = target_base_url.trim_end_matches('/');
    let raw_path = path.trim_start_matches('/');
    let base_ends_with_v1 = reqwest::Url::parse(base)
        .ok()
        .is_some_and(|url| url.path().trim_end_matches('/').rsplit('/').next() == Some("v1"));
    let raw_path = if base_ends_with_v1 {
        raw_path
            .strip_prefix("v1")
            .filter(|suffix| {
                suffix.is_empty() || suffix.starts_with('/') || suffix.starts_with('?')
            })
            .map(|suffix| suffix.strip_prefix('/').unwrap_or(suffix))
            .unwrap_or(raw_path)
    } else {
        raw_path
    };
    format!("{}/{}", base, raw_path)
}

fn first_token_candidate(value: &Value) -> bool {
    if let Some(choices) = value.get("choices").and_then(|v| v.as_array()) {
        return choices.iter().any(choice_has_output_payload);
    }

    if let Some(event_type) = value.get("type").and_then(|v| v.as_str()) {
        match event_type {
            "response.output_text.delta"
            | "response.function_call_arguments.delta"
            | "response.reasoning.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_text.delta" => {
                return non_empty_json_string(value.get("delta"));
            }
            "response.output_item.added"
            | "response.output_item.delta"
            | "response.output_item.done" => {
                return value
                    .get("item")
                    .map(value_has_output_payload)
                    .unwrap_or(false);
            }
            _ => {}
        }
    }

    value_has_output_payload(value)
}

fn choice_has_output_payload(choice: &Value) -> bool {
    choice
        .get("delta")
        .map(value_has_output_payload)
        .unwrap_or(false)
        || choice
            .get("message")
            .map(value_has_output_payload)
            .unwrap_or(false)
        || non_empty_json_string(choice.get("text"))
}

fn value_has_output_payload(value: &Value) -> bool {
    if non_empty_json_string(Some(value)) {
        return true;
    }

    if let Some(object) = value.as_object() {
        for key in [
            "content",
            "text",
            "delta",
            "output_text",
            "reasoning_content",
            "reasoning",
            "arguments",
        ] {
            if object
                .get(key)
                .map(value_has_output_payload)
                .unwrap_or(false)
            {
                return true;
            }
        }

        if let Some(tool_calls) = object.get("tool_calls").and_then(|v| v.as_array()) {
            if tool_calls.iter().any(value_has_output_payload) {
                return true;
            }
        }

        if let Some(function) = object.get("function") {
            if function
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
                || value_has_output_payload(function)
            {
                return true;
            }
        }

        if object.get("type").and_then(Value::as_str) == Some("function_call")
            && object
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty())
        {
            return true;
        }

        return false;
    }

    if let Some(array) = value.as_array() {
        return array.iter().any(value_has_output_payload);
    }

    false
}

fn non_empty_json_string(value: Option<&Value>) -> bool {
    value
        .and_then(|v| v.as_str())
        .map(|text| !text.trim().is_empty())
        .unwrap_or(false)
}

fn should_use_streaming_client(headers: &HeaderMap, request_stream_flag: bool) -> bool {
    if request_stream_flag {
        return true;
    }

    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.contains("text/event-stream"))
        .unwrap_or(false)
}

fn is_chat_completions_path(path: &str) -> bool {
    matches!(
        path.split('?').next().unwrap_or(path).trim_end_matches('/'),
        "/chat/completions" | "/v1/chat/completions"
    )
}

fn ensure_stream_usage_option(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let options = object
        .entry("stream_options")
        .or_insert_with(|| serde_json::json!({}));
    if !options.is_object() {
        *options = serde_json::json!({});
    }
    if let Some(options) = options.as_object_mut() {
        options.insert("include_usage".to_string(), Value::Bool(true));
    }
}

fn parse_openai_stream_usage_event(event: &Value) -> Option<OpenAiUsage> {
    if matches!(
        event.get("type").and_then(|v| v.as_str()),
        Some("response.completed" | "response.incomplete" | "response.failed")
    ) {
        return event.get("response").and_then(parse_openai_usage);
    }

    if let Some(usage) = event.get("usage") {
        if !usage.is_null() {
            return parse_openai_usage(event);
        }
    }

    None
}

#[cfg(test)]
fn parse_openai_stream_usage(events: &[Value]) -> Option<OpenAiUsage> {
    // 阶段 1: Codex Responses API — 按 terminal event 显式查找
    for event in events.iter().rev() {
        if matches!(
            event.get("type").and_then(|v| v.as_str()),
            Some("response.completed" | "response.incomplete" | "response.failed")
        ) {
            if let Some(response) = event.get("response") {
                if let Some(usage) = parse_openai_usage(response) {
                    return Some(usage);
                }
            }
        }
    }
    // 阶段 2: OpenAI Chat Completions — 最后一个有 usage 的 chunk
    for event in events.iter().rev() {
        if let Some(usage) = event.get("usage") {
            if !usage.is_null() {
                if let Some(usage) = parse_openai_usage(event) {
                    return Some(usage);
                }
            }
        }
    }
    None
}

fn parse_openai_usage(value: &Value) -> Option<OpenAiUsage> {
    if let Some(response) = value.get("response").filter(|v| v.is_object()) {
        if let Some(mut parsed) = parse_openai_usage(response) {
            if parsed.message_id.is_empty() {
                parsed.message_id = value
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
            }
            return Some(parsed);
        }
    }

    if let Some(data) = value.get("data") {
        if data.is_object() {
            if let Some(parsed) = parse_openai_usage(data) {
                return Some(parsed);
            }
        } else if let Some(text) = data.as_str() {
            if let Ok(data_value) = serde_json::from_str::<Value>(text) {
                if let Some(parsed) = parse_openai_usage(&data_value) {
                    return Some(parsed);
                }
            }
        }
    }

    if let Some(item) = value.get("item").filter(|v| v.is_object()) {
        if let Some(parsed) = parse_openai_usage(item) {
            return Some(parsed);
        }
    }

    let usage = value.get("usage")?;
    let token_details = usage
        .get("prompt_tokens_details")
        .or_else(|| usage.get("input_tokens_details"));
    // DeepSeek 等 OpenAI-compatible 服务把缓存细分放在 usage 顶层；
    // 标准 OpenAI/Responses 则通常放在 prompt/input token details 中。
    // 顶层字段更直接，存在时优先使用。
    let cached_tokens = usage
        .get("prompt_cache_hit_tokens")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            token_details
                .and_then(|details| details.get("cached_tokens"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    let cache_miss_tokens = usage
        .get("prompt_cache_miss_tokens")
        .and_then(|v| v.as_u64());
    let cache_create_tokens = usage
        .get("cache_write_input_tokens")
        .or_else(|| usage.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_u64())
        .or_else(|| {
            token_details
                .and_then(|details| {
                    details
                        .get("cache_write_tokens")
                        .or_else(|| {
                            details
                                .get("cache_creation")
                                .and_then(|cc| cc.get("cache_creation_input_tokens"))
                        })
                })
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);
    let reasoning_tokens = usage
        .get("output_tokens_details")
        .or_else(|| usage.get("completion_tokens_details"))
        .and_then(|details| details.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let raw_input = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let input = cache_miss_tokens.unwrap_or_else(|| raw_input.saturating_sub(cached_tokens));
    if input == 0
        && output == 0
        && cached_tokens == 0
        && cache_create_tokens == 0
        && reasoning_tokens == 0
    {
        return None;
    }
    Some(OpenAiUsage {
        message_id: value
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        model: value
            .get("model")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cached_tokens,
        cache_create_tokens,
        reasoning_tokens,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_completion_usage() {
        let value = serde_json::json!({
            "id": "chatcmpl_1",
            "model": "gpt-5.1",
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 50,
                "prompt_tokens_details": { "cached_tokens": 20 }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.message_id, "chatcmpl_1");
        assert_eq!(usage.input_tokens, 80);
        assert_eq!(usage.cache_read_tokens, 20);
        assert_eq!(usage.cache_create_tokens, 0);
        assert_eq!(usage.output_tokens, 50);
    }

    #[test]
    fn parses_deepseek_top_level_cache_usage() {
        let value = serde_json::json!({
            "id": "chatcmpl_deepseek",
            "model": "deepseek-reasoner",
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 120,
                "prompt_cache_hit_tokens": 700,
                "prompt_cache_miss_tokens": 300,
                "prompt_tokens_details": { "cached_tokens": 650 },
                "output_tokens_details": { "reasoning_tokens": 80 }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.input_tokens, 300);
        assert_eq!(usage.cache_read_tokens, 700);
        assert_eq!(usage.output_tokens, 120);
        assert_eq!(usage.reasoning_tokens, 80);
    }

    #[test]
    fn parses_chat_completion_reasoning_and_responses_incomplete_events() {
        let chat = serde_json::json!({
            "id": "chatcmpl_reason",
            "model": "gpt-5.4",
            "usage": {
                "prompt_tokens": 200,
                "completion_tokens": 90,
                "prompt_tokens_details": { "cached_tokens": 50 },
                "completion_tokens_details": { "reasoning_tokens": 40 },
                "cache_write_input_tokens": 25
            }
        });
        let parsed = parse_openai_usage(&chat).unwrap();
        assert_eq!(parsed.input_tokens, 150);
        assert_eq!(parsed.cache_read_tokens, 50);
        assert_eq!(parsed.cache_create_tokens, 25);
        assert_eq!(parsed.output_tokens, 90);
        assert_eq!(parsed.reasoning_tokens, 40);

        let incomplete = serde_json::json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_inc",
                "model": "gpt-5.4-codex",
                "usage": {
                    "input_tokens": 500,
                    "output_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 200 },
                    "output_tokens_details": { "reasoning_tokens": 60 }
                }
            }
        });
        let inc_usage = parse_openai_stream_usage_event(&incomplete).unwrap();
        assert_eq!(inc_usage.message_id, "resp_inc");
        assert_eq!(inc_usage.input_tokens, 300);
        assert_eq!(inc_usage.cache_read_tokens, 200);
        assert_eq!(inc_usage.output_tokens, 100);
        assert_eq!(inc_usage.reasoning_tokens, 60);

        assert!(first_token_candidate(&serde_json::json!({
            "type": "response.reasoning_summary_text.delta",
            "delta": "Thinking..."
        })));
    }

    #[test]
    fn empty_or_zero_openai_usage_is_not_accounted_as_valid_usage() {
        for usage in [
            serde_json::json!({}),
            serde_json::json!({
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "total_tokens": 0
            }),
        ] {
            let value = serde_json::json!({
                "id": "chatcmpl_empty",
                "model": "deepseek-reasoner",
                "usage": usage
            });
            assert!(parse_openai_usage(&value).is_none());
        }
    }

    #[test]
    fn parses_chat_completion_with_cache_creation() {
        let value = serde_json::json!({
            "id": "chatcmpl_2",
            "model": "qwen-plus",
            "usage": {
                "prompt_tokens": 3019,
                "completion_tokens": 104,
                "total_tokens": 3123,
                "prompt_tokens_details": {
                    "cached_tokens": 2048,
                    "cache_creation": {
                        "cache_creation_input_tokens": 500,
                        "cache_type": "ephemeral"
                    }
                }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.message_id, "chatcmpl_2");
        assert_eq!(usage.input_tokens, 971); // 3019 - 2048
        assert_eq!(usage.cache_read_tokens, 2048);
        assert_eq!(usage.cache_create_tokens, 500);
        assert_eq!(usage.output_tokens, 104);
    }

    #[test]
    fn parses_responses_usage() {
        let value = serde_json::json!({
            "id": "resp_1",
            "model": "gpt-5.1",
            "usage": {
                "input_tokens": 200,
                "output_tokens": 75,
                "input_tokens_details": { "cached_tokens": 30 }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.input_tokens, 170);
        assert_eq!(usage.cache_read_tokens, 30);
        assert_eq!(usage.cache_create_tokens, 0);
        assert_eq!(usage.output_tokens, 75);
    }

    #[test]
    fn parses_nested_responses_usage() {
        let value = serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_nested",
                "model": "gpt-5.4",
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 40,
                    "input_tokens_details": { "cached_tokens": 20 }
                }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.message_id, "resp_nested");
        assert_eq!(usage.model, "gpt-5.4");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.cache_read_tokens, 20);
        assert_eq!(usage.cache_create_tokens, 0);
        assert_eq!(usage.output_tokens, 40);
    }

    #[test]
    fn parses_websocket_data_enveloped_usage() {
        let value = serde_json::json!({
            "type": "event",
            "data": {
                "type": "response.completed",
                "response": {
                    "id": "resp_ws",
                    "model": "gpt-5.4",
                    "usage": {
                        "input_tokens": 10,
                        "output_tokens": 5
                    }
                }
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.message_id, "resp_ws");
        assert_eq!(usage.model, "gpt-5.4");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
    }

    // ========================================================================
    // parse_openai_stream_usage 两阶段搜索测试
    // ========================================================================

    #[test]
    fn stream_codex_responses_api() {
        // Codex Responses API: response.completed 事件包含 usage
        let events = vec![
            serde_json::json!({
                "type": "response.created",
                "response": { "id": "resp_1" }
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": { "type": "message", "role": "assistant" }
            }),
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "model": "gpt-5.4",
                    "usage": {
                        "input_tokens": 15054,
                        "output_tokens": 5504,
                        "input_tokens_details": { "cached_tokens": 1200 }
                    }
                }
            }),
        ];
        let usage = parse_openai_stream_usage(&events).unwrap();
        assert_eq!(usage.message_id, "resp_1");
        assert_eq!(usage.model, "gpt-5.4");
        assert_eq!(usage.input_tokens, 13854); // 15054 - 1200
        assert_eq!(usage.output_tokens, 5504);
        assert_eq!(usage.cache_read_tokens, 1200);
    }

    #[test]
    fn stream_openai_chat_completions() {
        // OpenAI Chat Completions: 最后一个 chunk 包含 usage
        let events = vec![
            serde_json::json!({
                "id": "chatcmpl-123",
                "model": "gpt-4o",
                "choices": [{"delta": {"content": "Hello"}}]
            }),
            serde_json::json!({
                "id": "chatcmpl-123",
                "model": "gpt-4o",
                "choices": [{"delta": {}}],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 50,
                    "prompt_tokens_details": { "cached_tokens": 20 }
                }
            }),
        ];
        let usage = parse_openai_stream_usage(&events).unwrap();
        assert_eq!(usage.message_id, "chatcmpl-123");
        assert_eq!(usage.model, "gpt-4o");
        assert_eq!(usage.input_tokens, 80); // 100 - 20
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.cache_read_tokens, 20);
    }

    #[test]
    fn stream_usage_event_parser_ignores_delta_noise() {
        let delta = serde_json::json!({
            "type": "response.output_text.delta",
            "delta": "hello"
        });
        assert!(parse_openai_stream_usage_event(&delta).is_none());

        let completed = serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_event",
                "model": "gpt-5.4",
                "usage": {
                    "input_tokens": 20,
                    "output_tokens": 7
                }
            }
        });
        let usage = parse_openai_stream_usage_event(&completed).unwrap();
        assert_eq!(usage.message_id, "resp_event");
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 7);
    }

    #[test]
    fn first_token_candidate_ignores_role_only_chat_chunk() {
        let role_only = serde_json::json!({
            "id": "chatcmpl-role",
            "choices": [{
                "delta": {
                    "role": "assistant"
                }
            }]
        });

        assert!(!first_token_candidate(&role_only));
    }

    #[test]
    fn first_token_candidate_accepts_chat_content_delta() {
        let content = serde_json::json!({
            "id": "chatcmpl-content",
            "choices": [{
                "delta": {
                    "content": "Hello"
                }
            }]
        });

        assert!(first_token_candidate(&content));
    }

    #[test]
    fn first_token_candidate_accepts_reasoning_and_tool_call_deltas() {
        let reasoning = serde_json::json!({
            "id": "chatcmpl-reasoning",
            "choices": [{
                "delta": {
                    "reasoning_content": "Thinking"
                }
            }]
        });
        let tool_call = serde_json::json!({
            "id": "chatcmpl-tool",
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "function": {
                            "arguments": "{\"city\":\"beijing\"}"
                        }
                    }]
                }
            }]
        });

        assert!(first_token_candidate(&reasoning));
        assert!(first_token_candidate(&tool_call));
    }

    #[test]
    fn first_token_candidate_accepts_tool_name_before_arguments() {
        let chat_tool_name = serde_json::json!({
            "choices": [{
                "delta": {
                    "tool_calls": [{
                        "function": {
                            "name": "get_weather",
                            "arguments": ""
                        }
                    }]
                }
            }]
        });
        let response_tool_name = serde_json::json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "name": "get_weather",
                "arguments": ""
            }
        });

        assert!(first_token_candidate(&chat_tool_name));
        assert!(first_token_candidate(&response_tool_name));
    }

    #[test]
    fn stream_response_completed_not_last() {
        // response.completed 不是最后一个事件（后面有其他事件）
        let events = vec![
            serde_json::json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_2",
                    "model": "o3",
                    "usage": {
                        "input_tokens": 200,
                        "output_tokens": 100
                    }
                }
            }),
            serde_json::json!({
                "type": "response.exhausted",
                "reason": "max_tokens"
            }),
        ];
        let usage = parse_openai_stream_usage(&events).unwrap();
        assert_eq!(usage.message_id, "resp_2");
        assert_eq!(usage.model, "o3");
        assert_eq!(usage.input_tokens, 200);
        assert_eq!(usage.output_tokens, 100);
    }

    #[test]
    fn stream_no_usage_events() {
        // 没有 usage 信息的事件
        let events = vec![
            serde_json::json!({
                "type": "response.created",
                "response": { "id": "resp_3" }
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": { "type": "message" }
            }),
        ];
        assert!(parse_openai_stream_usage(&events).is_none());
    }

    #[test]
    fn stream_empty_events() {
        let events: Vec<Value> = vec![];
        assert!(parse_openai_stream_usage(&events).is_none());
    }

    #[test]
    fn stream_ignores_null_usage_chunks() {
        // 中间 chunk 的 "usage": null 不应被解析为有效 usage
        let events = vec![
            serde_json::json!({
                "id": "chatcmpl-null",
                "model": "qwen-plus",
                "choices": [{"delta": {"content": "hello"}}],
                "usage": null
            }),
            serde_json::json!({
                "id": "chatcmpl-null",
                "model": "qwen-plus",
                "choices": [],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "total_tokens": 120,
                    "prompt_tokens_details": { "cached_tokens": 0 }
                }
            }),
        ];
        let usage = parse_openai_stream_usage(&events).unwrap();
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
    }

    #[test]
    fn stream_all_null_usage_returns_none() {
        // 所有 chunk 的 usage 都是 null，不应产生记录
        let events = vec![
            serde_json::json!({
                "id": "chatcmpl-all-null",
                "model": "qwen-plus",
                "choices": [{"delta": {"content": "hi"}}],
                "usage": null
            }),
            serde_json::json!({
                "id": "chatcmpl-all-null",
                "model": "qwen-plus",
                "choices": [],
                "usage": null
            }),
        ];
        assert!(parse_openai_stream_usage(&events).is_none());
    }

    #[test]
    fn parses_response_api_with_reasoning_tokens() {
        // Response API 非流式响应，包含 output_tokens_details.reasoning_tokens
        let value = serde_json::json!({
            "id": "c9f9c06b-032d-4525-a422-ac8ab5eccxxx",
            "model": "qwen3.6-plus",
            "object": "response",
            "status": "completed",
            "usage": {
                "input_tokens": 55,
                "input_tokens_details": { "cached_tokens": 10 },
                "output_tokens": 43,
                "output_tokens_details": { "reasoning_tokens": 15 },
                "total_tokens": 98
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.message_id, "c9f9c06b-032d-4525-a422-ac8ab5eccxxx");
        assert_eq!(usage.model, "qwen3.6-plus");
        assert_eq!(usage.input_tokens, 45); // 55 - 10
        assert_eq!(usage.output_tokens, 43);
        assert_eq!(usage.cache_read_tokens, 10);
        assert_eq!(usage.cache_create_tokens, 0);
        assert_eq!(usage.reasoning_tokens, 15);
    }

    #[test]
    fn parses_response_api_without_output_tokens_details() {
        // Response API 无 output_tokens_details 时 reasoning_tokens 默认为 0
        let value = serde_json::json!({
            "id": "resp_no_details",
            "model": "gpt-4o",
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": { "cached_tokens": 20 },
                "output_tokens": 50
            }
        });
        let usage = parse_openai_usage(&value).unwrap();
        assert_eq!(usage.input_tokens, 80);
        assert_eq!(usage.output_tokens, 50);
        assert_eq!(usage.reasoning_tokens, 0);
    }

    #[test]
    fn stream_response_completed_with_reasoning_tokens() {
        // 流式 response.completed 事件包含 reasoning_tokens
        let events = vec![serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_reasoning",
                "model": "qwen3.6-plus",
                "usage": {
                    "input_tokens": 200,
                    "output_tokens": 100,
                    "input_tokens_details": { "cached_tokens": 50 },
                    "output_tokens_details": { "reasoning_tokens": 30 }
                }
            }
        })];
        let usage = parse_openai_stream_usage(&events).unwrap();
        assert_eq!(usage.message_id, "resp_reasoning");
        assert_eq!(usage.input_tokens, 150); // 200 - 50
        assert_eq!(usage.output_tokens, 100);
        assert_eq!(usage.cache_read_tokens, 50);
        assert_eq!(usage.reasoning_tokens, 30);
    }

    #[test]
    fn avoids_duplicate_v1_prefix_without_rewriting_other_paths() {
        assert_eq!(
            openai_endpoint_url("https://api.openai.com/v1", "/v1/responses"),
            "https://api.openai.com/v1/responses"
        );
        assert_eq!(
            openai_endpoint_url("https://api.example.com/api/v1", "/v1/responses?mode=fast"),
            "https://api.example.com/api/v1/responses?mode=fast"
        );
        assert_eq!(
            openai_endpoint_url("https://api.example.com/v2", "/v1/responses"),
            "https://api.example.com/v2/v1/responses"
        );
        assert_eq!(
            openai_endpoint_url("https://api.example.com/v1", "/v1beta/responses"),
            "https://api.example.com/v1/v1beta/responses"
        );
        assert_eq!(
            openai_endpoint_url("https://chatgpt.com/backend-api/codex", "/v1/responses"),
            "https://chatgpt.com/backend-api/codex/v1/responses"
        );
        assert_eq!(
            openai_endpoint_url(
                "https://chatgpt.com/backend-api/codex",
                "/responses/compact"
            ),
            "https://chatgpt.com/backend-api/codex/responses/compact"
        );
        assert_eq!(
            openai_endpoint_url("https://chatgpt.com/backend-api/codex", "/api/codex/apps"),
            "https://chatgpt.com/backend-api/codex/api/codex/apps"
        );
        assert_eq!(
            openai_endpoint_url(
                "https://chatgpt.com/backend-api/codex",
                "/connectors/directory/list?external_logos=true"
            ),
            "https://chatgpt.com/backend-api/codex/connectors/directory/list?external_logos=true"
        );
    }

    #[test]
    fn prefers_streaming_client_for_accept_event_stream() {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, "text/event-stream".parse().unwrap());
        assert!(should_use_streaming_client(&headers, false));
    }

    #[test]
    fn does_not_require_streaming_client_for_plain_json_request() {
        let headers = HeaderMap::new();
        assert!(!should_use_streaming_client(&headers, false));
    }

    #[test]
    fn stream_usage_option_is_enabled_for_chat_completions() {
        let mut value = serde_json::json!({
            "model": "gpt-4o",
            "stream": true,
            "stream_options": { "foo": "bar" }
        });
        assert!(is_chat_completions_path("/v1/chat/completions?x=1"));
        ensure_stream_usage_option(&mut value);
        assert_eq!(value["stream_options"]["include_usage"], true);
        assert_eq!(value["stream_options"]["foo"], "bar");
    }

    #[test]
    fn stream_usage_option_does_not_match_responses() {
        assert!(!is_chat_completions_path("/v1/responses"));
    }

    #[test]
    fn passthrough_headers_keep_authorization() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer test-token".parse().unwrap());
        let request = reqwest::Client::new().get("https://example.com");
        let request = apply_passthrough_headers(request, &headers)
            .build()
            .unwrap();
        assert_eq!(
            request
                .headers()
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer test-token")
        );
    }

    #[test]
    fn collect_passthrough_response_headers_keeps_upstream_metadata() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert("x-request-id", "req_123".parse().unwrap());
        headers.insert("retry-after", "60".parse().unwrap());
        headers.insert(reqwest::header::CONNECTION, "keep-alive".parse().unwrap());
        headers.insert(reqwest::header::CONTENT_LENGTH, "42".parse().unwrap());

        let collected = collect_passthrough_response_headers(&headers);

        assert!(collected
            .iter()
            .any(|(name, value)| name == "content-type" && value == "application/json"));
        assert!(collected
            .iter()
            .any(|(name, value)| name == "x-request-id" && value == "req_123"));
        assert!(collected
            .iter()
            .any(|(name, value)| name == "retry-after" && value == "60"));
        assert!(!collected.iter().any(|(name, _)| name == "connection"));
        assert!(!collected.iter().any(|(name, _)| name == "content-length"));
    }

    #[test]
    fn fallback_message_ids_are_unique_without_usage_ids() {
        let first = next_openai_fallback_message_id(1_700_000_000_100i64);
        let second = next_openai_fallback_message_id(1_700_000_000_100i64);

        assert_ne!(first, second);
        assert!(first.starts_with("codex_1700000000100_"));
        assert!(second.starts_with("codex_1700000000100_"));
    }
}
fn next_openai_fallback_message_id(now: i64) -> String {
    format!(
        "codex_{}_{}",
        now,
        OPENAI_FALLBACK_MESSAGE_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}
