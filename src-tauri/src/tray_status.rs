//! 菜单栏数值直显与终端 Statusline 快照模块
//!
//! 职责：
//! 1. 根据 `AppSettings.tray_display` 将今日费用/Token/5h 窗口倒计时格式化为紧凑美观的
//!    macOS 菜单栏短文本（`tray.set_title`）及跨平台多行 Tooltip；
//! 2. 原子写入 `~/.usagemeter/status.json` 只读快照，供 Claude Code `statusLine`、
//!    `tmux`、`Starship` 等终端状态栏毫秒级读取，零常驻耦合。

use crate::commands::UsageRefreshBundle;
use crate::models::{AppSettings, CurrencySettings};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use tauri::AppHandle;

const MAIN_TRAY_ID: &str = "main-tray";

#[derive(Debug, Clone)]
struct CachedTrayMetrics {
    updated_at: u64,
    today_cost_usd: f64,
    today_tokens: u64,
    today_requests: u64,
    active_tokens_per_hour: f64,
    is_active: bool,
    window_5h_remaining_secs: Option<i64>,
}

static LAST_TRAY_METRICS: OnceLock<Mutex<Option<CachedTrayMetrics>>> = OnceLock::new();

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StatusSnapshotFile {
    pub updated_at: u64,
    pub currency: String,
    pub today_cost_usd: f64,
    pub today_cost_formatted: String,
    pub today_tokens: u64,
    pub today_tokens_formatted: String,
    pub today_requests: u64,
    pub active_tokens_per_hour: f64,
    pub active_tokens_per_hour_formatted: String,
    pub is_active: bool,
    pub window_5h_remaining_seconds: Option<i64>,
    pub window_5h_remaining_formatted: Option<String>,
    pub compact_text: String,
}

fn metrics_cache() -> &'static Mutex<Option<CachedTrayMetrics>> {
    LAST_TRAY_METRICS.get_or_init(|| Mutex::new(None))
}

/// 在 overview 刷新后调用：更新托盘标题/Tooltip，并按配置原子写入 `~/.usagemeter/status.json`。
pub fn sync_tray_and_status_from_bundle(
    app: &AppHandle,
    settings: &AppSettings,
    bundle: &UsageRefreshBundle,
) {
    let today = bundle
        .snapshot
        .windows
        .iter()
        .find(|w| w.window == "today")
        .or_else(|| bundle.snapshot.windows.first());

    let (today_cost_usd, today_tokens, today_requests) = match today {
        Some(w) => (w.cost.max(0.0), w.token_used, w.request_used),
        None => (0.0, 0, 0),
    };

    let burn = &bundle.limit_survival.burn;
    let window_5h_remaining_secs = bundle
        .limit_survival
        .block
        .as_ref()
        .map(|b| b.remaining_seconds)
        .filter(|&s| s > 0);

    let metrics = CachedTrayMetrics {
        updated_at: bundle.generated_at_epoch,
        today_cost_usd,
        today_tokens,
        today_requests,
        active_tokens_per_hour: if burn.tokens_per_hour.is_finite() && burn.tokens_per_hour > 0.0 {
            burn.tokens_per_hour
        } else {
            0.0
        },
        is_active: burn.is_active,
        window_5h_remaining_secs,
    };

    if let Ok(mut guard) = metrics_cache().lock() {
        *guard = Some(metrics.clone());
    }

    apply_tray_and_status_with_metrics(app, settings, &metrics);
}

/// 在用户修改设置（如切换菜单栏显示模式或币种）时立即重绘托盘，无需等待下一次轮询。
pub fn refresh_tray_from_cached_metrics(app: &AppHandle, settings: &AppSettings) {
    let cached = metrics_cache()
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    if let Some(metrics) = cached {
        apply_tray_and_status_with_metrics(app, settings, &metrics);
    } else if settings.tray_display.mode == "icon_only" {
        if let Some(tray) = app.tray_by_id(MAIN_TRAY_ID) {
            #[cfg(target_os = "macos")]
            let _ = tray.set_title(Some(""));
        }
    }
}

fn apply_tray_and_status_with_metrics(
    app: &AppHandle,
    settings: &AppSettings,
    metrics: &CachedTrayMetrics,
) {
    let title = build_tray_title(
        &settings.tray_display.mode,
        metrics.today_cost_usd,
        metrics.today_tokens,
        metrics.window_5h_remaining_secs,
        &settings.currency,
    );
    let tooltip = build_tray_tooltip(&settings.locale, &settings.currency, metrics);

    if let Some(tray) = app.tray_by_id(MAIN_TRAY_ID) {
        #[cfg(target_os = "macos")]
        {
            let _ = tray.set_title(Some(title.as_deref().unwrap_or("")));
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = title;
        }
        let _ = tray.set_tooltip(Some(tooltip));
    }

    if settings.tray_display.write_status_file {
        if let Some(path) = default_status_file_path() {
            let snapshot = build_status_snapshot(&settings.currency, metrics);
            let _ = write_status_snapshot_atomic(&path, &snapshot);
        }
    }
}

