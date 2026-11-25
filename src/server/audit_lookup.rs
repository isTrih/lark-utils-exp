use crate::server::audit_extra_query::{AuditExtraPageDto, page, redact_audit_extra};
use crate::server::error::{ApiError, ApiResult};
use crate::server::query::PageQuery;
use crate::server::state::state_from_depot;
use salvo::http::request::SecureMaxSize;
use salvo::oapi::extract::JsonBody;
use salvo::oapi::{ToParameters, ToSchema};
use salvo::prelude::*;
use salvo::timeout::Timeout;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};

const IDS_PER_QUERY: usize = 100;

pub fn routes() -> Router {
    Router::with_path("queries/audit-results")
        .hoop(crate::server::auth::require_internal_api_token)
        .hoop(Timeout::new(std::time::Duration::from_secs(30)))
        .get(get_audit_result)
        .push(
            Router::with_path("batch")
                .hoop(SecureMaxSize::new(1024 * 1024))
                .post(batch_audit_results),
        )
}

#[derive(Debug, Default, Deserialize, ToParameters)]
#[serde(deny_unknown_fields)]
#[salvo(parameters(default_parameter_in = Query))]
struct AuditLookupQuery {
    /// 视频稿件 ID，按字符串传入，与 live_room_id 二选一。
    video_id: Option<String>,
    /// 直播场次 ID，与 video_id 二选一，按字符串传入。
    live_room_id: Option<String>,
    /// 同一 ID 可命中多个项目/期次，默认 50 条，最大 500。
    limit: Option<i64>,
    /// 命中记录的分页偏移量，默认 0。
    offset: Option<i64>,
}

impl AuditLookupQuery {
    fn into_batch(self) -> Result<AuditLookupBatchRequest, ApiError> {
        if self.video_id.is_some() == self.live_room_id.is_some() {
            return Err(ApiError::bad_request(
                "video_id 和 live_room_id 必须且只能提供一个",
            ));
        }
        Ok(AuditLookupBatchRequest {
            video_ids: self.video_id.into_iter().collect(),
            live_room_ids: self.live_room_id.into_iter().collect(),
            limit: self.limit,
            offset: self.offset,
        })
    }
}

#[derive(Debug, Default, Deserialize, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct AuditLookupBatchRequest {
    /// 视频稿件 ID 字符串数组。服务端分批处理。
    #[serde(default)]
    pub video_ids: Vec<String>,
    /// 直播场次 ID 数组；可与 video_ids 混合查询。
    #[serde(default)]
    pub live_room_ids: Vec<String>,
    /// 全部命中记录统一分页，默认 50 条，最大 500。
    pub limit: Option<i64>,
    /// 全部命中记录的分页偏移量，默认 0。
    pub offset: Option<i64>,
}

impl AuditLookupBatchRequest {
    fn normalized(mut self) -> Result<Self, ApiError> {
        if self.video_ids.is_empty() && self.live_room_ids.is_empty() {
            return Err(ApiError::bad_request(
                "至少提供一个视频稿件 ID 或直播场次 ID",
            ));
        }
        for ids in [&mut self.video_ids, &mut self.live_room_ids] {
            for id in ids.iter_mut() {
                let trimmed = id.trim();
                if trimmed.is_empty() || trimmed.len() > 256 || id.chars().any(char::is_control) {
                    return Err(ApiError::bad_request(
                        "ID 须为 1..256 字节的非空字符串，且不能含控制字符",
                    ));
                }
                if trimmed.len() != id.len() {
                    *id = trimmed.to_owned();
                }
            }
            ids.sort();
            ids.dedup();
        }
        Ok(self)
    }

