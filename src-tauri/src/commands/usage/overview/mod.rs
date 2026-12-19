use super::helpers::spawn_background_local_usage_sync;
use super::types::{OverviewBreakdown, OverviewDeferredBundle, ProxyState, UsageRefreshBundle};
use crate::models::AppSettings;
use std::time::{SystemTime, UNIX_EPOCH};

mod breakdown;
mod rate;
mod refresh;

pub(crate) async fn refresh_usage_bundle_no_sync(
    settings: &AppSettings,
    now: u64,
) -> Result<UsageRefreshBundle, String> {
    let prepared = refresh::prepare_usage_refresh_data_no_sync(settings, now).await?;
    Ok(refresh::build_usage_refresh_bundle_from_prepared(
        settings, &prepared,
    ))
}

#[tauri::command]
pub async fn refresh_usage_bundle(
    app: tauri::AppHandle,
    settings: AppSettings,
    _proxy_state: tauri::State<'_, ProxyState>,
) -> Result<UsageRefreshBundle, String> {
    spawn_background_local_usage_sync(app.clone());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let bundle = refresh_usage_bundle_no_sync(&settings, now).await?;
    crate::tray_status::sync_tray_and_status_from_bundle(&app, &settings, &bundle);
    Ok(bundle)
}

pub(crate) async fn get_overview_breakdown_no_sync(
    window: String,
    settings: &AppSettings,
    now: i64,
) -> Result<OverviewBreakdown, String> {
    let include_errors = settings.proxy.include_error_requests;
    let cutoff_epoch =
        crate::utils::business_time::business_window_cutoff_epoch_at(&window, settings, now);
    let (facts, _) = crate::unified_usage::get_merged_request_facts_no_sync(
        settings,
        Some(cutoff_epoch),
        Some(now + 1),
        include_errors,
    )
    .await?;
    Ok(breakdown::build_overview_breakdown_from_facts(
        settings, window, now, &facts,
    ))
}

#[tauri::command]
pub async fn get_overview_breakdown(
    app: tauri::AppHandle,
    window: String,
    settings: AppSettings,
) -> Result<OverviewBreakdown, String> {
    // 同步扫描放后台，避免切换时间窗口时阻塞等待全盘扫描。
    spawn_background_local_usage_sync(app);
    get_overview_breakdown_no_sync(window, &settings, chrono::Utc::now().timestamp()).await
}

#[cfg(all(test, feature = "performance-tests"))]
pub(crate) fn report_overview_aggregation_stages_for_test(
    window: &str,
    settings: &AppSettings,
    now: i64,
    facts: &[crate::unified_usage::MergedRequestFact],
) {
    use std::hint::black_box;
    use std::time::Instant;

    let started = Instant::now();
    let model_stats = refresh::build_model_token_totals_from_facts(facts);
    println!(
        "QUERY_STAGE name=overview_30d stage=model_totals elapsed_ms={:.3} input_size={}",
        started.elapsed().as_secs_f64() * 1000.0,
        facts.len()
    );
    black_box(refresh::build_model_distribution_from_window_stats(Some(
        &model_stats,
    )));

    let started = Instant::now();
    black_box(refresh::build_window_usage_from_facts(window, facts));
    println!(
        "QUERY_STAGE name=overview_30d stage=window_usage elapsed_ms={:.3} input_size={}",
        started.elapsed().as_secs_f64() * 1000.0,
        facts.len()
    );

    let started = Instant::now();
    black_box(refresh::summarize_status_counts(facts));
    println!(
        "QUERY_STAGE name=overview_30d stage=status_counts elapsed_ms={:.3} input_size={}",
        started.elapsed().as_secs_f64() * 1000.0,
        facts.len()
    );

    let started = Instant::now();
    black_box(rate::build_window_rate_summary_from_facts(
        window.to_string(),
        facts,
    ));
    println!(
        "QUERY_STAGE name=overview_30d stage=rate_summary elapsed_ms={:.3} input_size={}",
        started.elapsed().as_secs_f64() * 1000.0,
        facts.len()
    );

    let started = Instant::now();
    black_box(breakdown::build_overview_breakdown_from_facts(
        settings,
        window.to_string(),
        now,
        facts,
    ));
    println!(
        "QUERY_STAGE name=overview_30d stage=breakdown elapsed_ms={:.3} input_size={}",
        started.elapsed().as_secs_f64() * 1000.0,
        facts.len()
    );
}

