use chrono::{DateTime, Duration, NaiveDate, Utc};
use futures::FutureExt;
use lark_exp::server::error::ApiError;
use lark_exp::server::live_replay::find_replay_url;
use lark_exp::server::login::{AuthenticatedSession, ProjectPermission};
use lark_exp::server::query::{
    OperationalContentQuery, PageQuery, list_live_sessions, list_live_sessions_v2,
};
use lark_exp::server::temporary_access::{
    CreateTemporaryTokenRequest, UpdateTemporaryTokenRequest, authenticate_token, create_token,
    list_tokens, revoke_token, update_token_uids,
};
use lark_exp::server::temporary_query::{
    TemporaryDataQuery, lives_daily, lives_latest, videos_daily, videos_latest,
};
use salvo::http::StatusCode;
use salvo::prelude::{Depot, Request, Response, Writer};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::borrow::Cow;
use std::panic::AssertUnwindSafe;
use std::str::FromStr;

fn manager(is_default_app: bool, project_id: i64) -> AuthenticatedSession {
    AuthenticatedSession {
        session_id: "temporary-access-test-session".to_owned(),
        union_id: "temporary-access-test-union".to_owned(),
        open_id: "temporary-access-test-open".to_owned(),
        user_name: "集成测试管理员".to_owned(),
        avatar_url: None,
        feishu_app_id: (!is_default_app).then_some(1),
        is_default_app,
        expires_at: Utc::now() + Duration::hours(1),
        project_permissions: vec![ProjectPermission {
            project_id,
            can_view: true,
            can_manage: true,
        }],
    }
}

fn token_request(project_id: i64) -> CreateTemporaryTokenRequest {
    CreateTemporaryTokenRequest {
        project_id,
        uids: vec![
            " author-a ".to_owned(),
            "author-b".to_owned(),
            "author-a".to_owned(),
        ],
        expires_in: Some(3600),
        never_expires: false,
        remark: Some(" 指定作者的临时访问 ".to_owned()),
    }
}

fn non_expiring_request(project_id: i64) -> CreateTemporaryTokenRequest {
    CreateTemporaryTokenRequest {
        expires_in: None,
        never_expires: true,
        ..token_request(project_id)
    }
}

fn checked<T>(result: Result<T, ApiError>) -> anyhow::Result<T> {
    result.map_err(|error| anyhow::anyhow!("{error:?}"))
}

async fn assert_status<T>(result: Result<T, ApiError>, expected: StatusCode) {
    let error = result.err().expect("请求应被拒绝");
    let mut response = Response::new();
    error
        .write(&mut Request::new(), &mut Depot::new(), &mut response)
        .await;
    assert_eq!(response.status_code, Some(expected));
}

fn day_one() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()
}

fn day_one_filter() -> TemporaryDataQuery {
    TemporaryDataQuery {
        date_from: Some(day_one()),
        date_to: Some(day_one()),
        ..Default::default()
    }
}

struct PeriodFixture {
    period_id: i64,
    video_config_id: i64,
    live_config_id: i64,
    video_source_id: i64,
    live_source_id: i64,
}

async fn project(pool: &PgPool, key: &str) -> anyhow::Result<i64> {
    let id = sqlx::query_scalar(
        "INSERT INTO xingtu_project (project_key, display_name, notification_receive_id) VALUES ($1, $1, 'temporary-test-chat') RETURNING project_id",
    )
    .bind(key)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO xingtu_project_account (xingtu_account_id, project_id, is_default) VALUES ($1, $2, true)",
    )
    .bind(key)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(id)
}

async fn period(
    pool: &PgPool,
    project_id: i64,
    account: &str,
    name: &str,
) -> anyhow::Result<PeriodFixture> {
    let period_id = sqlx::query_scalar(
        "INSERT INTO xingtu_activity_period (project_id, xingtu_account_id, period, period_code, task_month, bitable_url) VALUES ($1, $2, $3, $3, DATE '2026-10-01', 'https://example.test/base') RETURNING activity_period_id",
    )
    .bind(project_id)
    .bind(account)
    .bind(name)
    .fetch_one(pool)
    .await?;
    let mut config_ids = Vec::new();
    let mut source_ids = Vec::new();
    for content_type in ["video", "live"] {
        let config_id = sqlx::query_scalar(
            "INSERT INTO xingtu_activity_content_config (activity_period_id, content_type, xingtu_task_id, main_table_id) VALUES ($1, $2::xingtu_content_type, $3, 'temporary-test-main') RETURNING content_config_id",
        )
        .bind(period_id)
        .bind(content_type)
        .bind(format!("{name}-{content_type}"))
        .fetch_one(pool)
        .await?;
        let source_id = sqlx::query_scalar(
            "INSERT INTO xingtu_feishu_source (content_config_id, content_type, feishu_sheet_url, trigger_type, stat_date) VALUES ($1, $2::xingtu_content_type, $3, 'manual', DATE '2026-10-01') RETURNING feishu_source_id",
        )
        .bind(config_id)
        .bind(content_type)
        .bind(format!("https://example.test/{name}/{content_type}"))
        .fetch_one(pool)
        .await?;
        config_ids.push(config_id);
        source_ids.push(source_id);
    }
    Ok(PeriodFixture {
        period_id,
        video_config_id: config_ids[0],
        live_config_id: config_ids[1],
        video_source_id: source_ids[0],
        live_source_id: source_ids[1],
    })
}