    fn page(&self) -> PageQuery {
        PageQuery {
            limit: self.limit,
            offset: self.offset,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
struct AuditResultDto {
    /// video 或 live。
    pub content_type: String,
    pub video_id: Option<String>,
    pub live_room_id: Option<String>,
    pub project_id: i64,
    pub activity_period_id: i64,
    pub content_config_id: i64,
    pub audit_result: Option<String>,
    pub label: Option<String>,
    /// 审核扩展 JSON；顶层机密字段 key 永不返回。
    pub audit_extra: Value,
}

#[endpoint(
    tags("queries"),
    summary = "按视频 ID 或直播场次 ID 查询审核信息",
    description = "仅接受 INTERNAL_API_TOKEN 的 Bearer 鉴权。从 video_id（单条视频稿件 ID）和 live_room_id（直播场次 ID）中选一个。相同 ID 在多个项目或期次命中时返回多条，附归属信息，包括历史期次。查无记录时 data 为空。支持 limit/offset 分页，下一页使用 meta.next_offset。审核结果或标签缺失时返回 null，audit_extra 移除顶层 key。返回数据库已同步的审核信息。"
)]
async fn get_audit_result(
    query: AuditLookupQuery,
    depot: &mut Depot,
) -> ApiResult<AuditExtraPageDto<AuditResultDto>> {
    let query = query.into_batch()?;
    let state = state_from_depot(depot)?;
    lookup_audit_results(&state.pool, query).await.map(Json)
}

#[endpoint(
    tags("queries"),
    summary = "批量按视频 ID 和直播场次 ID 查询审核信息",
    description = "仅接受 INTERNAL_API_TOKEN 的只读 POST 查询。video_ids 和 live_room_ids 至少提供一个 ID，支持混合传入。ID 使用字符串，保留前导零，去除首尾空白并按类型去重。服务端每批最多处理 100 个 ID，HTTP 请求体限 1 MiB。匹配记录先直播后视频，再按 ID 和内容配置排序，统一按 limit/offset 分页（默认 50，最大 500），下一页使用 meta.next_offset。同一 ID 跨项目或期次的匹配记录均保留。返回审核结果、标签和移除顶层 key 后的 audit_extra。"
)]
async fn batch_audit_results(
    body: JsonBody<AuditLookupBatchRequest>,
    depot: &mut Depot,
) -> ApiResult<AuditExtraPageDto<AuditResultDto>> {
    let state = state_from_depot(depot)?;
    lookup_audit_results(&state.pool, body.into_inner())
        .await
        .map(Json)
}

async fn lookup_audit_results(
    pool: &PgPool,
    query: AuditLookupBatchRequest,
) -> Result<AuditExtraPageDto<AuditResultDto>, ApiError> {
    let query = query.normalized()?;
    let pagination = query.page();
    let (limit, offset) = (pagination.limit(), pagination.offset());
    let mut data = Vec::new();
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let mut total = 0;
    for (kind, table, id_column, ids) in [
        ("live", "live_session", "live_room_id", &query.live_room_ids),
        ("video", "video_content", "video_id", &query.video_ids),
    ] {
        if ids.is_empty() {
            continue;
        }
        let count_sql = format!("SELECT COUNT(*) FROM {table} WHERE {id_column} = ANY($1)");
        let page_sql = format!(
            r#"SELECT item.{id_column} AS id, p.project_id, c.activity_period_id,
                      item.content_config_id, item.audit_result, item.label, item.audit_extra
               FROM {table} item
               JOIN xingtu_activity_content_config c USING (content_config_id)
               JOIN xingtu_activity_period p USING (activity_period_id)
               WHERE item.{id_column} = ANY($1)
               ORDER BY item.{id_column} COLLATE "C", item.content_config_id
               LIMIT $2 OFFSET $3"#
        );
        // SQL must use the same byte order as Rust so consecutive ID batches form one ordered list.
        for chunk in ids.chunks(IDS_PER_QUERY) {
            let chunk_total = sqlx::query_scalar::<_, i64>(&count_sql)
                .bind(chunk)
                .fetch_one(&mut *tx)
                .await?;
            let chunk_offset = (offset - total).max(0);
            total += chunk_total;
            let remaining = limit - data.len() as i64;
            if chunk_offset >= chunk_total || remaining == 0 {
                continue;
            }
            let rows = sqlx::query(&page_sql)
                .bind(chunk)
                .bind(remaining)
                .bind(chunk_offset)
                .fetch_all(&mut *tx)
                .await?;
            for row in rows {
                let id = row.try_get("id")?;
                let (video_id, live_room_id) = if kind == "video" {
                    (Some(id), None)
                } else {
                    (None, Some(id))
                };
                data.push(AuditResultDto {
                    content_type: kind.to_owned(),
                    video_id,
                    live_room_id,
                    project_id: row.try_get("project_id")?,
                    activity_period_id: row.try_get("activity_period_id")?,
                    content_config_id: row.try_get("content_config_id")?,
                    audit_result: row.try_get("audit_result")?,
                    label: row.try_get("label")?,
                    audit_extra: redact_audit_extra(row.try_get("audit_extra")?),
                });
            }
        }
    }
    tx.commit().await?;
    Ok(page(data, total, limit, offset))
}