pub fn default_status_file_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".usagemeter").join("status.json"))
}

pub fn format_compact_currency(usd_cost: f64, currency: &CurrencySettings) -> String {
    let code = currency.display_currency.trim().to_ascii_uppercase();
    let rate = currency
        .exchange_rates
        .get(&code)
        .copied()
        .filter(|r| r.is_finite() && *r > 0.0)
        .unwrap_or(1.0);
    let value = (usd_cost.max(0.0)) * rate;

    let (prefix, suffix) = match code.as_str() {
        "USD" | "" => ("$", ""),
        "CNY" | "RMB" | "JPY" => ("¥", ""),
        "EUR" => ("€", ""),
        "GBP" => ("£", ""),
        other => ("", other),
    };

    let num = if value == 0.0 {
        "0.00".to_string()
    } else if value < 0.01 {
        return if suffix.is_empty() {
            format!("<{prefix}0.01")
        } else {
            format!("<0.01 {suffix}")
        };
    } else if value < 10.0 {
        format!("{value:.2}")
    } else if value < 100.0 {
        format!("{value:.1}")
    } else {
        format!("{value:.0}")
    };

    if suffix.is_empty() {
        format!("{prefix}{num}")
    } else {
        format!("{num} {suffix}")
    }
}

pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        let v = tokens as f64 / 1_000_000_000.0;
        if v >= 10.0 {
            format!("{v:.0}B")
        } else {
            format!("{v:.1}B")
        }
    } else if tokens >= 1_000_000 {
        let v = tokens as f64 / 1_000_000.0;
        if v >= 10.0 {
            format!("{v:.0}M")
        } else {
            format!("{v:.1}M")
        }
    } else if tokens >= 1_000 {
        let v = tokens as f64 / 1_000.0;
        if v >= 100.0 {
            format!("{v:.0}K")
        } else if v >= 10.0 {
            format!("{v:.1}K")
        } else {
            format!("{v:.1}K")
        }
    } else {
        tokens.to_string()
    }
}

pub fn format_compact_countdown(secs: i64) -> String {
    if secs <= 0 {
        return "0m".to_string();
    }
    if secs < 60 {
        return "<1m".to_string();
    }
    let hours = secs / 3600;
    let mins = (secs % 3600) / 60;
    if hours > 0 {
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h{mins:02}m")
        }
    } else {
        format!("{mins}m")
    }
}

/// 生成精简紧凑的菜单栏短标题；`icon_only` 返回 `None`。
pub fn build_tray_title(
    mode: &str,
    today_cost_usd: f64,
    today_tokens: u64,
    window_5h_remaining_secs: Option<i64>,
    currency: &CurrencySettings,
) -> Option<String> {
    match mode {
        "cost" => Some(format_compact_currency(today_cost_usd, currency)),
        "tokens" => Some(format_compact_tokens(today_tokens)),
        "compact" => {
            let cost = format_compact_currency(today_cost_usd, currency);
            if let Some(rem) = window_5h_remaining_secs.filter(|&s| s > 0) {
                Some(format!("{cost} · {}", format_compact_countdown(rem)))
            } else if today_tokens > 0 {
                Some(format!("{cost} · {}", format_compact_tokens(today_tokens)))
            } else {
                Some(cost)
            }
        }
        _ => None,
    }
}

fn build_tray_tooltip(
    locale: &str,
    currency: &CurrencySettings,
    metrics: &CachedTrayMetrics,
) -> String {
    let cost = format_compact_currency(metrics.today_cost_usd, currency);
    let tokens = format_compact_tokens(metrics.today_tokens);
    let is_en = locale.starts_with("en");

    let mut lines = Vec::with_capacity(4);
    lines.push("UsageMeter".to_string());
    if is_en {
        lines.push(format!(
            "Today: {cost} · {tokens} tok · {} req",
            metrics.today_requests
        ));
    } else {
        lines.push(format!(
            "今日：{cost} · {tokens} tok · {} 次请求",
            metrics.today_requests
        ));
    }
    if metrics.active_tokens_per_hour > 0.0 {
        let rate = format!(
            "{}/h",
            format_compact_tokens(metrics.active_tokens_per_hour.round() as u64)
        );
        if is_en {
            let state = if metrics.is_active { "active" } else { "idle" };
            lines.push(format!("Pace: {rate} ({state})"));
        } else {
            let state = if metrics.is_active { "活跃" } else { "空闲" };
            lines.push(format!("速率：{rate}（{state}）"));
        }
    }
    if let Some(rem) = metrics.window_5h_remaining_secs.filter(|&s| s > 0) {
        let cd = format_compact_countdown(rem);
        if is_en {
            lines.push(format!("5h window: {cd} left"));
        } else {
            lines.push(format!("5h 窗口：剩余 {cd}"));
        }
    }
    lines.join("\n")
}