async fn fixture_data(
    pool: &PgPool,
    primary: &PeriodFixture,
    second: &PeriodFixture,
    other: &PeriodFixture,
) -> anyhow::Result<()> {
    for fixture in [primary, second, other] {
        sqlx::query(
            r#"INSERT INTO video_content (
                content_config_id, first_feishu_source_id, video_id, publish_time, author_uid, title, audit_extra,
                relevance_review, award_level, award_amount, submit_org_id, submit_org_name,
                latest_video_url, latest_video_url_updated_at, first_seen_at, created_at, updated_at
            ) VALUES (
                $1, $2, 'video-a', TIMESTAMP '2026-10-01 10:00:00', 'author-a', '作者甲视频', '{"key":"private-audit-key","visible":true}',
                '相关', 2, 1234567890123456.78, 'test-org-id', '测试投稿机构',
                'https://example.test/video-a', TIMESTAMPTZ '2026-10-03 15:00:00+08',
                TIMESTAMPTZ '2026-10-01 10:00:00+08', TIMESTAMPTZ '2026-10-01 10:01:00+08', TIMESTAMPTZ '2026-10-03 15:01:00+08'
            )"#,
        )
        .bind(fixture.video_config_id)
        .bind(fixture.video_source_id)
        .execute(pool)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO video_content (content_config_id, video_id, publish_time, author_uid)
        VALUES ($1, 'video-b', TIMESTAMP '2026-10-01 23:59:59.999999', 'author-b'),
               ($1, 'video-c', TIMESTAMP '2026-10-01 12:00:00', 'author-c'),
               ($1, 'video-without-metrics', TIMESTAMP '2026-10-01 15:00:00', 'author-a')"#,
    )
    .bind(primary.video_config_id)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO video_daily_metric (content_config_id, feishu_source_id, stat_date, video_id, play_count, component_click_count)
        VALUES ($1, $2, DATE '2026-10-01', 'video-a', 100, 1),
               ($1, $2, DATE '2026-10-02', 'video-a', 250, 25),
               ($1, $2, DATE '2026-10-01', 'video-b', 200, 2),
               ($1, $2, DATE '2026-10-01', 'video-c', 9999, 99)"#,
    )
    .bind(primary.video_config_id)
    .bind(primary.video_source_id)
    .execute(pool)
    .await?;
    for (fixture, value) in [(second, 90_i64), (other, 900_000_i64)] {
        sqlx::query(
            "INSERT INTO video_daily_metric (content_config_id, feishu_source_id, stat_date, video_id, play_count) VALUES ($1, $2, DATE '2026-10-01', 'video-a', $3)",
        )
        .bind(fixture.video_config_id)
        .bind(fixture.video_source_id)
        .bind(value)
        .execute(pool)
        .await?;
    }
    sqlx::query(
        r#"INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, anchor_uid, live_exposure_pv, cumulative_viewer_count, acu, pcu, audit_extra, award_amount, live_url, live_url_updated_at, first_seen_at, created_at, updated_at)
        VALUES ($1, $2, 'live-a1', TIMESTAMP '2026-10-01 10:00:00', 'author-a', 100, 99999, 5, 10, '{"key":"private-audit-key","visible":true}', 100.01, 'https://example.test/live-a1', TIMESTAMPTZ '2026-10-03 15:00:00+08', TIMESTAMPTZ '2026-10-01 10:00:00+08', TIMESTAMPTZ '2026-10-01 10:01:00+08', TIMESTAMPTZ '2026-10-03 15:01:00+08'),
               ($1, $2, 'live-a2', TIMESTAMP '2026-10-01 23:59:59.999999', 'author-a', 300, 99999, 15, 30, '{}', 200.02, NULL, NULL, now(), now(), now()),
               ($1, $2, 'live-b', TIMESTAMP '2026-10-02 00:00:00', 'author-b', 200, 99999, 20, 40, '{}', 9.99, NULL, NULL, now(), now(), now()),
               ($1, $2, 'live-c', TIMESTAMP '2026-10-01 12:00:00', 'author-c', 9999, 99999, 99, 99, '{}', 9999.99, NULL, NULL, now(), now(), now())"#,
    )
    .bind(primary.live_config_id)
    .bind(primary.live_source_id)
    .execute(pool)
    .await?;
    for (fixture, pv) in [(second, 50_i64), (other, 900_000_i64)] {
        sqlx::query(
            "INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, anchor_uid, live_exposure_pv, acu, pcu, award_amount) VALUES ($1, $2, 'live-a1', TIMESTAMP '2026-10-01 11:00:00', 'author-a', $3, 25, 35, 50.03)",
        )
        .bind(fixture.live_config_id)
        .bind(fixture.live_source_id)
        .bind(pv)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// 用真实 PostgreSQL 验证查询及 JSON 契约；计算仅模拟前端消费方式。
async fn live_duration_contract(
    pool: &PgPool,
    project_id: i64,
    primary: &PeriodFixture,
    second: &PeriodFixture,
    other: &PeriodFixture,
) -> anyhow::Result<()> {
    let samples = [
        ("00123", Some(100.0), Some(60_i64)),
        ("00123", Some(10.0), Some(540)),
        ("invalid", None, Some(60)),
        ("invalid", Some(100.0), None),
        ("invalid", Some(100.0), Some(0)),
        ("zero", Some(0.0), Some(60)),
    ];
    for (index, (uid, acu, duration)) in samples.iter().enumerate() {
        sqlx::query(
            "INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, anchor_uid, acu, live_duration_seconds, last_seen_at) VALUES ($1, $2, $3, TIMESTAMP '2026-10-05 23:59:59.999999', $4, $5, $6, TIMESTAMPTZ '2027-01-01 00:00:00+08' + $7 * interval '1 second')",
        )
        .bind(primary.live_config_id)
        .bind(primary.live_source_id)
        .bind(format!("duration-{index}"))
        .bind(uid)
        .bind(acu)
        .bind(duration)
        .bind(index as f64)
        .execute(pool)
        .await?;
    }
    // 同一天、同 UID 的其他期次和其他项目不能进入筛选结果。
    for fixture in [second, other] {
        sqlx::query("INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, anchor_uid, acu, live_duration_seconds) VALUES ($1, $2, 'duration-foreign', TIMESTAMP '2026-10-05 12:00:00', '00123', 999, 999)")
            .bind(fixture.live_config_id)
            .bind(fixture.live_source_id)
            .execute(pool)
            .await?;
    }
    for (offset, (_, acu, duration)) in samples.iter().rev().enumerate() {
        let page = list_live_sessions(
            pool,
            PageQuery {
                limit: Some(1),
                offset: Some(offset as i64),
            },
        )
        .await?;
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].acu, *acu);
        assert_eq!(page[0].live_duration_seconds, *duration);
        let json = serde_json::to_value(&page[0])?;
        assert_eq!(json["live_duration_seconds"], json!(duration));
    }
    let filters = OperationalContentQuery {
        activity_period_id: Some(primary.period_id),
        content_config_id: Some(primary.live_config_id),
        date_from: NaiveDate::from_ymd_opt(2026, 10, 5),
        date_to: NaiveDate::from_ymd_opt(2026, 10, 5),
        limit: Some(1),
        ..Default::default()
    };
    let mut cursor = None;
    let mut rows = Vec::new();
    loop {
        let page = list_live_sessions_v2(
            pool,
            OperationalContentQuery {
                cursor: cursor.clone(),
                ..filters.clone()
            },
        )
        .await?;
        assert_eq!(page.meta.total, samples.len() as i64);
        rows.extend(page.data);
        if !page.meta.has_more {
            assert!(page.meta.next_cursor.is_none());
            break;
        }
        assert!(page.meta.next_cursor.is_some());
        assert_ne!(page.meta.next_cursor, cursor);
        cursor = page.meta.next_cursor;
    }
    assert_eq!(rows.len(), samples.len());
    for (row, (uid, acu, duration)) in rows.iter().zip(samples.iter().rev()) {
        assert_eq!(row.content_config_id, primary.live_config_id);
        assert_eq!(row.anchor_uid.as_deref(), Some(*uid));
        assert_eq!(row.acu, *acu);
        assert_eq!(
            serde_json::to_value(row)?["live_duration_seconds"],
            json!(duration)
        );
    }
    let frontend_weighted_acu = |uid: &str| {
        let (sum, seconds) = rows
            .iter()
            .filter(|row| row.anchor_uid.as_deref() == Some(uid))
            .filter_map(|row| Some((row.acu?, row.live_duration_seconds?)))
            .filter(|(_, duration)| *duration > 0)
            .fold((0.0, 0_i64), |(sum, seconds), (acu, duration)| {
                (sum + acu * duration as f64, seconds + duration)
            });
        (seconds > 0).then(|| sum / seconds as f64)
    };
    assert_eq!(frontend_weighted_acu("00123"), Some(19.0));
    assert_eq!(frontend_weighted_acu("zero"), Some(0.0));
    assert_eq!(frontend_weighted_acu("invalid"), None);
    assert_eq!(frontend_weighted_acu("missing"), None);
    let mismatch = list_live_sessions_v2(
        pool,
        OperationalContentQuery {
            activity_period_id: Some(second.period_id),
            ..filters.clone()
        },
    )
    .await?;
    assert_eq!(mismatch.meta.total, 0);

    let uids = vec!["00123".to_owned(), "invalid".to_owned(), "zero".to_owned()];
    for offset in 0..samples.len() {
        let page = checked(
            lives_latest(
                pool,
                project_id,
                &uids,
                TemporaryDataQuery {
                    activity_period_id: Some(primary.period_id),
                    date_from: filters.date_from,
                    date_to: filters.date_to,
                    limit: Some(1),
                    offset: Some(offset as i64),
                    ..Default::default()
                },
            )
            .await,
        )?;
        assert_eq!(page.meta.total, samples.len() as i64);
        let row = &page.data[0];
        let index = row
            .content
            .live_room_id
            .strip_prefix("duration-")
            .unwrap()
            .parse::<usize>()?;
        assert_eq!(row.content.content_config_id, primary.live_config_id);
        assert_eq!(row.content.acu, samples[index].1);
        assert_eq!(
            serde_json::to_value(row)?["live_duration_seconds"],
            json!(samples[index].2)
        );
    }
    Ok(())
}

