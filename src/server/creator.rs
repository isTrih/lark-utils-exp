use super::api::RequiredJsonBody;
use super::audit_extra_query::{
    AuthorPlayVideoTotalRequest, WeightedAcuLivePvRequest, total_live_pv_below_weighted_acu,
    total_video_play_below_author_total,
};
use super::error::{ApiError, ApiResult};
use super::state::{AppState, state_from_depot};
use salvo::http::header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;

const ROK: i64 = 1;
const SAMO: i64 = 2;
const TATA: i64 = 3;

#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub(super) struct Period {
    project_id: i64,
    activity_period_id: i64,
    period: String,
}

// 版本仅随公开期次数据的变动而更新。同一版本并发首次读取只加载一次。
pub(super) type PeriodCache = moka::future::Cache<i64, Arc<Vec<Period>>>;

async fn revision(pool: &PgPool) -> Result<i64, ApiError> {
    Ok(sqlx::query_scalar(
        "SELECT creator_period_revision FROM query_cache_revision WHERE singleton",
    )
    .fetch_one(pool)
    .await?)
}

async fn periods(state: &AppState, revision: i64) -> Result<Arc<Vec<Period>>, ApiError> {
    state
        .creator_periods
        .try_get_with(revision, async {
            sqlx::query_as::<_, Period>(
                "SELECT p.project_id, p.activity_period_id, p.period
             FROM xingtu_activity_period p JOIN xingtu_project j USING (project_id)
             WHERE p.is_active AND j.is_active AND p.project_id = ANY($1)
             ORDER BY p.activity_period_id DESC",
            )
            .bind([ROK, SAMO, TATA])
            .fetch_all(&state.pool)
            .await
            .map(Arc::new)
        })
        .await
        .map_err(ApiError::internal)
}

#[endpoint(
    tags("queries"), summary = "创作者网站公开期次列表（无需登录）",
    responses(
        (status_code = 200, description = "按期次 ID 降序，仅返回启用的项目及期次", body = Vec<Period>),
        (status_code = 304, description = "期次列表未变化")
    )
)]
pub(super) async fn projects(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
) -> Result<(), ApiError> {
    let state = state_from_depot(depot)?;
    let rev = revision(&state.pool).await?;
    let tag = format!(r#""creator-periods-v1-{rev}""#);
    let unchanged = req
        .headers()
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim() == "*" || v.trim().trim_start_matches("W/") == tag);
    if unchanged {
        res.status_code(StatusCode::NOT_MODIFIED);
    } else {
        let data = periods(&state, rev).await?;
        res.render(Json(data.as_ref()));
    }
    res.add_header(ETAG, format!("W/{tag}"), true)
        .map_err(ApiError::internal)?;
    res.add_header(CACHE_CONTROL, "public, no-cache", true)
        .map_err(ApiError::internal)?;
    Ok(())
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    project_id: i64,
    activity_period_id: i64,
}

#[derive(Serialize, Deserialize, ToSchema)]
#[serde(untagged)]
pub(super) enum Summary {
    Rok {
        summary: Denominators,
    },
    Tata {
        strategy: VideoPool,
        creative: VideoPool,
        acu: AcuPool,
        live: Total,
        #[serde(rename = "eligibleLive")]
        eligible_live: Total,
    },
}

#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct Denominators {
    total_play_count: i64,
    total_live_exposure_pv: i64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct Total {
    total: i64,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct VideoPool {
    total: i64,
    participants: usize,
    cutoffs: Vec<Cutoff<i64>>,
}

#[derive(Serialize, Deserialize, ToSchema)]
pub(super) struct AcuPool {
    participants: usize,
    cutoffs: Vec<Cutoff<f64>>,
}

#[derive(Serialize, Deserialize, ToSchema)]
struct Cutoff<T> {
    top: usize,
    value: Option<T>,
}

fn cutoffs<T: Copy>(values: &[T]) -> Vec<Cutoff<T>> {
    [3, 10, 30]
        .into_iter()
        .map(|top| Cutoff {
            top,
            value: values.get(top - 1).or_else(|| values.last()).copied(),
        })
        .collect()
}

impl VideoPool {
    fn from_totals(mut totals: Vec<i64>) -> Self {
        totals.retain(|&n| n > 0);
        totals.sort_unstable_by(|a, b| b.cmp(a));
        Self {
            total: totals.iter().sum(),
            participants: totals.len(),
            cutoffs: cutoffs(&totals),
        }
    }
}

#[endpoint(
    tags("queries"),
    summary = "创作者网站公开期次汇总（无需登录）",
    description = "仅接受启用的项目和期次。项目 1 返回审核通过的作者总播放 < 100000 和主播加权 ACU < 10 的两个分母；项目 3 返回攻略、二创、加权 ACU、直播及达标直播汇总。"
)]
pub(super) async fn period_summary(
    body: RequiredJsonBody<Scope>,
    depot: &mut Depot,
) -> ApiResult<Summary> {
    let Scope {
        project_id,
        activity_period_id,
    } = body.into_inner();
    if project_id <= 0 || activity_period_id <= 0 {
        return Err(ApiError::bad_request("项目和期次 ID 必须为正数"));
    }
    let state = state_from_depot(depot)?;
    let rev = revision(&state.pool).await?;
    if !matches!(project_id, ROK | TATA)
        || !periods(&state, rev)
            .await?
            .iter()
            .any(|p| p.project_id == project_id && p.activity_period_id == activity_period_id)
    {
        return Err(ApiError::not_found("该项目期次没有公开汇总"));
    }
    let key = format!("creator-summary:{rev}:{project_id}:{activity_period_id}");
    let data = state
        .query_cache
        .get_or_try_insert(key, || async {
            match project_id {
                ROK => rok(&state.pool, activity_period_id).await,
                TATA => tata(&state.pool, activity_period_id).await,
                _ => unreachable!(),
            }
        })
        .await?;
    Ok(Json(data))
}