pub(crate) async fn get_overview_deferred_bundle_no_sync(
    window: String,
    settings: &AppSettings,
    now: i64,
) -> Result<OverviewDeferredBundle, String> {
    let include_errors = settings.proxy.include_error_requests;
    let cutoff_epoch =
        crate::utils::business_time::business_window_cutoff_epoch_at(&window, settings, now);
    let (facts, _) = crate::unified_usage::get_merged_request_facts_no_sync(
        settings,
        Some(cutoff_epoch),
        Some(now + 1),
        include_errors,
    )
    .await?;
    // build_window_usage_from_facts 在一次遍历里同时产出窗口总量、状态码计数
    // 和模型汇总；复用该结果，避免对同一 facts 再做 model/status 两次全量扫描。
    let (window_usage, model_stats) = refresh::build_window_usage_from_facts(&window, &facts);
    let model_distribution =
        refresh::build_model_distribution_from_window_stats(Some(&model_stats));
    let usage_summary = refresh::build_usage_summary_from_usage(
        &window_usage,
        window_usage.success_requests,
        window_usage.client_error_requests,
        window_usage.server_error_requests,
    );
    let rate_summary = rate::build_window_rate_summary_from_facts(window.clone(), &facts);
    let overview_breakdown =
        breakdown::build_overview_breakdown_from_facts(settings, window.clone(), now, &facts);

    Ok(OverviewDeferredBundle {
        window,
        generated_at_epoch: now,
        window_usage,
        usage_summary,
        model_distribution,
        rate_summary,
        overview_breakdown,
    })
}

#[tauri::command]
pub async fn get_overview_deferred_bundle(
    app: tauri::AppHandle,
    window: String,
    settings: AppSettings,
    _proxy_state: tauri::State<'_, ProxyState>,
) -> Result<OverviewDeferredBundle, String> {
    // 同步扫描放后台，避免切换时间窗口时阻塞等待全盘扫描。
    spawn_background_local_usage_sync(app);
    get_overview_deferred_bundle_no_sync(window, &settings, chrono::Utc::now().timestamp()).await
}

#[cfg(test)]
mod tests {
    use super::refresh::{
        build_model_distribution_from_window_stats, build_model_token_totals_from_facts,
        build_usage_summary_from_usage, build_window_usage_from_facts, ModelTokenTotals,
    };
    use crate::models::WindowUsage;
    use crate::unified_usage::{CoverageOrigin, MergedRequestFact};
    use std::collections::HashMap;

    fn local_record_age_seconds(created_at: i64, now_ts: i64) -> Option<i64> {
        if created_at > now_ts {
            None
        } else {
            Some(now_ts - created_at)
        }
    }

    #[test]
    fn local_record_age_seconds_rejects_future_timestamps() {
        assert_eq!(local_record_age_seconds(100, 100), Some(0));
        assert_eq!(local_record_age_seconds(80, 100), Some(20));
        assert_eq!(local_record_age_seconds(101, 100), None);
    }

    #[test]
    fn build_usage_summary_from_usage_keeps_cost_in_same_window() {
        let usage = WindowUsage {
            window: "5h".to_string(),
            token_used: 120,
            input_tokens: 70,
            output_tokens: 40,
            cache_create_tokens: 5,
            cache_read_tokens: 5,
            request_used: 3,
            local_request_count: 1,
            proxy_request_count: 2,
            cost: 1.25,
            success_requests: 0,
            client_error_requests: 0,
            server_error_requests: 0,
        };

        let summary = build_usage_summary_from_usage(&usage, 0, 0, 0);

        assert_eq!(summary.total_tokens, 120);
        assert_eq!(summary.total_requests, 3);
        assert_eq!(summary.total_input_tokens, 70);
        assert_eq!(summary.total_output_tokens, 40);
        assert_eq!(summary.total_cache_create_tokens, 5);
        assert_eq!(summary.total_cache_read_tokens, 5);
        assert_eq!(summary.total_cost, 1.25);
    }

    #[test]
    fn build_model_distribution_from_window_stats_uses_selected_window_only() {
        let mut five_hour = HashMap::new();
        five_hour.insert(
            "model-a".to_string(),
            ModelTokenTotals {
                input_tokens: 70,
                output_tokens: 30,
                cache_create_tokens: 0,
                cache_read_tokens: 0,
                request_count: 2,
            },
        );

        let mut thirty_day = HashMap::new();
        thirty_day.insert(
            "model-b".to_string(),
            ModelTokenTotals {
                input_tokens: 700,
                output_tokens: 300,
                cache_create_tokens: 0,
                cache_read_tokens: 0,
                request_count: 20,
            },
        );

        let five_hour_distribution = build_model_distribution_from_window_stats(Some(&five_hour));
        let thirty_day_distribution = build_model_distribution_from_window_stats(Some(&thirty_day));

        assert_eq!(five_hour_distribution.len(), 1);
        assert_eq!(five_hour_distribution[0].model_name, "model-a");
        assert_eq!(five_hour_distribution[0].token_used, 100);
        assert_eq!(five_hour_distribution[0].request_count, 2);
        assert_eq!(five_hour_distribution[0].percent, 100.0);

        assert_eq!(thirty_day_distribution.len(), 1);
        assert_eq!(thirty_day_distribution[0].model_name, "model-b");
        assert_eq!(thirty_day_distribution[0].token_used, 1000);
        assert_eq!(thirty_day_distribution[0].request_count, 20);
    }