async fn live_replay_contract(
    pool: &PgPool,
    primary: &PeriodFixture,
    second: &PeriodFixture,
) -> anyhow::Result<()> {
    let room = "00001234567890123456789";
    for (fixture, url, seen) in [
        (
            primary,
            Some("https://www.xingtu.cn/player?code=older%2Bcode"),
            "2026-10-10 10:00:00+08",
        ),
        (second, None, "2026-10-10 11:00:00+08"),
    ] {
        sqlx::query("INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, live_url, last_seen_at) VALUES ($1, $2, $3, TIMESTAMP '2026-10-10 10:00:00', $4, $5::text::timestamptz)")
            .bind(fixture.live_config_id).bind(fixture.live_source_id).bind(room).bind(url).bind(seen).execute(pool).await?;
    }
    assert_eq!(find_replay_url(pool, "absent-room", None).await?, None);
    assert_eq!(
        find_replay_url(pool, room, None).await?,
        None,
        "最新记录为空，不应回退旧链接"
    );
    assert_eq!(
        find_replay_url(pool, room, Some(primary.live_config_id))
            .await?
            .as_deref(),
        Some("https://www.xingtu.cn/player?code=older%2Bcode")
    );
    sqlx::query("UPDATE live_session SET live_url = 'https://www.xingtu.cn/player?code=' WHERE content_config_id = $1 AND live_room_id = $2")
        .bind(second.live_config_id).bind(room).execute(pool).await?;
    assert_eq!(find_replay_url(pool, room, None).await?, None);
    let latest = "https://www.xingtu.cn/player?code=new%2Bcode&signature=a%2Fb";
    sqlx::query(
        "UPDATE live_session SET live_url = $1 WHERE content_config_id = $2 AND live_room_id = $3",
    )
    .bind(latest)
    .bind(second.live_config_id)
    .bind(room)
    .execute(pool)
    .await?;
    assert_eq!(
        find_replay_url(pool, room, None).await?.as_deref(),
        Some(latest)
    );
    let cache = lark_exp::server::cache::QueryCache::new(pool.clone());
    let cached: Option<String> = cache
        .get_or_try_insert("replay-regression".to_owned(), || {
            find_replay_url(pool, room, None)
        })
        .await?;
    assert_eq!(cached.as_deref(), Some(latest));
    sqlx::query("UPDATE live_session SET live_url = NULL WHERE content_config_id = $1 AND live_room_id = $2")
        .bind(second.live_config_id).bind(room).execute(pool).await?;
    let cached: Option<String> = cache
        .get_or_try_insert("replay-regression".to_owned(), || {
            find_replay_url(pool, room, None)
        })
        .await?;
    assert_eq!(cached.as_deref(), Some(latest));
    cache.invalidate_all_shared().await?;
    let refreshed: Option<String> = cache
        .get_or_try_insert("replay-regression".to_owned(), || {
            find_replay_url(pool, room, None)
        })
        .await?;
    assert_eq!(refreshed, None);
    let index: String = sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'idx_live_session_room_latest'").fetch_one(pool).await?;
    assert!(index.contains("live_room_id, last_seen_at DESC, content_config_id DESC"));
    Ok(())
}

