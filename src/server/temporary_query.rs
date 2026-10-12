use crate::server::audit_extra_query::{
    AuditExtraLiveSessionDto, AuditExtraPageDto, AuditExtraVideoDto, LatestVideoMetricDto,
    live_from_row, page, video_from_row,
};
use crate::server::error::ApiError;
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use salvo::oapi::{ToParameters, ToSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, QueryBuilder, Row, Transaction};

/// 临时访问凭证的数据筛选；所有条件只能收窄凭证中的项目和 UID 范围。
#[derive(Debug, Clone, Default, Deserialize, Serialize, ToParameters, ToSchema)]
#[salvo(parameters(default_parameter_in = Query))]
pub struct TemporaryDataQuery {
    /// 可选活动期次，必须属于凭证授权的主项目。
    pub activity_period_id: Option<i64>,
    /// 可选作者或主播 UID，必须包含在凭证授权的 UID 列表中。
    pub uid: Option<String>,
    /// 北京时间业务日期开始，包含当天。视频 latest 按发布时间，daily 按指标日期。
    pub date_from: Option<NaiveDate>,
    /// 北京时间业务日期结束，包含当天；直播统一按开播日期。
    pub date_to: Option<NaiveDate>,
    /// 默认 50，范围 1..500。
    pub limit: Option<i64>,
    /// 默认 0，必须是非负整数。
    pub offset: Option<i64>,
}

impl TemporaryDataQuery {
    pub fn validate(&self) -> Result<(), ApiError> {
        if self.activity_period_id.is_some_and(|id| id <= 0) {
            return Err(ApiError::bad_request("activity_period_id 必须是正整数"));
        }
        if self.uid.as_deref().is_some_and(|uid| uid.trim().is_empty()) {
            return Err(ApiError::bad_request("uid 不能为空"));
        }
        if self.limit.is_some_and(|limit| !(1..=500).contains(&limit)) {
            return Err(ApiError::bad_request("limit 必须在 1..500 之间"));
        }
        if self.offset.is_some_and(|offset| offset < 0) {
            return Err(ApiError::bad_request("offset 不能小于 0"));
        }
        if let (Some(from), Some(to)) = (self.date_from, self.date_to)
            && from > to
        {
            return Err(ApiError::bad_request("date_from 不能晚于 date_to"));
        }
        if self.date_to.is_some_and(|date| date.succ_opt().is_none()) {
            return Err(ApiError::bad_request("date_to 超出可查询范围"));
        }
        Ok(())
    }

    fn limit(&self) -> i64 {
        self.limit.unwrap_or(50)
    }

    fn offset(&self) -> i64 {
        self.offset.unwrap_or(0)
    }

    fn uid(&self) -> Option<&str> {
        self.uid.as_deref().map(str::trim)
    }
}

