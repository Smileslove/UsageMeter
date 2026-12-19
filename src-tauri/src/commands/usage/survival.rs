//! 限额生存层 —— 本地事实派生信号
//!
//! 仅基于本地统一事实计算「会话锚定 5h 块 / 燃烧速率 / 历史基线」三类信号，
//! 不发任何网络请求、不依赖来源归因。真实配额(T1)由前端用 `subscriptionQuota`
//! 叠加，余额型(Balance)留待后续阶段。
//!
//! 设计依据：`doc/限额生存层详细设计.md`。

use serde::Serialize;

use crate::unified_usage::MergedRequestFact;

/// 5 小时块长度（秒）。与 Claude/Codex 真实会话窗口一致。
const BLOCK_SECONDS: i64 = 5 * 3600;
/// 燃烧速率取样窗口（秒），默认最近 90 分钟。
const BURN_SAMPLE_SECONDS: i64 = 90 * 60;
/// 连续请求间隔超过 15 分钟视为空闲段，不计入活跃编码时长。
const IDLE_GAP_SECONDS: i64 = 15 * 60;
/// 单个活跃片段的最小有效时长（秒），避免瞬时单条请求导致除零。
const MIN_SEGMENT_ACTIVE_SECONDS: i64 = 60;
/// 距离当前时间 5 分钟内仍有请求时，将尾部延伸至 now（仍在活跃编码中）。
const ACTIVE_TAIL_GRACE_SECONDS: i64 = 5 * 60;
/// 计算小时速率时的最小有效分母（5 分钟），抑制冷启动短突发导致的极值抖动。
const MIN_BURN_DENOMINATOR_SECONDS: i64 = 5 * 60;
/// 基线回看窗口（秒），最近 7 天。
const BASELINE_LOOKBACK_SECONDS: i64 = 7 * 24 * 3600;
/// 基线最少需要的「活跃小时」数，不足则不产出基线。
const BASELINE_MIN_ACTIVE_HOURS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

/// 本地信号的可用档位（T1/T2 由上层决定，这里只反映本地能算出什么）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SurvivalSourceKind {
    /// 有足够历史，可给出相对基线信号。
    Baseline,
    /// 样本不足。
    None,
}