async fn expiry_contract(
    pool: &PgPool,
    migrations: &Migrator,
    main_user: &AuthenticatedSession,
    project_id: i64,
) -> anyhow::Result<()> {
    let maximum = checked(
        create_token(
            pool,
            main_user,
            CreateTemporaryTokenRequest {
                expires_in: Some(180 * 86_400),
                ..token_request(project_id)
            },
        )
        .await,
    )?;
    assert_eq!(
        maximum.status.expires_at.unwrap() - maximum.status.created_at,
        Duration::days(180)
    );
    assert!(authenticate_token(pool, &maximum.token).await.is_ok());
    assert_status(
        create_token(
            pool,
            main_user,
            CreateTemporaryTokenRequest {
                expires_in: Some(180 * 86_400 + 1),
                ..token_request(project_id)
            },
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_status(
        create_token(
            pool,
            main_user,
            CreateTemporaryTokenRequest {
                never_expires: true,
                ..token_request(project_id)
            },
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;

    let permanent = checked(create_token(pool, main_user, non_expiring_request(project_id)).await)?;
    assert!(permanent.status.expires_at.is_none());
    assert!(serde_json::to_value(&permanent)?["expires_at"].is_null());
    sqlx::query("UPDATE temporary_access_token SET created_at = now() - interval '181 days' WHERE token_id = $1")
        .bind(permanent.status.token_id)
        .execute(pool)
        .await?;
    let scope = checked(authenticate_token(pool, &permanent.token).await)?;
    assert!(scope.expires_at.is_none());
    assert_eq!(scope.project_id, project_id);
    assert_eq!(scope.uids, ["author-a", "author-b"]);
    assert!(serde_json::to_value(&scope)?["expires_at"].is_null());
    assert_eq!(
        checked(
            videos_latest(
                pool,
                scope.project_id,
                &scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        4
    );
    assert_eq!(
        checked(
            videos_daily(
                pool,
                scope.project_id,
                &scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        4
    );
    assert_eq!(
        checked(
            lives_latest(
                pool,
                scope.project_id,
                &scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        4
    );
    assert_eq!(
        checked(
            lives_daily(
                pool,
                scope.project_id,
                &scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        2
    );
    let listed =
        checked(list_tokens(pool, main_user, Some(project_id), PageQuery::default()).await)?;
    assert!(
        listed
            .iter()
            .find(|token| token.token_id == scope.token_id)
            .unwrap()
            .expires_at
            .is_none()
    );
    let revoked = checked(revoke_token(pool, scope.token_id, main_user).await)?;
    assert!(revoked.expires_at.is_none());
    assert_status(
        authenticate_token(pool, &permanent.token).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;

    let rollback_token =
        checked(create_token(pool, main_user, non_expiring_request(project_id)).await)?;
    sqlx::query("UPDATE temporary_access_token SET created_at = now() - interval '181 days' WHERE token_id = $1")
        .bind(rollback_token.status.token_id)
        .execute(pool)
        .await?;
    migrations.undo(pool, 20_261_012_000_100).await?;
    let fallback_matches: bool = sqlx::query_scalar(
        "SELECT expires_at = created_at + interval '180 days' FROM temporary_access_token WHERE token_id = $1",
    )
    .bind(rollback_token.status.token_id)
    .fetch_one(pool)
    .await?;
    assert!(fallback_matches);
    assert_status(
        authenticate_token(pool, &rollback_token.token).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let null_error =
        sqlx::query("UPDATE temporary_access_token SET expires_at = NULL WHERE token_id = $1")
            .bind(rollback_token.status.token_id)
            .execute(pool)
            .await
            .expect_err("回滚后 expires_at 应恢复 NOT NULL");
    assert_eq!(
        null_error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23502")
    );
    let check_error = sqlx::query(
        "UPDATE temporary_access_token SET expires_at = created_at WHERE token_id = $1",
    )
    .bind(rollback_token.status.token_id)
    .execute(pool)
    .await
    .expect_err("回滚后到期时间仍应晚于创建时间");
    assert_eq!(
        check_error
            .as_database_error()
            .and_then(|error| error.code())
            .as_deref(),
        Some("23514")
    );
    migrations.run(pool).await?;
    let after_upgrade =
        checked(create_token(pool, main_user, non_expiring_request(project_id)).await)?;
    assert!(after_upgrade.status.expires_at.is_none());
    assert!(
        checked(authenticate_token(pool, &after_upgrade.token).await)?
            .expires_at
            .is_none()
    );
    Ok(())
}

async fn contract(pool: &PgPool) -> anyhow::Result<()> {
    let migrations = sqlx::migrate!("./migrations");
    let migrations = Migrator {
        // 该历史维护脚本硬编码扫描 public；测试 schema 内无需修复已有序列。
        // 跳过它可防止修改同一测试库中其他 schema 的序列。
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
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('temporary_access_token') IS NOT NULL")
            .fetch_one(pool)
            .await?
    );
    migrations.undo(pool, 20_260_920_000_100).await?;
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT to_regclass('temporary_access_token') IS NULL")
            .fetch_one(pool)
            .await?
    );
    migrations.run(pool).await?;
    let project_id = project(pool, "temporary-primary").await?;
    let other_project_id = project(pool, "temporary-other").await?;
    let primary = period(pool, project_id, "temporary-primary", "primary-first").await?;
    let second = period(pool, project_id, "temporary-primary", "primary-second").await?;
    let other = period(pool, other_project_id, "temporary-other", "other-first").await?;
    fixture_data(pool, &primary, &second, &other).await?;

    let main_user = manager(true, project_id);
    let secondary_user = manager(false, project_id);
    assert_status(
        create_token(pool, &secondary_user, token_request(project_id)).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let created = checked(create_token(pool, &main_user, token_request(project_id)).await)?;
    assert_eq!(created.status.uids, ["author-a", "author-b"]);
    assert_eq!(created.status.remark.as_deref(), Some("指定作者的临时访问"));
    let stored_hash: Vec<u8> =
        sqlx::query_scalar("SELECT token_hash FROM temporary_access_token WHERE token_id = $1")
            .bind(created.status.token_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(
        stored_hash.as_slice(),
        Sha256::digest(created.token.as_bytes()).as_slice()
    );
    let listed =
        checked(list_tokens(pool, &main_user, Some(project_id), PageQuery::default()).await)?;
    let listed_json = serde_json::to_value(&listed)?;
    assert_eq!(listed.len(), 1);
    assert!(listed_json[0].get("token").is_none());
    assert!(listed_json[0].get("token_hash").is_none());
    assert!(!listed_json.to_string().contains(&created.token));
    assert_status(
        list_tokens(pool, &secondary_user, None, PageQuery::default()).await,
        StatusCode::FORBIDDEN,
    )
    .await;

    let scope = checked(authenticate_token(pool, &created.token).await)?;
    assert_eq!(scope.project_id, project_id);
    assert_eq!(scope.uids, ["author-a", "author-b"]);
    let latest =
        checked(videos_latest(pool, scope.project_id, &scope.uids, day_one_filter()).await)?;
    assert_eq!(latest.meta.total, 4);
    assert_eq!(latest.data.len(), 4);
    assert!(latest.data.iter().all(|video| {
        video
            .content
            .author_uid
            .as_ref()
            .is_some_and(|uid| scope.uids.contains(uid))
    }));
    assert!(
        latest
            .data
            .iter()
            .all(|video| video.content.content_config_id != other.video_config_id)
    );
    let a = latest
        .data
        .iter()
        .find(|video| {
            video.content.video_id == "video-a"
                && video.content.content_config_id == primary.video_config_id
        })
        .unwrap();
    let metric = a.content.latest_metric.as_ref().unwrap();
    assert_eq!(metric.play_count, Some(250));
    assert_eq!(metric.component_click_count, Some(25));
    assert_eq!(
        metric.stat_date,
        NaiveDate::from_ymd_opt(2026, 10, 2).unwrap()
    );
    assert_eq!(a.content.audit_extra, json!({"visible": true}));
    assert_eq!(a.activity_period_id, primary.period_id);
    assert_eq!(a.relevance_review.as_deref(), Some("相关"));
    assert_eq!(a.award_level, Some(2));
    assert_eq!(a.award_amount.as_deref(), Some("1234567890123456.78"));
    assert_eq!(a.submit_org_id.as_deref(), Some("test-org-id"));
    assert_eq!(a.submit_org_name.as_deref(), Some("测试投稿机构"));
    assert_eq!(
        a.latest_video_url.as_deref(),
        Some("https://example.test/video-a")
    );
    let url_updated_at =
        DateTime::parse_from_rfc3339("2026-10-03T15:00:00+08:00")?.with_timezone(&Utc);
    let first_seen_at =
        DateTime::parse_from_rfc3339("2026-10-01T10:00:00+08:00")?.with_timezone(&Utc);
    let created_at = DateTime::parse_from_rfc3339("2026-10-01T10:01:00+08:00")?.with_timezone(&Utc);
    let updated_at = DateTime::parse_from_rfc3339("2026-10-03T15:01:00+08:00")?.with_timezone(&Utc);
    assert_eq!(a.latest_video_url_updated_at, Some(url_updated_at));
    assert_eq!(a.first_seen_at, first_seen_at);
    assert_eq!(a.created_at, created_at);
    assert_eq!(a.updated_at, updated_at);
    let video_json = serde_json::to_value(a)?;
    assert!(video_json.get("content").is_none());
    assert_eq!(video_json["video_id"], "video-a");
    assert_eq!(video_json["award_amount"], "1234567890123456.78");
    assert_eq!(video_json["latest_metric"]["play_count"], 250);
    assert_eq!(video_json["audit_extra"], json!({"visible": true}));
    assert!(
        latest
            .data
            .iter()
            .find(|video| video.content.video_id == "video-without-metrics")
            .unwrap()
            .content
            .latest_metric
            .is_none()
    );
    let paged = checked(
        videos_latest(
            pool,
            scope.project_id,
            &scope.uids,
            TemporaryDataQuery {
                limit: Some(1),
                ..Default::default()
            },
        )
        .await,
    )?;
    assert_eq!(paged.meta.total, 4);
    assert_eq!(paged.data.len(), 1);
    assert!(paged.meta.has_more);
    assert_eq!(paged.meta.next_offset, Some(1));

    let daily = checked(
        videos_daily(
            pool,
            scope.project_id,
            &scope.uids,
            TemporaryDataQuery::default(),
        )
        .await,
    )?;
    assert_eq!(daily.meta.total, 4);
    assert!(
        daily
            .data
            .iter()
            .all(|video| video.content_config_id != other.video_config_id)
    );
    let first_day =
        checked(videos_daily(pool, scope.project_id, &scope.uids, day_one_filter()).await)?;
    assert_eq!(first_day.meta.total, 3);
    let first_a = first_day
        .data
        .iter()
        .find(|video| {
            video.video_id == "video-a" && video.content_config_id == primary.video_config_id
        })
        .unwrap();
    assert_eq!(first_a.metric.play_count, Some(100));
    assert_eq!(first_a.metric.stat_date, day_one());
    assert_eq!(first_a.activity_period_id, primary.period_id);
    assert_eq!(first_a.relevance_review, a.relevance_review);
    assert_eq!(first_a.award_level, a.award_level);
    assert_eq!(first_a.award_amount, a.award_amount);
    assert_eq!(first_a.submit_org_id, a.submit_org_id);
    assert_eq!(first_a.submit_org_name, a.submit_org_name);
    assert_eq!(first_a.latest_video_url, a.latest_video_url);
    assert_eq!(
        first_a.latest_video_url_updated_at,
        a.latest_video_url_updated_at
    );
    assert_eq!(first_a.first_seen_at, first_seen_at);
    assert_eq!(first_a.created_at, created_at);
    assert_eq!(first_a.updated_at, updated_at);
    let daily_video_json = serde_json::to_value(first_a)?;
    assert_eq!(daily_video_json["award_amount"], "1234567890123456.78");
    assert_eq!(daily_video_json["metric"]["play_count"], 100);
    let period_query = TemporaryDataQuery {
        activity_period_id: Some(second.period_id),
        ..Default::default()
    };
    let second_period =
        checked(videos_latest(pool, scope.project_id, &scope.uids, period_query).await)?;
    assert_eq!(second_period.meta.total, 1);
    assert_eq!(
        second_period.data[0]
            .content
            .latest_metric
            .as_ref()
            .unwrap()
            .play_count,
        Some(90)
    );

    let live = checked(
        lives_latest(
            pool,
            scope.project_id,
            &scope.uids,
            TemporaryDataQuery::default(),
        )
        .await,
    )?;
    assert_eq!(live.meta.total, 4);
    assert!(
        live.data
            .iter()
            .all(|row| row.content.content_config_id != other.live_config_id)
    );
    assert!(live.data.iter().all(|row| {
        row.content
            .anchor_uid
            .as_ref()
            .is_some_and(|uid| scope.uids.contains(uid))
    }));
    let live_a = live
        .data
        .iter()
        .find(|row| {
            row.content.live_room_id == "live-a1"
                && row.content.content_config_id == primary.live_config_id
        })
        .unwrap();
    assert_eq!(live_a.content.audit_extra, json!({"visible": true}));
    assert_eq!(live_a.activity_period_id, primary.period_id);
    assert_eq!(live_a.award_amount.as_deref(), Some("100.01"));
    assert_eq!(
        live_a.live_url.as_deref(),
        Some("https://example.test/live-a1")
    );
    assert_eq!(live_a.live_url_updated_at, Some(url_updated_at));
    assert_eq!(live_a.first_seen_at, first_seen_at);
    assert_eq!(live_a.created_at, created_at);
    assert_eq!(live_a.updated_at, updated_at);
    let live_json = serde_json::to_value(live_a)?;
    assert!(live_json.get("content").is_none());
    assert_eq!(live_json["live_room_id"], "live-a1");
    assert_eq!(live_json["award_amount"], "100.01");
    assert_eq!(live_json["audit_extra"], json!({"visible": true}));
    let live_first_day =
        checked(lives_latest(pool, scope.project_id, &scope.uids, day_one_filter()).await)?;
    assert_eq!(live_first_day.meta.total, 3);
    let daily_live =
        checked(lives_daily(pool, scope.project_id, &scope.uids, day_one_filter()).await)?;
    assert_eq!(daily_live.meta.total, 1);
    assert_eq!(daily_live.data[0].anchor_uid, "author-a");
    assert_eq!(daily_live.data[0].stat_date, day_one());
    assert_eq!(daily_live.data[0].live_session_count, 3);
    assert_eq!(daily_live.data[0].live_exposure_pv, 450);
    assert_eq!(daily_live.data[0].acu, Some(15.0));
    assert_eq!(daily_live.data[0].pcu, Some(35));
    assert_eq!(daily_live.data[0].award_amount, "350.06");
    assert_eq!(
        serde_json::to_value(&daily_live.data[0])?["award_amount"],
        "350.06"
    );

    let only_b = || TemporaryDataQuery {
        uid: Some(" author-b ".to_owned()),
        ..Default::default()
    };
    assert_eq!(
        checked(videos_latest(pool, scope.project_id, &scope.uids, only_b()).await)?
            .meta
            .total,
        1
    );
    assert_eq!(
        checked(videos_daily(pool, scope.project_id, &scope.uids, only_b()).await)?
            .meta
            .total,
        1
    );
    assert_eq!(
        checked(lives_latest(pool, scope.project_id, &scope.uids, only_b()).await)?
            .meta
            .total,
        1
    );
    assert_eq!(
        checked(lives_daily(pool, scope.project_id, &scope.uids, only_b()).await)?
            .meta
            .total,
        1
    );
    let primary_live_day = checked(
        lives_daily(
            pool,
            scope.project_id,
            &scope.uids,
            TemporaryDataQuery {
                activity_period_id: Some(primary.period_id),
                ..day_one_filter()
            },
        )
        .await,
    )?;
    assert_eq!(primary_live_day.data[0].live_session_count, 2);
    assert_eq!(primary_live_day.data[0].live_exposure_pv, 400);
    assert_eq!(primary_live_day.data[0].acu, Some(10.0));
    assert_eq!(primary_live_day.data[0].award_amount, "300.03");

    let outside_uid = || TemporaryDataQuery {
        uid: Some("author-c".to_owned()),
        ..Default::default()
    };
    assert_status(
        videos_latest(pool, scope.project_id, &scope.uids, outside_uid()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        videos_daily(pool, scope.project_id, &scope.uids, outside_uid()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_latest(pool, scope.project_id, &scope.uids, outside_uid()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_daily(pool, scope.project_id, &scope.uids, outside_uid()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let outside_period = || TemporaryDataQuery {
        activity_period_id: Some(other.period_id),
        ..Default::default()
    };
    assert_status(
        videos_latest(pool, scope.project_id, &scope.uids, outside_period()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        videos_daily(pool, scope.project_id, &scope.uids, outside_period()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_latest(pool, scope.project_id, &scope.uids, outside_period()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_daily(pool, scope.project_id, &scope.uids, outside_period()).await,
        StatusCode::FORBIDDEN,
    )
    .await;

    let updated_uids = || UpdateTemporaryTokenRequest {
        uids: vec![" author-c ".to_owned(), "author-c".to_owned()],
    };
    assert_status(
        update_token_uids(pool, scope.token_id, &secondary_user, updated_uids()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let updated =
        checked(update_token_uids(pool, scope.token_id, &main_user, updated_uids()).await)?;
    assert_eq!(updated.uids, ["author-c"]);
    assert_eq!(updated.project_id, created.status.project_id);
    assert_eq!(updated.expires_at, created.status.expires_at);
    assert_eq!(updated.created_at, created.status.created_at);
    assert_eq!(updated.token_prefix, created.status.token_prefix);
    assert_eq!(updated.revoked_at, created.status.revoked_at);
    let hash_after_update: Vec<u8> =
        sqlx::query_scalar("SELECT token_hash FROM temporary_access_token WHERE token_id = $1")
            .bind(scope.token_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(hash_after_update, stored_hash);
    let updated_scope = checked(authenticate_token(pool, &created.token).await)?;
    assert_eq!(updated_scope.token_id, scope.token_id);
    assert_eq!(updated_scope.uids, ["author-c"]);
    assert_eq!(updated_scope.project_id, scope.project_id);
    assert_eq!(updated_scope.expires_at, scope.expires_at);
    let old_uid = || TemporaryDataQuery {
        uid: Some("author-a".to_owned()),
        ..Default::default()
    };
    assert_status(
        videos_latest(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            old_uid(),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        videos_daily(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            old_uid(),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_latest(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            old_uid(),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_status(
        lives_daily(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            old_uid(),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    let newly_allowed = checked(
        videos_latest(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            TemporaryDataQuery::default(),
        )
        .await,
    )?;
    assert_eq!(newly_allowed.meta.total, 1);
    assert_eq!(newly_allowed.data[0].content.video_id, "video-c");
    assert_eq!(
        checked(
            videos_daily(
                pool,
                updated_scope.project_id,
                &updated_scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        1
    );
    let newly_allowed_live = checked(
        lives_latest(
            pool,
            updated_scope.project_id,
            &updated_scope.uids,
            TemporaryDataQuery::default(),
        )
        .await,
    )?;
    assert_eq!(newly_allowed_live.meta.total, 1);
    assert_eq!(newly_allowed_live.data[0].content.live_room_id, "live-c");
    assert_eq!(
        checked(
            lives_daily(
                pool,
                updated_scope.project_id,
                &updated_scope.uids,
                TemporaryDataQuery::default()
            )
            .await
        )?
        .meta
        .total,
        1
    );
    assert_status(
        update_token_uids(
            pool,
            scope.token_id,
            &main_user,
            UpdateTemporaryTokenRequest { uids: vec![] },
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        checked(authenticate_token(pool, &created.token).await)?.uids,
        ["author-c"]
    );

    assert_status(
        revoke_token(pool, scope.token_id, &secondary_user).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(authenticate_token(pool, &created.token).await.is_ok());
    let revoked = checked(revoke_token(pool, scope.token_id, &main_user).await)?;
    assert!(revoked.revoked_at.is_some());
    assert_eq!(
        revoked.revoked_by_union_id.as_deref(),
        Some(main_user.union_id.as_str())
    );
    let revoked_again = checked(revoke_token(pool, scope.token_id, &main_user).await)?;
    assert_eq!(revoked_again.revoked_at, revoked.revoked_at);
    assert_status(
        authenticate_token(pool, &created.token).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let updated_after_revoke = checked(
        update_token_uids(
            pool,
            scope.token_id,
            &main_user,
            UpdateTemporaryTokenRequest {
                uids: vec!["author-a".to_owned()],
            },
        )
        .await,
    )?;
    assert_eq!(updated_after_revoke.revoked_at, revoked.revoked_at);
    assert_status(
        authenticate_token(pool, &created.token).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let expired = checked(create_token(pool, &main_user, token_request(project_id)).await)?;
    sqlx::query("UPDATE temporary_access_token SET created_at = now() - interval '2 minutes', expires_at = now() - interval '1 minute' WHERE token_id = $1")
        .bind(expired.status.token_id)
        .execute(pool)
        .await?;
    assert_status(
        authenticate_token(pool, &expired.token).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    let forged = format!("tmp_{}", "A".repeat(43));
    assert_status(
        authenticate_token(pool, &forged).await,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    expiry_contract(pool, &migrations, &main_user, project_id).await?;
    live_duration_contract(pool, project_id, &primary, &second, &other).await?;
    live_replay_contract(pool, &primary, &second).await?;
    Ok(())
}

/// 仅连接显式提供的测试数据库；唯一 schema 隔离 migration、数据和其他集成测试。
#[tokio::test]
async fn temporary_token_scope_and_lifecycle_contracts() -> anyhow::Result<()> {
    let Ok(database_url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("TEST_DATABASE_URL 未配置，跳过临时 Token PostgreSQL 集成测试");
        return Ok(());
    };
    let options = PgConnectOptions::from_str(&database_url)?;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await?;
    let schema = format!(
        "temporary_access_test_{}_{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await?;
    let result = AssertUnwindSafe(contract(&pool)).catch_unwind().await;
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