/// 授权视频的完整基础业务数据及最新指标；不包含飞书来源或同步配置。
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct TemporaryVideoDto {
    #[serde(flatten)]
    pub content: AuditExtraVideoDto,
    pub activity_period_id: i64,
    pub relevance_review: Option<String>,
    pub award_level: Option<i32>,
    /// 精确金额以十进制字符串返回，避免浮点数精度损失。
    pub award_amount: Option<String>,
    pub submit_org_id: Option<String>,
    pub submit_org_name: Option<String>,
    /// 数据库保存的最近一次视频链接，可能已过期。
    pub latest_video_url: Option<String>,
    pub latest_video_url_updated_at: Option<DateTime<Utc>>,
    pub first_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 授权直播的完整基础业务数据及当前指标；不包含飞书来源或同步配置。
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct TemporaryLiveDto {
    #[serde(flatten)]
    pub content: AuditExtraLiveSessionDto,
    pub activity_period_id: i64,
    /// 数据库保存的最近一次直播链接，可能已过期。
    pub live_url: Option<String>,
    pub live_url_updated_at: Option<DateTime<Utc>>,
    /// 精确金额以十进制字符串返回，避免浮点数精度损失。
    pub award_amount: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 一条视频的一个业务日快照；metric 包含当天最后一次同步的全部指标。
/// 基础业务字段来自该视频的当前记录，未保存为历史快照。
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct TemporaryVideoDailyDto {
    pub activity_period_id: i64,
    pub content_config_id: i64,
    pub video_id: String,
    pub publish_time: NaiveDateTime,
    pub author_name: Option<String>,
    pub author_uid: Option<String>,
    pub title: Option<String>,
    pub audit_result: Option<String>,
    pub label: Option<String>,
    /// 顶层机密字段 key 永不返回。
    pub audit_extra: Value,
    pub metric: LatestVideoMetricDto,
    pub last_seen_at: DateTime<Utc>,
    pub relevance_review: Option<String>,
    pub award_level: Option<i32>,
    /// 精确金额以十进制字符串返回，避免浮点数精度损失。
    pub award_amount: Option<String>,
    pub submit_org_id: Option<String>,
    pub submit_org_name: Option<String>,
    pub latest_video_url: Option<String>,
    pub latest_video_url_updated_at: Option<DateTime<Utc>>,
    pub first_seen_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// 按北京时间开播日和 UID 汇总每场直播的当前最新数据。
/// 数据库不保存直播指标的每日抓取快照，历史日期也会随后续同步更新。
#[derive(Debug, Clone, Deserialize, Serialize, ToSchema)]
pub struct TemporaryLiveDailyDto {
    pub stat_date: NaiveDate,
    pub anchor_uid: String,
    /// 最近一次同步且非空的主播名称。
    pub anchor_name: Option<String>,
    pub live_session_count: i64,
    /// 各场累计观看人数之和，不表示跨场去重人数。
    pub cumulative_viewer_count: i64,
    /// 业务场观 PV，仅使用 live_exposure_pv。
    pub live_exposure_pv: i64,
    /// 各场曝光 UV 之和，不表示跨场去重人数。
    pub exposure_uv: i64,
    /// 当日各场 ACU 的算术平均值；缺失值不参与平均。
    pub acu: Option<f64>,
    /// 当日各场 PCU 的最大值。
    pub pcu: Option<i64>,
    pub comment_count: i64,
    pub share_count: i64,
    pub component_click_count: i64,
    pub android_download_or_activate_count: i64,
    pub ios_download_or_activate_count: i64,
    pub live_duration_seconds: i64,
    /// 各场人均观看时长的算术平均值，缺失值不参与平均。
    pub avg_watch_duration_seconds: Option<f64>,
    pub follower_increase_count: i64,
    /// 各场点赞率的算术平均值，缺失值不参与平均。
    pub like_rate: Option<f64>,
    /// 各场评论率的算术平均值，缺失值不参与平均。
    pub comment_rate: Option<f64>,
    /// 各场奖励金额之和；空值按 0，以精确十进制字符串返回。
    pub award_amount: String,
    pub last_seen_at: DateTime<Utc>,
}

const VIDEO_FROM: &str = r#"
    FROM video_content video
    JOIN xingtu_activity_content_config config
        ON config.content_config_id = video.content_config_id
        AND config.content_type = 'video'
    JOIN xingtu_activity_period period
        ON period.activity_period_id = config.activity_period_id
"#;

const VIDEO_LATEST_METRIC_JOIN: &str = r#"
    LEFT JOIN LATERAL (
        SELECT daily.* FROM video_daily_metric daily
        WHERE daily.content_config_id = video.content_config_id
            AND daily.video_id = video.video_id
        ORDER BY daily.stat_date DESC, daily.imported_at DESC
        LIMIT 1
    ) metric ON true
"#;

const VIDEO_DAILY_METRIC_JOIN: &str = r#"
    JOIN video_daily_metric metric
        ON metric.content_config_id = video.content_config_id
        AND metric.video_id = video.video_id
"#;

const VIDEO_SELECT: &str = r#"
    SELECT period.activity_period_id, video.content_config_id, video.video_id,
        video.publish_time, video.author_name, video.author_uid, video.title,
        video.audit_result, video.label, video.audit_extra, video.last_seen_at,
        video.relevance_review, video.award_level, video.award_amount::text AS award_amount,
        video.submit_org_id, video.submit_org_name,
        video.latest_video_url, video.latest_video_url_updated_at,
        video.first_seen_at, video.created_at, video.updated_at,
        metric.stat_date, metric.play_count, metric.valid_play_count,
        metric.like_count, metric.valid_like_count, metric.comment_count,
        metric.share_count, metric.component_click_count,
        metric.android_activate_count, metric.ios_activate_count,
        metric.reservation_success_count, metric.reservation_install_complete_count,
        metric.follower_increase_count, metric.like_rate::float8 AS like_rate,
        metric.comment_rate::float8 AS comment_rate, metric.is_daily_final,
        metric.pulled_at, metric.imported_at
"#;

const LIVE_FROM: &str = r#"
    FROM live_session live
    JOIN xingtu_activity_content_config config
        ON config.content_config_id = live.content_config_id
        AND config.content_type = 'live'
    JOIN xingtu_activity_period period
        ON period.activity_period_id = config.activity_period_id
"#;

const LIVE_SELECT: &str = r#"
    SELECT period.activity_period_id, live.content_config_id, live.live_room_id, live.start_time,
        live.anchor_name, live.anchor_uid, live.title, live.cumulative_viewer_count,
        live.live_exposure_pv, live.exposure_uv, live.acu::float8 AS acu, live.pcu,
        live.comment_count, live.share_count, live.component_click_count,
        live.android_download_or_activate_count, live.ios_download_or_activate_count,
        live.live_duration_seconds, live.avg_watch_duration_seconds,
        live.follower_increase_count, live.like_rate::float8 AS like_rate,
        live.comment_rate::float8 AS comment_rate, live.live_game_name, live.pulled_at,
        live.audit_result, live.label, live.audit_extra, live.last_seen_at,
        live.live_url, live.live_url_updated_at, live.award_amount::text AS award_amount,
        live.first_seen_at, live.created_at, live.updated_at
"#;

const LIVE_DAILY_SELECT: &str = r#"
    SELECT live.start_time::date AS stat_date, live.anchor_uid,
        (array_agg(live.anchor_name ORDER BY live.last_seen_at DESC,
            live.content_config_id, live.live_room_id)
            FILTER (WHERE NULLIF(btrim(live.anchor_name), '') IS NOT NULL))[1] AS anchor_name,
        COUNT(*)::bigint AS live_session_count,
        COALESCE(SUM(live.cumulative_viewer_count), 0)::bigint AS cumulative_viewer_count,
        COALESCE(SUM(live.live_exposure_pv), 0)::bigint AS live_exposure_pv,
        COALESCE(SUM(live.exposure_uv), 0)::bigint AS exposure_uv,
        AVG(live.acu)::float8 AS acu, MAX(live.pcu)::bigint AS pcu,
        COALESCE(SUM(live.comment_count), 0)::bigint AS comment_count,
        COALESCE(SUM(live.share_count), 0)::bigint AS share_count,
        COALESCE(SUM(live.component_click_count), 0)::bigint AS component_click_count,
        COALESCE(SUM(live.android_download_or_activate_count), 0)::bigint
            AS android_download_or_activate_count,
        COALESCE(SUM(live.ios_download_or_activate_count), 0)::bigint
            AS ios_download_or_activate_count,
        COALESCE(SUM(live.live_duration_seconds), 0)::bigint AS live_duration_seconds,
        AVG(live.avg_watch_duration_seconds)::float8 AS avg_watch_duration_seconds,
        COALESCE(SUM(live.follower_increase_count), 0)::bigint AS follower_increase_count,
        AVG(live.like_rate)::float8 AS like_rate,
        AVG(live.comment_rate)::float8 AS comment_rate,
        COALESCE(SUM(live.award_amount), 0)::text AS award_amount,
        MAX(live.last_seen_at) AS last_seen_at
"#;

fn temporary_video_from_row(row: PgRow) -> Result<TemporaryVideoDto, sqlx::Error> {
    Ok(TemporaryVideoDto {
        activity_period_id: row.try_get("activity_period_id")?,
        relevance_review: row.try_get("relevance_review")?,
        award_level: row.try_get("award_level")?,
        award_amount: row.try_get("award_amount")?,
        submit_org_id: row.try_get("submit_org_id")?,
        submit_org_name: row.try_get("submit_org_name")?,
        latest_video_url: row.try_get("latest_video_url")?,
        latest_video_url_updated_at: row.try_get("latest_video_url_updated_at")?,
        first_seen_at: row.try_get("first_seen_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        content: video_from_row(row)?,
    })
}

fn temporary_live_from_row(row: PgRow) -> Result<TemporaryLiveDto, sqlx::Error> {
    Ok(TemporaryLiveDto {
        activity_period_id: row.try_get("activity_period_id")?,
        live_url: row.try_get("live_url")?,
        live_url_updated_at: row.try_get("live_url_updated_at")?,
        award_amount: row.try_get("award_amount")?,
        first_seen_at: row.try_get("first_seen_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
        content: live_from_row(row)?,
    })
}

/// SQL 的结构、列名仅由本模块中的常量提供；授权项目和 UID 始终参数化绑定。
fn scoped_query<'a>(
    select: &str,
    from: &str,
    uid_and_date_columns: (&str, &str),
    project_id: i64,
    uids: &'a [String],
    filters: &'a TemporaryDataQuery,
) -> QueryBuilder<'a, Postgres> {
    let (uid_column, date_column) = uid_and_date_columns;
    let mut query = QueryBuilder::new(select);
    query.push(from);
    query
        .push(" WHERE period.project_id = ")
        .push_bind(project_id);
    query
        .push(" AND ")
        .push(uid_column)
        .push(" = ANY(")
        .push_bind(uids)
        .push(")");
    if let Some(period_id) = filters.activity_period_id {
        query
            .push(" AND period.activity_period_id = ")
            .push_bind(period_id);
    }
    if let Some(uid) = filters.uid() {
        query
            .push(" AND ")
            .push(uid_column)
            .push(" = ")
            .push_bind(uid);
    }
    if let Some(date) = filters.date_from {
        query
            .push(" AND ")
            .push(date_column)
            .push(" >= ")
            .push_bind(date)
            .push("::date");
    }
    if let Some(date) = filters.date_to {
        query
            .push(" AND ")
            .push(date_column)
            .push(" < (")
            .push_bind(date)
            .push("::date + 1)");
    }
    query
}

fn validate_scope(
    project_id: i64,
    uids: &[String],
    filters: &TemporaryDataQuery,
) -> Result<(), ApiError> {
    filters.validate()?;
    if project_id <= 0 || uids.is_empty() {
        return Err(ApiError::forbidden("临时访问凭证未授权任何项目或 UID"));
    }
    if filters
        .uid()
        .is_some_and(|uid| !uids.iter().any(|allowed| allowed == uid))
    {
        return Err(ApiError::forbidden("该 UID 不在临时访问凭证授权范围内"));
    }
    Ok(())
}

async fn read_transaction<'a>(
    pool: &'a PgPool,
    project_id: i64,
    uids: &[String],
    filters: &TemporaryDataQuery,
) -> Result<Transaction<'a, Postgres>, ApiError> {
    validate_scope(project_id, uids, filters)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    if let Some(period_id) = filters.activity_period_id {
        let allowed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM xingtu_activity_period WHERE project_id = $1 AND activity_period_id = $2)",
        )
        .bind(project_id)
        .bind(period_id)
        .fetch_one(&mut *tx)
        .await?;
        if !allowed {
            return Err(ApiError::forbidden("该活动期次不属于临时访问凭证授权项目"));
        }
    }
    Ok(tx)
}

