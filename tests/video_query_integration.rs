use chrono::{NaiveDate, Utc};
use futures::FutureExt;
use lark_exp::server::query::{
    VideoAnalyticsQuery, VideoWithMetricsDto, list_videos_with_metrics, video_summary,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{borrow::Cow, panic::AssertUnwindSafe, str::FromStr};

fn query(value: Value) -> anyhow::Result<VideoAnalyticsQuery> {
    Ok(serde_json::from_value(value)?)
}

fn day(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, day).unwrap()
}

fn video<'a>(rows: &'a [VideoWithMetricsDto], id: &str) -> &'a VideoWithMetricsDto {
    rows.iter()
        .find(|row| row.video_id == id)
        .expect("测试稿件应出现在查询结果中")
}

async fn config(pool: &PgPool, project_id: i64, name: &str) -> anyhow::Result<(i64, i64)> {
    let period_id: i64 = sqlx::query_scalar(
        "INSERT INTO xingtu_activity_period (project_id, xingtu_account_id, period, period_code, task_month, bitable_url) VALUES ($1, 'video-query-account', $2, $2, DATE '2026-10-01', 'https://example.test/base') RETURNING activity_period_id",
    )
    .bind(project_id)
    .bind(name)
    .fetch_one(pool)
    .await?;
    let config_id: i64 = sqlx::query_scalar(
        "INSERT INTO xingtu_activity_content_config (activity_period_id, content_type, xingtu_task_id, main_table_id) VALUES ($1, 'video', $2, 'video-query-main') RETURNING content_config_id",
    )
    .bind(period_id)
    .bind(format!("video-query-{name}"))
    .fetch_one(pool)
    .await?;
    let source_id = sqlx::query_scalar(
        "INSERT INTO xingtu_feishu_source (content_config_id, content_type, feishu_sheet_url, trigger_type, stat_date) VALUES ($1, 'video', $2, 'manual', DATE '2026-10-01') RETURNING feishu_source_id",
    )
    .bind(config_id)
    .bind(format!("https://example.test/{name}"))
    .fetch_one(pool)
    .await?;
    Ok((config_id, source_id))
}

async fn fixture(pool: &PgPool) -> anyhow::Result<(i64, i64)> {
    let project_id: i64 = sqlx::query_scalar(
        "INSERT INTO xingtu_project (project_key, display_name, notification_receive_id) VALUES ('video-query-project', '视频查询测试', 'video-query-chat') RETURNING project_id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO xingtu_project_account (xingtu_account_id, project_id, is_default) VALUES ('video-query-account', $1, true)",
    )
    .bind(project_id)
    .execute(pool)
    .await?;
    let (primary_config, primary_source) = config(pool, project_id, "primary").await?;
    let (other_config, other_source) = config(pool, project_id, "other").await?;
    sqlx::query(
        r#"INSERT INTO video_content (
            content_config_id, video_id, publish_time, author_uid, author_name, label, audit_extra
        ) VALUES
            ($1, 'a-shared', TIMESTAMP '2026-10-01 10:00:00', '00001', '测试作者甲', 'Example', '{"key":"fixture-private-value","cohort":"primary"}'),
            ($1, 'b-latest', TIMESTAMP '2026-10-01 11:00:00', '00002', '测试作者乙', 'Example', '{}'),
            ($1, 'c-older', TIMESTAMP '2026-10-01 12:00:00', '00003', '测试作者丙', NULL, '{}'),
            ($1, 'd-outside', TIMESTAMP '2026-10-01 13:00:00', '00004', '测试作者丁', NULL, '{}'),
            ($1, 'e-no-metrics', TIMESTAMP '2026-10-01 14:00:00', '00005', '测试作者戊', NULL, '{}'),
            ($2, 'a-shared', TIMESTAMP '2026-10-01 15:00:00', 'other-author', '其他期次作者', 'Example', '{}')"#,
    )
    .bind(primary_config)
    .bind(other_config)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO video_daily_metric (
            content_config_id, feishu_source_id, video_id, stat_date,
            play_count, like_count, comment_count, valid_play_count, share_count, imported_at
        ) VALUES
            ($1, $2, 'a-shared', DATE '2026-10-01', 100, 10, 1, 80, 2, TIMESTAMPTZ '2026-10-20 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-03', 160, 15, 2, 120, 3, TIMESTAMPTZ '2026-10-03 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-04', NULL, NULL, NULL, NULL, NULL, TIMESTAMPTZ '2026-10-04 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-05', 20, 2, 1, 10, 1, TIMESTAMPTZ '2026-10-05 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-06', 10, 1, 0, 8, 0, TIMESTAMPTZ '2026-10-06 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-07', NULL, NULL, NULL, NULL, NULL, TIMESTAMPTZ '2026-10-07 12:00:00+08'),
            ($1, $2, 'b-latest', DATE '2026-10-07', 500, 50, 5, 450, 20, TIMESTAMPTZ '2026-10-10 12:00:00+08'),
            ($1, $2, 'c-older', DATE '2026-10-06', 300, 30, 3, 250, 10, TIMESTAMPTZ '2026-10-25 12:00:00+08'),
            ($1, $2, 'd-outside', DATE '2026-10-01', 999, 99, 9, 900, 30, TIMESTAMPTZ '2026-10-01 12:00:00+08')"#,
    )
    .bind(primary_config)
    .bind(primary_source)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO video_daily_metric (
            content_config_id, feishu_source_id, video_id, stat_date, play_count, imported_at
        ) VALUES
            ($1, $2, 'a-shared', DATE '2026-10-01', 9000, TIMESTAMPTZ '2026-10-01 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-03', 9200, TIMESTAMPTZ '2026-10-03 12:00:00+08'),
            ($1, $2, 'a-shared', DATE '2026-10-07', 9500, TIMESTAMPTZ '2026-10-07 12:00:00+08')"#,
    )
    .bind(other_config)
    .bind(other_source)
    .execute(pool)
    .await?;
    Ok((primary_config, other_config))
}

