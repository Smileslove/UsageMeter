//! 会话元数据模块
//!
//! 从 JSONL 文件提取会话元数据和本地请求事实，包括：
//! - 工作目录（cwd）
//! - 会话主题（首条用户消息）
//! - 最后提示（最后一条用户消息）
//! - 自定义会话名称（slug/customTitle）
//! - 去重后的 assistant request 统计

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// 从 transcript 文件路径解析来源 WSL 发行版名。
///
/// WSL 文件经 UNC 路径 `\\wsl$\<distro>\...` 或 `\\wsl.localhost\<distro>\...`
/// 被 Windows 侧扫描，distro 名是 UNC 的第一段。非 WSL 路径返回 None。
/// 纯字符串解析，跨平台可用（含测试）。
pub fn wsl_distro_from_path(file_path: &str) -> Option<String> {
    let normalized = file_path.replace('/', "\\");
    let rest = strip_ascii_case_insensitive_prefix(&normalized, r"\\wsl$\")
        .or_else(|| strip_ascii_case_insensitive_prefix(&normalized, r"\\wsl.localhost\"))?;
    let distro = rest.split('\\').next().unwrap_or("").trim();
    if distro.is_empty() {
        None
    } else {
        Some(distro.to_string())
    }
}

fn strip_ascii_case_insensitive_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        .and_then(|_| value.get(prefix.len()..))
}

/// Reasonix telemetry v2 按内部调用来源累计的用量。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionUsageSourceMeta {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cache_hit_tokens: u64,
    #[serde(default)]
    pub cache_miss_tokens: u64,
    #[serde(default)]
    pub request_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_currency: Option<String>,
    #[serde(default)]
    pub estimated: bool,
}

/// 从 JSONL 文件提取的会话元数据
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    /// 会话 ID（从文件路径派生）
    pub session_id: String,
    /// 客户端工具标识，如 claude_code / codex / opencode
    #[serde(default)]
    pub tool: String,
    /// 工作目录（从 JSONL cwd 字段提取）
    pub cwd: Option<String>,
    /// 规范项目路径；Git 工作树指向主工作区，原始 cwd 保持不变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_path: Option<String>,
    /// 项目名称（Git 归属解析后为主工作区名称，其他来源从 cwd 提取）
    pub project_name: Option<String>,
    /// 会话主题（首条用户消息，截断至 50 字符）
    pub topic: Option<String>,
    /// 最后用户提示（最后一条用户消息，截断至 100 字符）
    pub last_prompt: Option<String>,
    /// 自定义会话名称（来自 slug 或 customTitle）
    pub session_name: Option<String>,
    /// 会话作用域（Reasonix v2 BranchMeta.scope："project" | "global"）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// 文件路径
    pub file_path: String,
    /// 文件大小（字节）
    pub file_size: u64,
    /// 最后修改时间（Unix 时间戳）
    pub last_modified: i64,
    // === 从 JSONL 提取的统计信息 ===
    /// 总输入 Token（从 JSONL usage 字段提取）
    #[serde(default)]
    pub total_input_tokens: u64,
    /// 总输出 Token
    #[serde(default)]
    pub total_output_tokens: u64,
    /// 总缓存创建 Token
    #[serde(default)]
    pub total_cache_create_tokens: u64,
    /// 总缓存读取 Token
    #[serde(default)]
    pub total_cache_read_tokens: u64,
    /// 模型列表
    #[serde(default)]
    pub models: Vec<String>,
    /// 请求数量（去重后的 assistant message.id 数）
    #[serde(default)]
    pub message_count: u64,
    /// 开始时间（Unix timestamp）
    #[serde(default)]
    pub start_time: i64,
    /// 结束时间（Unix timestamp）
    #[serde(default)]
    pub end_time: i64,
    /// 数据来源
    #[serde(default)]
    pub source: String,
    /// 该会话中所有消息的 ID 列表（用于关联代理数据库记录）
    #[serde(default, skip_serializing)]
    pub message_ids: Vec<String>,
    /// 本地来源明确提供的精确 USD 费用，优先于按模型价格估算的费用。
    /// 非 USD 原币种费用必须保存在 explicit_cost/session_currency 中，不能直接写入此字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_estimated_cost: Option<f64>,
    /// 会话累计推理 Token；它是 total_output_tokens 的细分项，不参与总 Token 相加。
    #[serde(default)]
    pub total_reasoning_tokens: u64,
    /// 会话累计耗时（Reasonix telemetry elapsedMs）。
    #[serde(default)]
    pub total_elapsed_ms: u64,
    /// 本地 telemetry 提供的原币种费用。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_cost: Option<f64>,
    /// explicit_cost 对应的 ISO 4217 币种代码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_cost_currency: Option<String>,
    /// Reasonix telemetry v2 的内部来源累计，仅用于诊断与后续精细聚合。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub usage_sources: BTreeMap<String, SessionUsageSourceMeta>,
    /// 本地来源标记该会话用量为估算值（Reasonix telemetry `estimated`）。
    /// 估算数据来自请求中断/失败时的推算，不应与 API 返回的真实用量混淆。
    /// 注：ReasonX 本地扫描链路已移除（v27），当前无生产者写入 true；字段保留
    /// 以支持其它工具未来提供估算标记，聚合层已消费（MergedRequestFact.estimated）。
    #[serde(default)]
    pub estimated: bool,
}