/// 返回授权视频及全局最新指标；日期条件只筛选视频发布时间。
pub async fn videos_latest(
    pool: &PgPool,
    project_id: i64,
    uids: &[String],
    filters: TemporaryDataQuery,
) -> Result<AuditExtraPageDto<TemporaryVideoDto>, ApiError> {
    let mut tx = read_transaction(pool, project_id, uids, &filters).await?;
    let columns = ("video.author_uid", "video.publish_time");
    let total: i64 = scoped_query(
        "SELECT COUNT(*)",
        VIDEO_FROM,
        columns,
        project_id,
        uids,
        &filters,
    )
    .build_query_scalar()
    .fetch_one(&mut *tx)
    .await?;
    let from = format!("{VIDEO_FROM}{VIDEO_LATEST_METRIC_JOIN}");
    let mut query = scoped_query(VIDEO_SELECT, &from, columns, project_id, uids, &filters);
    query
        .push(" ORDER BY video.publish_time DESC, video.content_config_id, video.video_id LIMIT ")
        .push_bind(filters.limit())
        .push(" OFFSET ")
        .push_bind(filters.offset());
    let data = query
        .build()
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(temporary_video_from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    Ok(page(data, total, filters.limit(), filters.offset()))
}

/// 返回授权视频每日最后一次同步的完整快照；日期条件筛选 stat_date。
pub async fn videos_daily(
    pool: &PgPool,
    project_id: i64,
    uids: &[String],
    filters: TemporaryDataQuery,
) -> Result<AuditExtraPageDto<TemporaryVideoDailyDto>, ApiError> {
    let mut tx = read_transaction(pool, project_id, uids, &filters).await?;
    let from = format!("{VIDEO_FROM}{VIDEO_DAILY_METRIC_JOIN}");
    let columns = ("video.author_uid", "metric.stat_date");
    let total: i64 = scoped_query(
        "SELECT COUNT(*)",
        &from,
        columns,
        project_id,
        uids,
        &filters,
    )
    .build_query_scalar()
    .fetch_one(&mut *tx)
    .await?;
    let mut query = scoped_query(VIDEO_SELECT, &from, columns, project_id, uids, &filters);
    query
        .push(" ORDER BY metric.stat_date DESC, video.content_config_id, video.video_id LIMIT ")
        .push_bind(filters.limit())
        .push(" OFFSET ")
        .push_bind(filters.offset());
    let data = query
        .build()
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|row| {
            let video = temporary_video_from_row(row)?;
            let content = video.content;
            // INNER JOIN video_daily_metric 保证每一行都具备非空 stat_date。
            let metric = content.latest_metric.ok_or_else(|| {
                sqlx::Error::ColumnNotFound("video_daily_metric.stat_date".to_owned())
            })?;
            Ok(TemporaryVideoDailyDto {
                activity_period_id: video.activity_period_id,
                content_config_id: content.content_config_id,
                video_id: content.video_id,
                publish_time: content.publish_time,
                author_name: content.author_name,
                author_uid: content.author_uid,
                title: content.title,
                audit_result: content.audit_result,
                label: content.label,
                audit_extra: content.audit_extra,
                metric,
                last_seen_at: content.last_seen_at,
                relevance_review: video.relevance_review,
                award_level: video.award_level,
                award_amount: video.award_amount,
                submit_org_id: video.submit_org_id,
                submit_org_name: video.submit_org_name,
                latest_video_url: video.latest_video_url,
                latest_video_url_updated_at: video.latest_video_url_updated_at,
                first_seen_at: video.first_seen_at,
                created_at: video.created_at,
                updated_at: video.updated_at,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    Ok(page(data, total, filters.limit(), filters.offset()))
}

/// 返回授权直播场次的完整当前指标；日期条件筛选北京时间开播日期。
pub async fn lives_latest(
    pool: &PgPool,
    project_id: i64,
    uids: &[String],
    filters: TemporaryDataQuery,
) -> Result<AuditExtraPageDto<TemporaryLiveDto>, ApiError> {
    let mut tx = read_transaction(pool, project_id, uids, &filters).await?;
    let columns = ("live.anchor_uid", "live.start_time");
    let total: i64 = scoped_query(
        "SELECT COUNT(*)",
        LIVE_FROM,
        columns,
        project_id,
        uids,
        &filters,
    )
    .build_query_scalar()
    .fetch_one(&mut *tx)
    .await?;
    let mut query = scoped_query(LIVE_SELECT, LIVE_FROM, columns, project_id, uids, &filters);
    query
        .push(" ORDER BY live.start_time DESC, live.content_config_id, live.live_room_id LIMIT ")
        .push_bind(filters.limit())
        .push(" OFFSET ")
        .push_bind(filters.offset());
    let data = query
        .build()
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(temporary_live_from_row)
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    Ok(page(data, total, filters.limit(), filters.offset()))
}

/// 按北京时间开播日和主播 UID 汇总授权直播的当前指标；不表示历史抓取快照。
pub async fn lives_daily(
    pool: &PgPool,
    project_id: i64,
    uids: &[String],
    filters: TemporaryDataQuery,
) -> Result<AuditExtraPageDto<TemporaryLiveDailyDto>, ApiError> {
    let mut tx = read_transaction(pool, project_id, uids, &filters).await?;
    let columns = ("live.anchor_uid", "live.start_time");
    let mut count = scoped_query(
        "SELECT COUNT(*) FROM (SELECT 1",
        LIVE_FROM,
        columns,
        project_id,
        uids,
        &filters,
    );
    count.push(" GROUP BY live.start_time::date, live.anchor_uid) days");
    let total: i64 = count.build_query_scalar().fetch_one(&mut *tx).await?;
    let mut query = scoped_query(
        LIVE_DAILY_SELECT,
        LIVE_FROM,
        columns,
        project_id,
        uids,
        &filters,
    );
    query
        .push(" GROUP BY live.start_time::date, live.anchor_uid ORDER BY stat_date DESC, live.anchor_uid LIMIT ")
        .push_bind(filters.limit())
        .push(" OFFSET ")
        .push_bind(filters.offset());
    let data = query
        .build()
        .fetch_all(&mut *tx)
        .await?
        .into_iter()
        .map(|row| {
            Ok(TemporaryLiveDailyDto {
                stat_date: row.try_get("stat_date")?,
                anchor_uid: row.try_get("anchor_uid")?,
                anchor_name: row.try_get("anchor_name")?,
                live_session_count: row.try_get("live_session_count")?,
                cumulative_viewer_count: row.try_get("cumulative_viewer_count")?,
                live_exposure_pv: row.try_get("live_exposure_pv")?,
                exposure_uv: row.try_get("exposure_uv")?,
                acu: row.try_get("acu")?,
                pcu: row.try_get("pcu")?,
                comment_count: row.try_get("comment_count")?,
                share_count: row.try_get("share_count")?,
                component_click_count: row.try_get("component_click_count")?,
                android_download_or_activate_count: row
                    .try_get("android_download_or_activate_count")?,
                ios_download_or_activate_count: row.try_get("ios_download_or_activate_count")?,
                live_duration_seconds: row.try_get("live_duration_seconds")?,
                avg_watch_duration_seconds: row.try_get("avg_watch_duration_seconds")?,
                follower_increase_count: row.try_get("follower_increase_count")?,
                like_rate: row.try_get("like_rate")?,
                comment_rate: row.try_get("comment_rate")?,
                award_amount: row.try_get("award_amount")?,
                last_seen_at: row.try_get("last_seen_at")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    Ok(page(data, total, filters.limit(), filters.offset()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_dates_and_pagination_at_query_boundary() {
        let defaults = TemporaryDataQuery::default();
        assert!(defaults.validate().is_ok());
        assert_eq!(defaults.limit(), 50);
        assert_eq!(defaults.offset(), 0);
        for limit in [0, 501] {
            assert!(
                TemporaryDataQuery {
                    limit: Some(limit),
                    ..defaults.clone()
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            TemporaryDataQuery {
                offset: Some(-1),
                ..defaults.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            TemporaryDataQuery {
                activity_period_id: Some(0),
                ..defaults.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            TemporaryDataQuery {
                uid: Some(" ".to_owned()),
                ..defaults.clone()
            }
            .validate()
            .is_err()
        );
        let date = NaiveDate::from_ymd_opt(2026, 10, 12).unwrap();
        assert!(
            TemporaryDataQuery {
                date_from: date.succ_opt(),
                date_to: Some(date),
                ..defaults.clone()
            }
            .validate()
            .is_err()
        );
        assert!(
            TemporaryDataQuery {
                date_to: Some(NaiveDate::MAX),
                ..defaults
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn uid_filters_only_narrow_server_authorization() {
        let uids = vec!["author-a".to_owned(), "author-b".to_owned()];
        assert!(validate_scope(1, &uids, &TemporaryDataQuery::default()).is_ok());
        assert!(validate_scope(1, &[], &TemporaryDataQuery::default()).is_err());
        let allowed = TemporaryDataQuery {
            uid: Some(" author-a ".to_owned()),
            ..Default::default()
        };
        assert!(validate_scope(1, &uids, &allowed).is_ok());
        let denied = TemporaryDataQuery {
            uid: Some("author-c".to_owned()),
            ..Default::default()
        };
        assert!(validate_scope(1, &uids, &denied).is_err());
        assert!(validate_scope(0, &uids, &TemporaryDataQuery::default()).is_err());
    }
}