async fn contracts(pool: &PgPool) -> anyhow::Result<()> {
    let migrations = sqlx::migrate!("./migrations");
    let migrations = Migrator {
        // 该历史序列修复硬编码 public；隔离 schema 中跳过，避免触碰其他测试。
        migrations: Cow::Owned(
            migrations
                .iter()
                .filter(|migration| migration.version != 20_260_812_000_200)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    migrations.run(pool).await?;
    let (primary, other) = fixture(pool).await?;
    let history = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "limit": 500}))?,
    )
    .await?;
    assert_eq!(
        history
            .iter()
            .map(|row| row.video_id.as_str())
            .collect::<Vec<_>>(),
        [
            "a-shared",
            "b-latest",
            "c-older",
            "d-outside",
            "e-no-metrics"
        ],
        "排序应先比较最大指标日期，再独立比较全部匹配快照的最大 imported_at"
    );
    let explicit_history = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "metrics_mode": "history", "limit": 500}))?,
    )
    .await?;
    assert_eq!(
        serde_json::to_value(&history)?,
        serde_json::to_value(explicit_history)?
    );
    let shared = video(&history, "a-shared");
    assert_eq!(shared.metrics.len(), 6);
    assert_eq!(shared.metrics.first().unwrap().stat_date, day(1));
    assert_eq!(shared.metrics.last().unwrap().stat_date, day(7));
    assert_eq!(shared.metrics[0].play_increment, Some(100));
    assert_eq!(shared.metrics[1].play_increment, Some(60));
    assert_eq!(shared.metrics[1].like_increment, Some(5));
    assert_eq!(shared.metrics[1].comment_increment, Some(1));
    assert_eq!(shared.metrics[2].play_increment, None);
    assert_eq!(shared.metrics[3].play_increment, Some(20));
    assert_eq!(shared.metrics[4].play_increment, Some(0));
    assert_eq!(shared.latest_play_count, None);
    assert_eq!(shared.latest_like_count, None);
    assert_eq!(shared.latest_comment_count, None);
    assert_eq!(shared.audit_extra, json!({"cohort": "primary"}));
    assert!(video(&history, "e-no-metrics").metrics.is_empty());

    let mut paged = Vec::new();
    for offset in [0, 2, 4, 6] {
        let page = list_videos_with_metrics(
            pool,
            query(json!({"content_config_id": primary, "limit": 2, "offset": offset}))?,
        )
        .await?;
        assert!(page.len() <= 2);
        paged.extend(page);
    }
    assert_eq!(
        serde_json::to_value(&paged)?,
        serde_json::to_value(&history)?
    );

    let ranged = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "date_from": "2026-10-03", "date_to": "2026-10-06"}))?,
    )
    .await?;
    assert_eq!(
        ranged
            .iter()
            .map(|row| row.video_id.as_str())
            .collect::<Vec<_>>(),
        ["c-older", "a-shared", "e-no-metrics"],
        "范围外快照不得影响排序；只有完全无快照的视频保留空 metrics"
    );
    let shared = video(&ranged, "a-shared");
    assert_eq!(shared.metrics.len(), 4);
    assert_eq!(shared.metrics[0].stat_date, day(3));
    assert_eq!(
        shared.metrics[0].play_increment,
        Some(60),
        "应使用范围前最后一条实际快照，即使跨缺日"
    );
    assert_eq!(
        shared.metrics[2].play_increment,
        Some(20),
        "上一条快照为 NULL 时基线为零"
    );
    assert_eq!(
        shared.metrics[3].play_increment,
        Some(0),
        "快照回落时增长归零"
    );
    assert_eq!(shared.latest_play_count, Some(10));

    let single_day_query = query(json!({
        "content_config_id": primary,
        "date": "2026-10-03",
        "date_from": "2026-10-06",
        "date_to": "2026-10-05"
    }))?;
    single_day_query.validate()?;
    let single_day = list_videos_with_metrics(pool, single_day_query).await?;
    assert_eq!(single_day.len(), 2, "date 应优先于日期区间");
    let shared = video(&single_day, "a-shared");
    assert_eq!(shared.metrics.len(), 1);
    assert_eq!(shared.metrics[0].stat_date, day(3));
    assert_eq!(shared.metrics[0].play_increment, Some(60));
    assert_eq!(shared.latest_play_count, Some(160));

    let filtered = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "author_uid": "00001", "author_name": "作者甲", "label": "example"}))?,
    )
    .await?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].video_id, "a-shared");
    let none = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "author_uid": "1"}))?,
    )
    .await?;
    assert!(none.is_empty(), "UID 必须保留前导零并精确匹配");

    let other_shared = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": other, "video_id": "a-shared", "date": "2026-10-03"}))?,
    )
    .await?;
    assert_eq!(other_shared.len(), 1);
    assert_eq!(other_shared[0].metrics[0].play_count, Some(9200));
    assert_eq!(other_shared[0].metrics[0].play_increment, Some(200));
    let across_configs = list_videos_with_metrics(
        pool,
        query(json!({"video_id": "a-shared", "date": "2026-10-03"}))?,
    )
    .await?;
    assert_eq!(across_configs.len(), 2);
    assert_eq!(across_configs[0].content_config_id, primary);
    assert_eq!(across_configs[0].metrics[0].play_increment, Some(60));
    assert_eq!(across_configs[1].content_config_id, other);
    assert_eq!(across_configs[1].metrics[0].play_increment, Some(200));

    let latest = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "metrics_mode": "latest", "limit": 500}))?,
    )
    .await?;
    assert_eq!(
        latest
            .iter()
            .map(|row| row.video_id.as_str())
            .collect::<Vec<_>>(),
        history
            .iter()
            .map(|row| row.video_id.as_str())
            .collect::<Vec<_>>()
    );
    assert!(latest.iter().all(|row| row.metrics.len() <= 1));
    let shared = video(&latest, "a-shared");
    assert_eq!(shared.metrics.len(), 1);
    assert_eq!(shared.metrics[0].stat_date, day(7));
    assert_eq!(
        shared.metrics[0].play_count, None,
        "最新空值不得回补旧的非空快照"
    );
    assert_eq!(shared.latest_play_count, None);
    for row in &latest {
        for point in &row.metrics {
            assert_eq!(point.play_increment, None);
            assert_eq!(point.like_increment, None);
            assert_eq!(point.comment_increment, None);
        }
    }
    assert!(video(&latest, "e-no-metrics").metrics.is_empty());
    let mut latest_paged = Vec::new();
    for offset in [0, 2, 4, 6] {
        latest_paged.extend(
            list_videos_with_metrics(
                pool,
                query(json!({
                    "content_config_id": primary,
                    "metrics_mode": "latest",
                    "limit": 2,
                    "offset": offset
                }))?,
            )
            .await?,
        );
    }
    assert_eq!(
        serde_json::to_value(latest_paged)?,
        serde_json::to_value(&latest)?,
        "最新快照模式的后续分页也必须保持完整与一致顺序"
    );
    let latest_range = list_videos_with_metrics(
        pool,
        query(json!({"content_config_id": primary, "metrics_mode": "latest", "date_from": "2026-10-03", "date_to": "2026-10-06"}))?,
    )
    .await?;
    assert_eq!(latest_range.len(), 3);
    let shared = video(&latest_range, "a-shared");
    assert_eq!(shared.metrics.len(), 1);
    assert_eq!(shared.metrics[0].stat_date, day(6));
    assert_eq!(shared.latest_play_count, Some(10));
    assert_eq!(shared.metrics[0].play_increment, None);
    assert!(video(&latest_range, "e-no-metrics").metrics.is_empty());

    let summary = video_summary(
        pool,
        query(json!({"content_config_id": primary, "video_id": "a-shared", "date_from": "2026-10-03", "date_to": "2026-10-06"}))?,
    )
    .await?;
    assert_eq!(
        summary.play_count, 80,
        "既有汇总必须保持逐快照非负增长口径，不能改成最新总量差"
    );
    assert_eq!(summary.like_count, 7);
    assert_eq!(summary.comment_count, 2);
    assert_eq!(summary.content_count, 1);
    assert_eq!(summary.author_count, 1);
    Ok(())
}

/// 仅使用显式指定的本机 PostgreSQL；不加载项目 .env，不访问生产数据库。
#[tokio::test]
async fn video_history_and_latest_queries_preserve_contracts() -> anyhow::Result<()> {
    let Ok(database_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL 未配置，跳过视频查询 PostgreSQL 集成测试");
        return Ok(());
    };
    let parsed = url::Url::parse(&database_url)?;
    anyhow::ensure!(
        matches!(
            parsed.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        ),
        "视频查询回归测试只允许连接本机 TEST_DATABASE_URL"
    );
    let options = PgConnectOptions::from_str(&database_url)?;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await?;
    let schema = format!(
        "video_query_test_{}_{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await?;
    let result = AssertUnwindSafe(contracts(&pool)).catch_unwind().await;
    pool.close().await;
    let cleanup = sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await;
    admin.close().await;
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    cleanup?;
    Ok(())
}