fn build_status_snapshot(
    currency: &CurrencySettings,
    metrics: &CachedTrayMetrics,
) -> StatusSnapshotFile {
    let cost_fmt = format_compact_currency(metrics.today_cost_usd, currency);
    let tok_fmt = format_compact_tokens(metrics.today_tokens);
    let rate_fmt = format!(
        "{}/h",
        format_compact_tokens(metrics.active_tokens_per_hour.round().max(0.0) as u64)
    );
    let rem_fmt = metrics
        .window_5h_remaining_secs
        .filter(|&s| s > 0)
        .map(format_compact_countdown);

    let mut parts = vec![cost_fmt.clone(), tok_fmt.clone()];
    if let Some(rem) = &rem_fmt {
        parts.push(rem.clone());
    }

    StatusSnapshotFile {
        updated_at: metrics.updated_at,
        currency: currency.display_currency.clone(),
        today_cost_usd: metrics.today_cost_usd,
        today_cost_formatted: cost_fmt,
        today_tokens: metrics.today_tokens,
        today_tokens_formatted: tok_fmt,
        today_requests: metrics.today_requests,
        active_tokens_per_hour: metrics.active_tokens_per_hour,
        active_tokens_per_hour_formatted: rate_fmt,
        is_active: metrics.is_active,
        window_5h_remaining_seconds: metrics.window_5h_remaining_secs,
        window_5h_remaining_formatted: rem_fmt,
        compact_text: parts.join(" · "),
    }
}

fn write_status_snapshot_atomic(path: &Path, snapshot: &StatusSnapshotFile) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create status dir failed: {e}"))?;
    }
    let json = serde_json::to_string_pretty(snapshot)
        .map_err(|e| format!("serialize status failed: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("write status tmp failed: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("rename status file failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile::tempdir;

    fn usd_currency() -> CurrencySettings {
        CurrencySettings {
            display_currency: "USD".to_string(),
            exchange_rates: HashMap::from([("USD".to_string(), 1.0), ("CNY".to_string(), 7.2)]),
            tracked_currencies: vec!["USD".to_string()],
            last_rate_update: None,
        }
    }

    #[test]
    fn formats_compact_currency_and_tokens_cleanly() {
        let usd = usd_currency();
        assert_eq!(format_compact_currency(0.0, &usd), "$0.00");
        assert_eq!(format_compact_currency(0.004, &usd), "<$0.01");
        assert_eq!(format_compact_currency(3.42, &usd), "$3.42");
        assert_eq!(format_compact_currency(24.84, &usd), "$24.8");
        assert_eq!(format_compact_currency(142.7, &usd), "$143");

        let mut cny = usd.clone();
        cny.display_currency = "CNY".to_string();
        assert_eq!(format_compact_currency(10.0, &cny), "¥72.0");

        assert_eq!(format_compact_tokens(850), "850");
        assert_eq!(format_compact_tokens(12_400), "12.4K");
        assert_eq!(format_compact_tokens(1_240_000), "1.2M");
        assert_eq!(format_compact_tokens(18_400_000), "18M");
    }

    #[test]
    fn builds_tray_title_for_all_modes() {
        let usd = usd_currency();
        assert_eq!(build_tray_title("icon_only", 3.42, 1_200_000, Some(8100), &usd), None);
        assert_eq!(
            build_tray_title("cost", 3.42, 1_200_000, Some(8100), &usd).as_deref(),
            Some("$3.42")
        );
        assert_eq!(
            build_tray_title("tokens", 3.42, 1_200_000, Some(8100), &usd).as_deref(),
            Some("1.2M")
        );
        assert_eq!(
            build_tray_title("compact", 3.42, 1_200_000, Some(8100), &usd).as_deref(),
            Some("$3.42 · 2h15m")
        );
        assert_eq!(
            build_tray_title("compact", 3.42, 1_200_000, None, &usd).as_deref(),
            Some("$3.42 · 1.2M")
        );
    }

    #[test]
    fn writes_status_snapshot_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("status.json");
        let metrics = CachedTrayMetrics {
            updated_at: 1_770_000_000,
            today_cost_usd: 3.42,
            today_tokens: 1_200_000,
            today_requests: 48,
            active_tokens_per_hour: 185_000.0,
            is_active: true,
            window_5h_remaining_secs: Some(8100),
        };
        let snap = build_status_snapshot(&usd_currency(), &metrics);
        write_status_snapshot_atomic(&path, &snap).unwrap();

        let parsed: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(parsed["todayCostFormatted"], "$3.42");
        assert_eq!(parsed["todayTokensFormatted"], "1.2M");
        assert_eq!(parsed["window5hRemainingFormatted"], "2h15m");
        assert_eq!(parsed["compactText"], "$3.42 · 1.2M · 2h15m");
    }
}