/// 会话锚定的当前 5h 块。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AnchoredBlock {
    pub start_epoch: i64,
    pub resets_at_epoch: i64,
    pub used_tokens: u64,
    pub used_requests: u64,
    pub elapsed_seconds: i64,
    pub remaining_seconds: i64,
    /// 按当前 burn 外推到块结束时的预计用量（token）。
    pub projected_end_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BurnRate {
    pub tokens_per_hour: f64,
    pub requests_per_hour: f64,
    /// 按活跃编码时长折算的每小时估算费用（USD/h）。
    pub cost_per_hour: f64,
    pub sample_seconds: i64,
    /// 剔除 >15m 空闲间隔后的实际活跃编码时长（秒）。
    pub active_seconds: i64,
    /// 样本跨度内被剔除的空闲时长（秒）。
    pub idle_seconds: i64,
    /// 最近 15 分钟内是否存在活动（false 表示当前已暂停/空闲）。
    pub is_active: bool,
    pub sample_requests: u64,
    pub confidence: Confidence,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Baseline {
    /// 近 7 天「活跃小时」平均 token 速率。
    pub avg_tokens_per_hour: f64,
    /// 当前 burn 相对活跃均速的倍数（如 1.8 表示比平时快 80%）。
    pub relative_to_baseline: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitSurvivalSnapshot {
    pub generated_at_epoch: i64,
    pub source_kind: SurvivalSourceKind,
    pub block: Option<AnchoredBlock>,
    pub burn: BurnRate,
    pub baseline: Option<Baseline>,
}

/// 装配本地生存快照。`facts` 需按 `timestamp_sec` 升序，`now_epoch` 为秒。
pub fn build_limit_survival(facts: &[MergedRequestFact], now_epoch: i64) -> LimitSurvivalSnapshot {
    let primary_facts: Vec<MergedRequestFact> = facts
        .iter()
        .filter(|fact| fact.is_accounting_primary())
        .cloned()
        .collect();
    let burn = compute_burn_rate(&primary_facts, now_epoch);
    let baseline = compute_baseline(&primary_facts, now_epoch, burn.tokens_per_hour);
    let block = compute_current_block(&primary_facts, now_epoch, burn.tokens_per_hour);

    let source_kind = if baseline.is_some() {
        SurvivalSourceKind::Baseline
    } else {
        SurvivalSourceKind::None
    };

    LimitSurvivalSnapshot {
        generated_at_epoch: now_epoch,
        source_kind,
        block,
        burn,
        baseline,
    }
}

/// 计算当前活跃的会话锚定 5h 块。
///
/// 规则（与 ccusage 一致）：从最早事实起，遇到「距块起点 ≥ 5h」或「距上一条
/// ≥ 5h 的空档」即开启新块；最后一个块若已越过 start+5h，则视为空闲（返回 None）。
fn compute_current_block(
    facts: &[MergedRequestFact],
    now_epoch: i64,
    tokens_per_hour: f64,
) -> Option<AnchoredBlock> {
    let first = facts.first()?;
    let mut block_start = first.timestamp_sec;
    let mut block_start_index = 0usize;
    let mut prev = first.timestamp_sec;

    for (index, fact) in facts.iter().enumerate().skip(1) {
        let ts = fact.timestamp_sec.max(prev);
        if ts - block_start >= BLOCK_SECONDS || ts - prev >= BLOCK_SECONDS {
            block_start = ts;
            block_start_index = index;
        }
        prev = ts;
    }

    let resets_at_epoch = block_start + BLOCK_SECONDS;
    // 当前块已过期（用户已空闲 ≥ 5h）→ 无活跃块。
    if now_epoch >= resets_at_epoch {
        return None;
    }

    let mut used_tokens: u64 = 0;
    let mut used_requests: u64 = 0;
    for fact in facts.iter().skip(block_start_index) {
        used_tokens = used_tokens.saturating_add(fact.total_tokens);
        used_requests = used_requests.saturating_add(1);
    }

    let elapsed_seconds = (now_epoch - block_start).max(0);
    let remaining_seconds = (resets_at_epoch - now_epoch).max(0);
    let projected_added = (tokens_per_hour * (remaining_seconds as f64 / 3600.0)).max(0.0) as u64;
    let projected_end_tokens = used_tokens.saturating_add(projected_added);

    Some(AnchoredBlock {
        start_epoch: block_start,
        resets_at_epoch,
        used_tokens,
        used_requests,
        elapsed_seconds,
        remaining_seconds,
        projected_end_tokens,
    })
}

/// 计算燃烧速率（最近 ~90 分钟，剔除 >15m 空闲间隔后按活跃编码时长归一化到每小时）。
fn compute_burn_rate(facts: &[MergedRequestFact], now_epoch: i64) -> BurnRate {
    let cutoff = now_epoch - BURN_SAMPLE_SECONDS;
    let mut sample: Vec<&MergedRequestFact> = facts
        .iter()
        .filter(|f| f.timestamp_sec >= cutoff && f.timestamp_sec <= now_epoch)
        .collect();

    if sample.is_empty() {
        return BurnRate {
            tokens_per_hour: 0.0,
            requests_per_hour: 0.0,
            cost_per_hour: 0.0,
            sample_seconds: 0,
            active_seconds: 0,
            idle_seconds: 0,
            is_active: false,
            sample_requests: 0,
            confidence: Confidence::Low,
        };
    }

    sample.sort_by_key(|f| f.timestamp_sec);

    let first_ts = sample.first().map(|f| f.timestamp_sec).unwrap_or(now_epoch);
    let last_ts = sample.last().map(|f| f.timestamp_sec).unwrap_or(now_epoch);
    let span_seconds = (now_epoch - first_ts).max(1);
    let tail_idle = (now_epoch - last_ts).max(0);
    let is_active = tail_idle <= IDLE_GAP_SECONDS;

    // 将样本按 >15m 空闲间隔切分为多个活跃编程片段，避免午休/开会稀释活跃消耗速率。
    let mut active_seconds: i64 = 0;
    let mut seg_start = first_ts;
    let mut seg_end = first_ts;
    for fact in sample.iter().skip(1) {
        let ts = fact.timestamp_sec;
        if ts - seg_end > IDLE_GAP_SECONDS {
            active_seconds += (seg_end - seg_start).max(MIN_SEGMENT_ACTIVE_SECONDS);
            seg_start = ts;
            seg_end = ts;
        } else {
            seg_end = ts;
        }
    }
    if tail_idle <= ACTIVE_TAIL_GRACE_SECONDS {
        seg_end = now_epoch;
    }
    active_seconds += (seg_end - seg_start).max(MIN_SEGMENT_ACTIVE_SECONDS);
    let active_seconds = active_seconds.min(span_seconds.max(MIN_SEGMENT_ACTIVE_SECONDS));
    let idle_seconds = (span_seconds - active_seconds).max(0);

    // 速率分母至少 5 分钟，避免刚开局几十秒突发导致每小时外推爆炸。
    let effective_seconds = active_seconds.max(MIN_BURN_DENOMINATOR_SECONDS);
    let effective_hours = effective_seconds as f64 / 3600.0;

    let total_tokens: u64 = sample.iter().map(|f| f.total_tokens).sum();
    let total_cost: f64 = sample
        .iter()
        .map(|f| {
            if f.estimated_cost.is_finite() && f.estimated_cost > 0.0 {
                f.estimated_cost
            } else {
                0.0
            }
        })
        .sum();
    let request_count = sample.len() as u64;

    let tokens_per_hour = total_tokens as f64 / effective_hours;
    let requests_per_hour = request_count as f64 / effective_hours;
    let cost_per_hour = total_cost / effective_hours;

    let confidence = if request_count >= 8 && active_seconds >= 1800 {
        Confidence::High
    } else if request_count >= 3 && active_seconds >= 180 {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    BurnRate {
        tokens_per_hour,
        requests_per_hour,
        cost_per_hour,
        sample_seconds: span_seconds,
        active_seconds,
        idle_seconds,
        is_active,
        sample_requests: request_count,
        confidence,
    }
}

/// 计算近 7 天「活跃小时」均速，并给出当前 burn 的相对倍数。
fn compute_baseline(
    facts: &[MergedRequestFact],
    now_epoch: i64,
    current_tokens_per_hour: f64,
) -> Option<Baseline> {
    let cutoff = now_epoch - BASELINE_LOOKBACK_SECONDS;

    // 按「小时桶」累计 token，只统计有活动的小时，避免被大量空闲时间稀释。
    use std::collections::HashMap;
    let mut hour_buckets: HashMap<i64, u64> = HashMap::new();
    for fact in facts.iter().rev() {
        if fact.timestamp_sec < cutoff {
            break;
        }
        let hour_index = fact.timestamp_sec / 3600;
        *hour_buckets.entry(hour_index).or_insert(0) += fact.total_tokens;
    }

    let active_hours: Vec<u64> = hour_buckets.values().copied().filter(|&t| t > 0).collect();
    if active_hours.len() < BASELINE_MIN_ACTIVE_HOURS {
        return None;
    }

    let sum: u64 = active_hours.iter().sum();
    let avg_tokens_per_hour = sum as f64 / active_hours.len() as f64;

    let relative_to_baseline = if avg_tokens_per_hour > 0.0 && current_tokens_per_hour > 0.0 {
        Some(current_tokens_per_hour / avg_tokens_per_hour)
    } else {
        None
    };

    Some(Baseline {
        avg_tokens_per_hour,
        relative_to_baseline,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个最小事实，只填本测试关心的字段。
    fn fact(ts: i64, tokens: u64) -> MergedRequestFact {
        MergedRequestFact {
            canonical_request_key: format!("k{ts}"),
            session_id: "s".into(),
            project_name: None,
            project_path: None,
            api_key_prefix: None,
            request_base_url: None,
            tool: "claude_code".into(),
            timestamp_sec: ts,
            timestamp_ms: ts * 1000,
            model: "claude".into(),
            input_tokens: 0,
            output_tokens: 0,
            cache_create_tokens: 0,
            cache_read_tokens: 0,
            total_tokens: tokens,
            request_count: 1,
            estimated_cost: 0.0,
            estimated: false,
            coverage_origin: crate::unified_usage::CoverageOrigin::LocalOnly,
            status_code: None,
            duration_ms: None,
            output_tokens_per_second: None,
            ttft_ms: None,
            source_label: None,
            attribution_source_id: None,
            attribution_method: crate::unified_usage::AttributionMethod::Unattributed,
            reconciliation: crate::unified_usage::ReconciliationMetadata::default(),
        }
    }

    #[test]
    fn block_anchors_to_first_request_and_counts_usage() {
        let now = 100_000;
        // 块起点在 now-3600（1 小时前），块内两条请求。
        let facts = vec![fact(now - 3600, 1000), fact(now - 600, 500)];
        let block = compute_current_block(&facts, now, 0.0).expect("active block");
        assert_eq!(block.start_epoch, now - 3600);
        assert_eq!(block.resets_at_epoch, now - 3600 + BLOCK_SECONDS);
        assert_eq!(block.used_tokens, 1500);
        assert_eq!(block.used_requests, 2);
        assert_eq!(block.remaining_seconds, BLOCK_SECONDS - 3600);
    }

    #[test]
    fn idle_over_5h_has_no_active_block() {
        let now = 1_000_000;
        // 最后一条在 6 小时前 → 当前块已过期。
        let facts = vec![fact(now - 6 * 3600, 1000)];
        assert!(compute_current_block(&facts, now, 0.0).is_none());
    }

    #[test]
    fn gap_over_5h_starts_new_block() {
        let now = 1_000_000;
        // 旧块在很久以前，新块在 30 分钟前（间隔 > 5h）。
        let facts = vec![
            fact(now - 10 * 3600, 9999),
            fact(now - 1800, 200),
            fact(now - 600, 300),
        ];
        let block = compute_current_block(&facts, now, 0.0).expect("active block");
        assert_eq!(block.start_epoch, now - 1800);
        // 旧块那条 9999 不应计入当前块。
        assert_eq!(block.used_tokens, 500);
        assert_eq!(block.used_requests, 2);
    }

    #[test]
    fn long_session_rolls_into_new_block_after_5h() {
        let now = 1_000_000;
        // 连续活动跨越 5h：t0 与 t0+5h 应分属不同块。
        let t0 = now - 5 * 3600 - 600; // 略早于 5h10m 前
        let facts = vec![
            fact(t0, 100),
            fact(t0 + 3600, 100),
            fact(t0 + BLOCK_SECONDS, 700), // 达到 5h → 新块起点
            fact(now - 60, 50),
        ];
        let block = compute_current_block(&facts, now, 0.0).expect("active block");
        assert_eq!(block.start_epoch, t0 + BLOCK_SECONDS);
        assert_eq!(block.used_tokens, 750);
    }

    #[test]
    fn out_of_order_timestamps_do_not_move_block_backwards() {
        let now = 1_000_000;
        let facts = vec![
            fact(now - 4 * 3600, 100),
            fact(now - 300, 200),
            fact(now - 5 * 3600, 300),
        ];

        let block = compute_current_block(&facts, now, 0.0).expect("active block");
        assert_eq!(block.start_epoch, now - 4 * 3600);
        assert_eq!(block.used_tokens, 600);
        assert_eq!(block.used_requests, 3);
    }

    #[test]
    fn burn_rate_and_confidence() {
        let now = 100_000;
        // 10 条请求均匀分布在最近 60 分钟。
        let mut facts = Vec::new();
        for i in 0..10 {
            facts.push(fact(now - 3600 + i * 360, 600));
        }
        let burn = compute_burn_rate(&facts, now);
        assert_eq!(burn.sample_requests, 10);
        // 6000 tokens / 1h（span ≈ 3600−... 取首条到 now）
        assert!(burn.tokens_per_hour > 0.0);
        assert_eq!(burn.confidence, Confidence::High);
    }

    #[test]
    fn burn_rate_low_confidence_when_sparse() {
        let now = 100_000;
        let facts = vec![fact(now - 120, 500)];
        let burn = compute_burn_rate(&facts, now);
        assert_eq!(burn.sample_requests, 1);
        assert_eq!(burn.confidence, Confidence::Low);
    }

    #[test]
    fn burn_rate_empty_sample() {
        let now = 100_000;
        // 最近一条在 3 小时前，超出 90 分钟取样窗。
        let facts = vec![fact(now - 3 * 3600, 500)];
        let burn = compute_burn_rate(&facts, now);
        assert_eq!(burn.sample_requests, 0);
        assert_eq!(burn.tokens_per_hour, 0.0);
    }

    #[test]
    fn baseline_requires_min_active_hours() {
        let now = 1_000_000;
        // 仅 2 个活跃小时 → 不足以产出基线。
        let facts = vec![fact(now - 4000, 100), fact(now - 8000, 100)];
        assert!(compute_baseline(&facts, now, 100.0).is_none());
    }

    #[test]
    fn baseline_relative_multiple() {
        let now = 1_000_000;
        // 3 个不同小时，每小时各 1000 token → 均速 1000/h。
        let facts = vec![
            fact(now - 3600 * 2, 1000),
            fact(now - 3600 * 4, 1000),
            fact(now - 3600 * 6, 1000),
        ];
        let baseline = compute_baseline(&facts, now, 2000.0).expect("baseline");
        assert_eq!(baseline.avg_tokens_per_hour, 1000.0);
        // 当前 2000/h 相对均速 1000/h = 2.0×
        assert_eq!(baseline.relative_to_baseline, Some(2.0));
    }

    #[test]
    fn build_snapshot_sets_source_kind() {
        let now = 1_000_000;
        let facts = vec![
            fact(now - 3600 * 2, 1000),
            fact(now - 3600 * 4, 1000),
            fact(now - 3600 * 6, 1000),
            fact(now - 600, 500),
        ];
        let snap = build_limit_survival(&facts, now);
        assert_eq!(snap.source_kind, SurvivalSourceKind::Baseline);
        assert!(snap.block.is_some());
    }

    #[test]
    fn burn_rate_excludes_idle_gaps_within_sample_window() {
        let now = 100_000;
        // 段1：80 分钟前到 60 分钟前（20 分钟活跃，消耗 100_000 tokens）
        // 中间空闲 45 分钟（> 15 分钟阈值）
        // 段2：15 分钟前到当前（15 分钟活跃，消耗 75_000 tokens）
        // 总活跃 = 35 分钟 = 2100s，总 token = 175_000 => 精确活跃速率 = 300_000/h
        let facts = vec![
            fact(now - 80 * 60, 25_000),
            fact(now - 75 * 60, 25_000),
            fact(now - 70 * 60, 25_000),
            fact(now - 60 * 60, 25_000),
            fact(now - 15 * 60, 25_000),
            fact(now - 10 * 60, 25_000),
            fact(now - 5 * 60, 15_000),
            fact(now - 60, 10_000),
        ];
        let burn = compute_burn_rate(&facts, now);
        assert_eq!(burn.active_seconds, 35 * 60);
        assert_eq!(burn.idle_seconds, 45 * 60);
        assert!(burn.is_active);
        assert_eq!(burn.confidence, Confidence::High);
        assert!((burn.tokens_per_hour - 300_000.0).abs() < 1.0);
    }

    #[test]
    fn burn_rate_caps_short_burst_denominator_and_tracks_trailing_idle() {
        let now = 100_000;
        // 30 秒内连发 3 条请求：分母按 5 分钟封底，不会外推成 10M/h 极值
        let burst = vec![fact(now - 30, 10_000), fact(now - 20, 10_000), fact(now - 10, 10_000)];
        let burn_burst = compute_burn_rate(&burst, now);
        assert_eq!(burn_burst.confidence, Confidence::Low);
        // 30_000 / (300 / 3600) = 360_000/h（而非 30_000 / (30/3600) = 3_600_000/h）
        assert!((burn_burst.tokens_per_hour - 360_000.0).abs() < 1.0);

        // 停手 30 分钟后：标记 is_active = false，且尾部 30 分钟不计入活跃时长
        let paused = vec![
            fact(now - 50 * 60, 20_000),
            fact(now - 40 * 60, 20_000),
            fact(now - 30 * 60, 20_000),
        ];
        let burn_paused = compute_burn_rate(&paused, now);
        assert!(!burn_paused.is_active);
        assert_eq!(burn_paused.active_seconds, 20 * 60);
        assert_eq!(burn_paused.idle_seconds, 30 * 60);
        assert!((burn_paused.tokens_per_hour - 180_000.0).abs() < 1.0);
    }

    #[test]
    fn burn_rate_computes_active_cost_per_hour() {
        let now = 100_000;
        let mut f1 = fact(now - 30 * 60, 10_000);
        f1.estimated_cost = 0.5;
        let mut f2 = fact(now - 15 * 60, 10_000);
        f2.estimated_cost = 0.5;
        let mut f3 = fact(now - 60, 10_000);
        f3.estimated_cost = 0.5;
        let burn = compute_burn_rate(&[f1, f2, f3], now);
        // 30 min active, $1.50 total => $3.00/h
        assert!((burn.cost_per_hour - 3.0).abs() < 1e-6);
    }

    #[test]
    fn build_snapshot_none_when_insufficient() {
        let now = 1_000_000;
        let facts = vec![fact(now - 600, 500)];
        let snap = build_limit_survival(&facts, now);
        assert_eq!(snap.source_kind, SurvivalSourceKind::None);
    }
}