/// Non-secret request-time provider identity. Scope isolates distinct session roots.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalProviderEvidence {
    pub scope: String,
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_started_at_ms: Option<i64>,
}

impl LocalProviderEvidence {
    pub fn scoped_tool(&self) -> String {
        format!("deepseek_harness::{}::{}", self.scope, self.provider_id)
    }
}

/// 本地 transcript 中抽取出的单条请求事实
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LocalRequestRecord {
    /// Local attribution evidence; never exported as a frontend or sync payload.
    #[serde(skip)]
    pub provider_evidence: Option<LocalProviderEvidence>,
    /// 所属会话 ID
    pub session_id: String,
    /// 客户端工具标识
    #[serde(default)]
    pub tool: String,
    /// 请求时间（Unix 时间戳，秒）
    pub timestamp: i64,
    /// assistant message.id
    pub message_id: String,
    /// 输入 Token（不含缓存）
    #[serde(default)]
    pub input_tokens: u64,
    /// 输出 Token（含 reasoning，与代理路径的 output_tokens 语义对齐）
    #[serde(default)]
    pub output_tokens: u64,
    /// 推理 Token（output_tokens 的细分项，仅供展示；不参与 total_tokens 计算）
    #[serde(default)]
    pub reasoning_tokens: u64,
    /// 缓存创建 Token
    #[serde(default)]
    pub cache_create_tokens: u64,
    /// 缓存读取 Token
    #[serde(default)]
    pub cache_read_tokens: u64,
    /// 总 Token = input + cache_create + cache_read + output
    #[serde(default)]
    pub total_tokens: u64,
    /// 该事实代表的请求数权重。逐请求来源通常为 1；会话/模型汇总可为 0 或大于 1。
    #[serde(default = "default_request_count")]
    pub request_count: u64,
    /// 使用模型
    #[serde(default)]
    pub model: String,
    /// 是否来自子代理 transcript
    #[serde(default)]
    pub is_subagent: bool,
    /// 全局请求键（持久化在 local_request_facts.request_key）；
    /// scanner 直接解析文件时不填，由 local_usage 层加载并填充。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_key: Option<String>,
    /// 本地来源显式提供的费用。为 None 时由统一层按定价配置估算。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explicit_estimated_cost: Option<f64>,
    /// 来源文件当前是否仍存在；scanner 不填，由 local_usage 层加载并填充。
    /// None 视为"未知/仍存在"。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_file_present: Option<bool>,
    /// 单次请求耗时（毫秒）：Codex 单请求 turn 取 `task_complete.duration_ms`，
    /// 其余本地日志取输入/回复时间戳差值估算。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 首字延迟（毫秒）：仅在本地日志明确记录（如 Codex `task_complete.time_to_first_token_ms`）时填充。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    /// 输出速率（tokens/s）：有 `ttft_ms` 时为解码速率，否则为基于 `duration_ms` 的速率下限估算。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens_per_second: Option<f64>,
}

fn default_request_count() -> u64 {
    1
}

/// 会话文件信息（用于扫描）
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct SessionFile {
    /// 会话 ID（唯一标识符）
    pub session_id: String,
    /// 客户端工具标识
    pub tool: String,
    /// 项目路径名（如 "-Users-xxx-ProjectA"）
    pub project_path: String,
    /// 主 transcript 文件路径（优先顶层会话文件）
    pub file_path: String,
    /// 该会话归属的所有 transcript 路径（含子代理）
    pub transcript_paths: Vec<String>,
    /// 所有 transcript 文件总大小（字节）
    pub file_size: u64,
    /// 所有 transcript 的最新修改时间（Unix 时间戳）
    pub last_modified: i64,
    /// 内容指纹，用于增量缓存判定
    pub fingerprint: u64,
}

#[cfg(test)]
mod tests {
    use super::wsl_distro_from_path;

    #[test]
    fn parses_wsl_unc_paths() {
        assert_eq!(
            wsl_distro_from_path(r"\\wsl$\Ubuntu\home\alice\.claude\projects\p\s.jsonl"),
            Some("Ubuntu".to_string()),
        );
        assert_eq!(
            wsl_distro_from_path(r"\\wsl.localhost\Debian-11\home\bob\.codex\sessions\r.jsonl"),
            Some("Debian-11".to_string()),
        );
        // forward-slash variant normalizes
        assert_eq!(
            wsl_distro_from_path("//wsl$/Ubuntu/home/alice/.claude"),
            Some("Ubuntu".to_string()),
        );
        // UNC server names are case-insensitive on Windows.
        assert_eq!(
            wsl_distro_from_path(r"\\WSL$\Ubuntu\home\alice\.claude"),
            Some("Ubuntu".to_string()),
        );
        assert_eq!(
            wsl_distro_from_path(r"\\Wsl.LocalHost\Debian\home\bob\.codex"),
            Some("Debian".to_string()),
        );
    }

    #[test]
    fn rejects_non_wsl_paths() {
        assert_eq!(
            wsl_distro_from_path(r"C:\Users\alice\.claude\projects\p\s.jsonl"),
            None,
        );
        assert_eq!(
            wsl_distro_from_path("/home/alice/.claude/projects/p/s.jsonl"),
            None
        );
        assert_eq!(wsl_distro_from_path(r"\\server\share\path"), None);
        assert_eq!(wsl_distro_from_path(r"\\wsl$\"), None);
    }
}