    fn test_fact(
        session_id: &str,
        timestamp_sec: i64,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        cache_create_tokens: u64,
        cache_read_tokens: u64,
        coverage_origin: CoverageOrigin,
        status_code: Option<u16>,
    ) -> MergedRequestFact {
        MergedRequestFact {
            canonical_request_key: format!("claude_code:{}:{timestamp_sec}:{model}", session_id),
            session_id: session_id.to_string(),
            project_name: None,
            project_path: None,
            api_key_prefix: None,
            request_base_url: None,
            tool: "claude_code".to_string(),
            timestamp_sec,
            timestamp_ms: timestamp_sec.saturating_mul(1000),
            model: model.to_string(),
            input_tokens,
            output_tokens,
            cache_create_tokens,
            cache_read_tokens,
            total_tokens: input_tokens + output_tokens + cache_create_tokens + cache_read_tokens,
            request_count: 1,
            estimated_cost: 0.0,
            estimated: false,
            coverage_origin,
            status_code,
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
    fn build_model_distribution_from_facts_supports_custom_summary_window() {
        let facts = vec![
            test_fact(
                "session-1",
                1,
                "model-a",
                100,
                50,
                10,
                0,
                CoverageOrigin::LocalOnly,
                None,
            ),
            test_fact(
                "session-2",
                2,
                "model-b",
                20,
                20,
                0,
                0,
                CoverageOrigin::ProxyOnly,
                Some(200),
            ),
        ];

        let distribution = build_model_distribution_from_window_stats(Some(
            &build_model_token_totals_from_facts(&facts),
        ));

        assert_eq!(distribution.len(), 2);
        assert_eq!(distribution[0].model_name, "model-a");
        assert_eq!(distribution[0].token_used, 160);
        assert_eq!(distribution[0].request_count, 1);
        assert!((distribution[0].percent - 80.0).abs() < f64::EPSILON);
        assert_eq!(distribution[1].model_name, "model-b");
        assert_eq!(distribution[1].token_used, 40);
        assert_eq!(distribution[1].request_count, 1);
        assert!((distribution[1].percent - 20.0).abs() < f64::EPSILON);
    }

    #[test]
    fn build_usage_summary_from_usage_supports_custom_summary_window() {
        let facts = vec![
            test_fact(
                "session-1",
                1,
                "model-a",
                100,
                50,
                10,
                0,
                CoverageOrigin::LocalOnly,
                None,
            ),
            test_fact(
                "session-2",
                2,
                "model-b",
                20,
                20,
                0,
                0,
                CoverageOrigin::ProxyOnly,
                Some(200),
            ),
        ];
        let (summary_usage, _) = build_window_usage_from_facts("custom", &facts);

        let summary = build_usage_summary_from_usage(&summary_usage, 1, 0, 0);

        assert_eq!(summary.total_tokens, 200);
        assert_eq!(summary.total_requests, 2);
        assert_eq!(summary.total_input_tokens, 120);
        assert_eq!(summary.total_output_tokens, 70);
        assert_eq!(summary.total_cache_create_tokens, 10);
        assert_eq!(summary.total_cache_read_tokens, 0);
        assert_eq!(summary.total_success_requests, 1);
    }

    #[test]
    fn build_window_usage_local_synthetic_200_counts_as_success() {
        let facts = vec![
            test_fact(
                "session-1",
                1,
                "model-a",
                100,
                50,
                10,
                0,
                CoverageOrigin::LocalOnly,
                Some(200),
            ),
            test_fact(
                "session-2",
                2,
                "model-b",
                20,
                20,
                0,
                0,
                CoverageOrigin::ProxyOnly,
                Some(200),
            ),
        ];
        let (summary_usage, _) = build_window_usage_from_facts("custom", &facts);

        assert_eq!(summary_usage.request_used, 2);
        assert_eq!(summary_usage.local_request_count, 1);
        assert_eq!(summary_usage.proxy_request_count, 1);
        assert_eq!(summary_usage.success_requests, 2);
        assert_eq!(summary_usage.client_error_requests, 0);
        assert_eq!(summary_usage.server_error_requests, 0);
    }
}