async fn rok(pool: &PgPool, activity_period_id: i64) -> anyhow::Result<Summary> {
    let (videos, lives) = tokio::try_join!(
        total_video_play_below_author_total(
            pool,
            AuthorPlayVideoTotalRequest {
                project_id: ROK,
                activity_period_id,
                conditions: Default::default(),
                audit_result: Some("审核通过".into()),
                author_total_play_count_lt: 100_000,
            }
        ),
        total_live_pv_below_weighted_acu(
            pool,
            WeightedAcuLivePvRequest {
                project_id: ROK,
                activity_period_id,
                conditions: Default::default(),
                audit_result: Some("审核通过".into()),
                weighted_average_acu_lt: 10.0,
            }
        )
    )?;
    let (Some(videos), Some(lives)) = (videos, lives) else {
        anyhow::bail!("查询期间项目期次已变更");
    };
    Ok(Summary::Rok {
        summary: Denominators {
            total_play_count: videos.summary.total_play_count,
            total_live_exposure_pv: lives.summary.total_live_exposure_pv,
        },
    })
}

async fn tata(pool: &PgPool, period: i64) -> anyhow::Result<Summary> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    let videos = sqlx::query_as::<_, (i64, i64)>(
        r#"
        WITH approved AS (
            SELECT NULLIF(btrim(v.author_uid),'') AS uid, m.play_count,
                v.audit_extra->>'extra_tag' AS tags
            FROM xingtu_activity_period p
            JOIN xingtu_activity_content_config c USING(activity_period_id)
            JOIN video_content v USING(content_config_id)
            JOIN LATERAL (
                SELECT play_count FROM video_daily_metric d
                WHERE d.content_config_id=v.content_config_id AND d.video_id=v.video_id
                ORDER BY stat_date DESC, imported_at DESC LIMIT 1
            ) m ON true
            WHERE p.project_id=$1 AND p.activity_period_id=$2 AND c.content_type='video'
                AND v.audit_result='审核通过'
        )
        SELECT COALESCE(SUM(play_count) FILTER (WHERE tags LIKE '%攻略%'),0)::bigint,
               COALESCE(SUM(play_count) FILTER (WHERE tags LIKE '%二创%'),0)::bigint
        FROM approved WHERE uid IS NOT NULL GROUP BY uid
        "#,
    )
    .bind(TATA)
    .bind(period)
    .fetch_all(&mut *tx)
    .await?;

    // start_time 是北京时间的 timestamp without time zone。先按天汇总，再按主播判断达标。
    let lives = sqlx::query_as::<_, (i64, bool, Option<f64>)>(
        r#"
        WITH daily AS (
            SELECT NULLIF(btrim(l.anchor_uid),'') AS uid, l.start_time::date AS day,
                SUM(l.live_exposure_pv) AS pv, SUM(l.live_duration_seconds) AS seconds,
                SUM(l.acu * l.live_duration_seconds) FILTER (WHERE l.live_duration_seconds > 0) AS weighted,
                SUM(l.live_duration_seconds) FILTER (WHERE l.acu IS NOT NULL AND l.live_duration_seconds > 0) AS weight
            FROM xingtu_activity_period p
            JOIN xingtu_activity_content_config c USING(activity_period_id)
            JOIN live_session l USING(content_config_id)
            WHERE p.project_id=$1 AND p.activity_period_id=$2 AND c.content_type='live'
                AND l.audit_result='审核通过'
            GROUP BY 1, 2
        )
        SELECT COALESCE(SUM(pv),0)::bigint,
            uid IS NOT NULL AND COUNT(day) FILTER (WHERE seconds >= 3600) >= 15
                AND COALESCE(SUM(seconds),0) >= 45*3600 AND COALESCE(SUM(pv),0) >= 20000,
            CASE WHEN uid IS NOT NULL THEN (SUM(weighted) / NULLIF(SUM(weight),0))::float8 END
        FROM daily GROUP BY uid
        "#,
    ).bind(TATA).bind(period).fetch_all(&mut *tx).await?;
    tx.commit().await?;

    let (strategy, creative) = videos.into_iter().unzip();
    let mut total = 0;
    let mut eligible = 0;
    let mut values = Vec::new();
    for (pv, qualifies, acu) in lives {
        total += pv;
        if qualifies {
            eligible += pv;
        }
        if let Some(value) = acu.filter(|v| v.is_finite() && *v > 0.0) {
            values.push(value);
        }
    }
    values.sort_by(|a, b| b.total_cmp(a));
    Ok(Summary::Tata {
        strategy: VideoPool::from_totals(strategy),
        creative: VideoPool::from_totals(creative),
        acu: AcuPool {
            participants: values.len(),
            cutoffs: cutoffs(&values),
        },
        live: Total { total },
        eligible_live: Total { total: eligible },
    })
}
