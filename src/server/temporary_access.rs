//! 与常规 JWT 权限隔离的项目、UID 临时只读凭证。
use crate::server::api::RequiredJsonBody;
use crate::server::auth::actor_from_depot;
use crate::server::error::{ApiError, ApiResult};
use crate::server::login::AuthenticatedSession;
use crate::server::query::PageQuery;
use crate::server::state::state_from_depot;
use crate::server::temporary_query::{self, TemporaryDataQuery};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Utc};
use salvo::http::header::{AUTHORIZATION, CACHE_CONTROL, HeaderValue, PRAGMA};
use salvo::oapi::{ToParameters, ToSchema};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row, postgres::PgRow};
use std::collections::HashSet;

const SCOPE_KEY: &str = "temporary_access_scope";
const DEFAULT_LIFETIME: i64 = 86_400;
const MAX_LIFETIME: i64 = 180 * 86_400;
const TOKEN_COLUMNS: &str = "token_id, project_id, uids, token_prefix, remark, created_by_union_id, created_by_name, created_at, expires_at, revoked_at, revoked_by_union_id";

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTemporaryTokenRequest {
    /// 主项目 ID，覆盖该项目下全部期次。
    pub project_id: i64,
    /// 精确匹配 author_uid / anchor_uid；字符串格式，标准化后 1..100 个。
    pub uids: Vec<String>,
    /// 默认 86400 秒，允许 60..15552000 秒（最长 180 天）。
    pub expires_in: Option<i64>,
    /// 永久有效；为 true 时不得同时指定 expires_in，仍可撤销或调整 UID 范围。
    #[serde(default)]
    pub never_expires: bool,
    pub remark: Option<String>,
}

impl CreateTemporaryTokenRequest {
    fn normalized(mut self) -> Result<Self, ApiError> {
        if self.project_id <= 0 {
            return Err(ApiError::bad_request("project_id 必须大于 0"));
        }
        self.uids = normalize_uids(self.uids)?;
        if self.never_expires {
            if self.expires_in.is_some() {
                return Err(ApiError::bad_request(
                    "never_expires=true 时不能同时指定 expires_in",
                ));
            }
        } else {
            let lifetime = self.expires_in.unwrap_or(DEFAULT_LIFETIME);
            if !(60..=MAX_LIFETIME).contains(&lifetime) {
                return Err(ApiError::bad_request("expires_in 必须为 60..15552000 秒"));
            }
            self.expires_in = Some(lifetime);
        }
        self.remark = self
            .remark
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if self
            .remark
            .as_ref()
            .is_some_and(|s| s.chars().count() > 500)
        {
            return Err(ApiError::bad_request("remark 最多允许 500 个字符"));
        }
        Ok(self)
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateTemporaryTokenRequest {
    /// 完整替换授权作者/主播 UID 列表；标准化后 1..100 个。
    pub uids: Vec<String>,
}

fn normalize_uids(values: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut unique = HashSet::new();
    let mut uids = Vec::new();
    for uid in values {
        let uid = uid.trim();
        if uid.is_empty() || uid.len() > 128 || uid.chars().any(char::is_control) {
            return Err(ApiError::bad_request(
                "每个 uid 必须为 1..128 字节的非空字符串且不能包含控制字符",
            ));
        }
        if unique.insert(uid.to_owned()) {
            uids.push(uid.to_owned());
        }
    }
    if uids.is_empty() {
        return Err(ApiError::bad_request("uids 至少需要一个作者/主播 UID"));
    }
    if uids.len() > 100 {
        return Err(ApiError::bad_request("uids 去重后最多允许 100 个"));
    }
    Ok(uids)
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TemporaryTokenDto {
    pub token_id: i64,
    pub project_id: i64,
    pub uids: Vec<String>,
    pub token_prefix: String,
    pub remark: Option<String>,
    pub created_by_union_id: String,
    pub created_by_name: String,
    pub created_at: DateTime<Utc>,
    /// null 表示永久有效，仍受撤销状态约束。
    pub expires_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub revoked_by_union_id: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub struct CreatedTemporaryTokenDto {
    #[serde(flatten)]
    pub status: TemporaryTokenDto,
    /// 仅创建时返回一次；数据库只保存 SHA-256 摘要。
    pub token: String,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TemporaryScopeDto {
    pub token_id: i64,
    pub project_id: i64,
    pub uids: Vec<String>,
    /// null 表示永久有效。
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TemporaryLoginRequest {
    pub token: String,
}

#[derive(Serialize, ToSchema)]
pub struct TemporaryLoginResponse {
    /// 临时凭证直接作为专用查询接口的 Bearer token，不换取通用 JWT。
    pub access_token: String,
    pub token_type: String,
    /// 剩余有效秒数；永久有效时为 null。
    pub expires_in: Option<i64>,
    pub scope: TemporaryScopeDto,
}

#[derive(Debug, Default, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Query))]
struct TokenListQuery {
    project_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Path))]
struct TokenPath {
    token_id: i64,
}

fn require_main_app_session(session: &AuthenticatedSession) -> Result<(), ApiError> {
    if session.is_default_app {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "临时 Token 管理仅允许主应用登录用户操作",
        ))
    }
}

fn manager(depot: &Depot) -> Result<AuthenticatedSession, ApiError> {
    let session = actor_from_depot(depot)?
        .session()
        .ok_or_else(|| ApiError::forbidden("临时 Token 管理仅允许主应用登录用户操作"))?;
    require_main_app_session(session)?;
    Ok(session.clone())
}

pub async fn create_token(
    pool: &PgPool,
    creator: &AuthenticatedSession,
    request: CreateTemporaryTokenRequest,
) -> Result<CreatedTemporaryTokenDto, ApiError> {
    require_main_app_session(creator)?;
    let request = request.normalized()?;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    let token = format!("tmp_{}", URL_SAFE_NO_PAD.encode(bytes));
    let hash = token_hash(&token);
    // INSERT ... SELECT 同时验证项目存在，避免将外键错误误报成服务内部错误。
    let sql = format!(
        "INSERT INTO temporary_access_token (project_id, uids, token_hash, token_prefix, remark, created_by_union_id, created_by_name, expires_at) SELECT project_id, $2, $3, $4, $5, $6, $7, CASE WHEN $8::float8 IS NULL THEN NULL ELSE now() + make_interval(secs => $8) END FROM xingtu_project WHERE project_id = $1 RETURNING {TOKEN_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(request.project_id)
        .bind(&request.uids)
        .bind(hash.as_slice())
        .bind(&token[..12])
        .bind(request.remark)
        .bind(&creator.union_id)
        .bind(&creator.user_name)
        .bind(request.expires_in.map(|seconds| seconds as f64))
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ApiError::not_found("项目不存在"))?;
    Ok(CreatedTemporaryTokenDto {
        status: token_from_row(&row)?,
        token,
    })
}

pub async fn list_tokens(
    pool: &PgPool,
    creator: &AuthenticatedSession,
    project_id: Option<i64>,
    page: PageQuery,
) -> Result<Vec<TemporaryTokenDto>, ApiError> {
    require_main_app_session(creator)?;
    if project_id.is_some_and(|id| id <= 0) {
        return Err(ApiError::bad_request("project_id 必须大于 0"));
    }
    let sql = format!(
        "SELECT {TOKEN_COLUMNS} FROM temporary_access_token WHERE ($1::bigint IS NULL OR project_id = $1) ORDER BY token_id DESC LIMIT $2 OFFSET $3"
    );
    sqlx::query(&sql)
        .bind(project_id)
        .bind(page.limit())
        .bind(page.offset())
        .fetch_all(pool)
        .await?
        .iter()
        .map(token_from_row)
        .collect()
}

pub async fn update_token_uids(
    pool: &PgPool,
    token_id: i64,
    editor: &AuthenticatedSession,
    request: UpdateTemporaryTokenRequest,
) -> Result<TemporaryTokenDto, ApiError> {
    require_main_app_session(editor)?;
    if token_id <= 0 {
        return Err(ApiError::bad_request("token_id 必须大于 0"));
    }
    let uids = normalize_uids(request.uids)?;
    // 只修改 UID 范围，避免与撤销并发时重新激活凭证或改变凭证本身。
    let sql = format!(
        "UPDATE temporary_access_token SET uids = $2 WHERE token_id = $1 RETURNING {TOKEN_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(token_id)
        .bind(&uids)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ApiError::not_found("临时 Token 不存在"))?;
    token_from_row(&row)
}

pub async fn revoke_token(
    pool: &PgPool,
    token_id: i64,
    revoker: &AuthenticatedSession,
) -> Result<TemporaryTokenDto, ApiError> {
    require_main_app_session(revoker)?;
    if token_id <= 0 {
        return Err(ApiError::bad_request("token_id 必须大于 0"));
    }
    let sql = format!(
        "UPDATE temporary_access_token SET revoked_at = COALESCE(revoked_at, now()), revoked_by_union_id = COALESCE(revoked_by_union_id, $2) WHERE token_id = $1 RETURNING {TOKEN_COLUMNS}"
    );
    let row = sqlx::query(&sql)
        .bind(token_id)
        .bind(&revoker.union_id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| ApiError::not_found("临时 Token 不存在"))?;
    token_from_row(&row)
}

pub async fn authenticate_token(pool: &PgPool, token: &str) -> Result<TemporaryScopeDto, ApiError> {
    if !valid_token_format(token) {
        return Err(ApiError::unauthorized("临时 Token 无效、已过期或已撤销"));
    }
    let hash = token_hash(token);
    let row = sqlx::query(
        "SELECT token_id, project_id, uids, expires_at FROM temporary_access_token WHERE token_hash = $1 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > now())"
    )
    .bind(hash.as_slice())
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| ApiError::unauthorized("临时 Token 无效、已过期或已撤销"))?;
    Ok(TemporaryScopeDto {
        token_id: row.try_get("token_id")?,
        project_id: row.try_get("project_id")?,
        uids: row.try_get("uids")?,
        expires_at: row.try_get("expires_at")?,
    })
}

fn valid_token_format(token: &str) -> bool {
    token.len() == 47
        && token.starts_with("tmp_")
        && token[4..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn token_from_row(row: &PgRow) -> Result<TemporaryTokenDto, ApiError> {
    Ok(TemporaryTokenDto {
        token_id: row.try_get("token_id")?,
        project_id: row.try_get("project_id")?,
        uids: row.try_get("uids")?,
        token_prefix: row.try_get("token_prefix")?,
        remark: row.try_get("remark")?,
        created_by_union_id: row.try_get("created_by_union_id")?,
        created_by_name: row.try_get("created_by_name")?,
        created_at: row.try_get("created_at")?,
        expires_at: row.try_get("expires_at")?,
        revoked_at: row.try_get("revoked_at")?,
        revoked_by_union_id: row.try_get("revoked_by_union_id")?,
    })
}

fn no_store(res: &mut Response) {
    res.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    res.headers_mut()
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
}

#[handler]
async fn require_temporary_token(
    req: &mut Request,
    depot: &mut Depot,
    res: &mut Response,
    ctrl: &mut FlowCtrl,
) {
    no_store(res);
    let result = async {
        let token = req
            .headers()
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .ok_or_else(|| ApiError::unauthorized("缺少临时 Bearer Token"))?;
        // 格式不符时无需连接数据库，也不会接受通用 JWT/内部 Token。
        if !valid_token_format(token) {
            return Err(ApiError::unauthorized("临时 Token 无效、已过期或已撤销"));
        }
        let state = state_from_depot(depot)?;
        authenticate_token(&state.pool, token).await
    }
    .await;
    match result {
        Ok(scope) => {
            depot.insert(SCOPE_KEY, scope);
            ctrl.call_next(req, depot, res).await;
        }
        Err(error) => {
            error.write(req, depot, res).await;
            ctrl.skip_rest();
        }
    }
}

fn scope(depot: &Depot) -> Result<TemporaryScopeDto, ApiError> {
    depot
        .get::<TemporaryScopeDto>(SCOPE_KEY)
        .cloned()
        .map_err(|_| ApiError::unauthorized("当前请求尚未通过临时 Token 认证"))
}

pub fn routes() -> Router {
    Router::new()
        .push(
            Router::with_path("admin/temporary-tokens")
                .hoop(crate::server::auth::require_login_session)
                .hoop(crate::server::auth::require_default_actor)
                .get(list)
                .post(create)
                .push(
                    Router::with_path("{token_id}")
                        .patch(update_uids)
                        .delete(revoke),
                ),
        )
        .push(Router::with_path("auth/temporary-token").post(login))
        .push(
            Router::with_path("temporary")
                .hoop(salvo::timeout::Timeout::new(
                    std::time::Duration::from_secs(30),
                ))
                .hoop(require_temporary_token)
                .push(Router::with_path("me").get(me))
                .push(Router::with_path("videos").get(videos))
                .push(Router::with_path("videos/daily").get(video_daily))
                .push(Router::with_path("live-sessions").get(lives))
                .push(Router::with_path("live-sessions/daily").get(live_daily)),
        )
}

#[endpoint(
    tags("temporary-access"),
    summary = "主应用登录用户创建项目 UID 临时只读 Token",
    description = "只接受主应用飞书登录 JWT；固定运维 Token、非主应用以及临时 Token 均无管理权限。uids 为字符串列表，1..100 个；expires_in 默认 86400、范围 60..15552000 秒（最长180天）；never_expires=true 表示永久有效，且不能同时指定 expires_in。明文只返回一次，之后通过专用临时数据接口读取。"
)]
async fn create(
    body: RequiredJsonBody<CreateTemporaryTokenRequest>,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<CreatedTemporaryTokenDto> {
    no_store(res);
    let creator = manager(depot)?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        create_token(&state.pool, &creator, body.into_inner()).await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "主应用登录用户列出临时 Token 元数据"
)]
async fn list(
    filters: TokenListQuery,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<Vec<TemporaryTokenDto>> {
    no_store(res);
    let creator = manager(depot)?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        list_tokens(
            &state.pool,
            &creator,
            filters.project_id,
            PageQuery {
                limit: filters.limit,
                offset: filters.offset,
            },
        )
        .await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "主应用登录用户修改临时 Token 的授权 UID 范围",
    description = "完整替换授权 UID 列表，标准化后必须为 1..100 个；不撤销或轮换原 Token，不改变项目、有效期和撤销状态。后续数据请求实时使用新范围；已撤销或已过期的 Token 不会恢复有效。"
)]
async fn update_uids(
    path: TokenPath,
    body: RequiredJsonBody<UpdateTemporaryTokenRequest>,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<TemporaryTokenDto> {
    no_store(res);
    let editor = manager(depot)?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        update_token_uids(&state.pool, path.token_id, &editor, body.into_inner()).await?,
    ))
}

#[endpoint(tags("temporary-access"), summary = "主应用登录用户立即撤销临时 Token")]
async fn revoke(
    path: TokenPath,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<TemporaryTokenDto> {
    no_store(res);
    let creator = manager(depot)?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        revoke_token(&state.pool, path.token_id, &creator).await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "校验临时登录 Token 并返回受限范围",
    description = "临时 Token 直接作为 /api/v1/temporary 下只读查询的 Bearer 凭证，不签发通用 JWT。不会延长过期时间；撤销/到期即时生效。"
)]
async fn login(
    body: RequiredJsonBody<TemporaryLoginRequest>,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<TemporaryLoginResponse> {
    no_store(res);
    let token = body.into_inner().token.trim().to_owned();
    if !valid_token_format(&token) {
        return Err(ApiError::unauthorized("临时 Token 无效、已过期或已撤销"));
    }
    let state = state_from_depot(depot)?;
    let scope = authenticate_token(&state.pool, &token).await?;
    Ok(Json(TemporaryLoginResponse {
        access_token: token,
        token_type: "Bearer".to_owned(),
        expires_in: scope
            .expires_at
            .map(|expires_at| (expires_at - Utc::now()).num_seconds().max(0)),
        scope,
    }))
}

#[endpoint(tags("temporary-access"), summary = "查询临时登录项目、UID及有效期")]
async fn me(depot: &mut Depot) -> ApiResult<TemporaryScopeDto> {
    Ok(Json(scope(depot)?))
}

#[endpoint(
    tags("temporary-access"),
    summary = "查询授权 UID 视频全部最新数据",
    description = "SQL 强制限定 Token 的项目和 UID，覆盖全部期次。uid/activity_period_id 只能收窄范围。包含完整指标、奖励、投稿机构和最后同步的内容链接；金额以十进制字符串返回。日期按视频北京时间发布时间筛选，最新指标始终从全部 stat_date 中取最新一条。链接可能过期，查询不会触发刷新。"
)]
async fn videos(
    filters: TemporaryDataQuery,
    depot: &mut Depot,
) -> ApiResult<
    crate::server::audit_extra_query::AuditExtraPageDto<temporary_query::TemporaryVideoDto>,
> {
    let scope = scope(depot)?;
    filters.validate()?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        temporary_query::videos_latest(&state.pool, scope.project_id, &scope.uids, filters).await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "查询授权 UID 视频完整分日指标快照",
    description = "日期范围按 stat_date 筛选，返回每天最后同步的累计指标快照，不表示当日新增播放量。基础信息、奖励、审核结果及链接来自当前基础记录；仅 metric 是历史快照。只读指定项目和 UID。"
)]
async fn video_daily(
    filters: TemporaryDataQuery,
    depot: &mut Depot,
) -> ApiResult<
    crate::server::audit_extra_query::AuditExtraPageDto<temporary_query::TemporaryVideoDailyDto>,
> {
    let scope = scope(depot)?;
    filters.validate()?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        temporary_query::videos_daily(&state.pool, scope.project_id, &scope.uids, filters).await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "查询授权 UID 每场直播全部最新数据",
    description = "日期范围按北京时间开播日期筛选。包含完整指标、奖励和最后同步的直播链接；金额以十进制字符串返回。只读指定项目和主播 UID，场观 PV 仅使用 live_exposure_pv。链接可能过期，查询不会触发刷新。"
)]
async fn lives(
    filters: TemporaryDataQuery,
    depot: &mut Depot,
) -> ApiResult<crate::server::audit_extra_query::AuditExtraPageDto<temporary_query::TemporaryLiveDto>>
{
    let scope = scope(depot)?;
    filters.validate()?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        temporary_query::lives_latest(&state.pool, scope.project_id, &scope.uids, filters).await?,
    ))
}

#[endpoint(
    tags("temporary-access"),
    summary = "按开播日期和 UID 汇总授权直播当前数据",
    description = "直播没有历史抓取快照。本接口按北京时间开播日和主播 UID 汇总每场直播当前最新数据：ACU按场次平均、PCU取最大、PV仅使用live_exposure_pv。"
)]
async fn live_daily(
    filters: TemporaryDataQuery,
    depot: &mut Depot,
) -> ApiResult<
    crate::server::audit_extra_query::AuditExtraPageDto<temporary_query::TemporaryLiveDailyDto>,
> {
    let scope = scope(depot)?;
    filters.validate()?;
    let state = state_from_depot(depot)?;
    Ok(Json(
        temporary_query::lives_daily(&state.pool, scope.project_id, &scope.uids, filters).await?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::auth::AuthActor;
    use chrono::Duration;
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::{Value, json};

    fn session(is_default_app: bool) -> AuthenticatedSession {
        AuthenticatedSession {
            session_id: "test-session".to_owned(),
            union_id: "test-union".to_owned(),
            open_id: "test-open".to_owned(),
            user_name: "测试用户".to_owned(),
            avatar_url: None,
            feishu_app_id: (!is_default_app).then_some(1),
            is_default_app,
            expires_at: Utc::now() + Duration::days(7),
            project_permissions: Vec::new(),
        }
    }

    #[test]
    fn only_main_app_login_actor_can_manage_tokens() {
        // 即使绕过路由到达 handler，固定运维凭证也没有用户管理权限。
        for actor in [
            AuthActor::MutationAdmin,
            AuthActor::InternalQuery,
            AuthActor::Login(session(false)),
        ] {
            let mut depot = Depot::new();
            depot.insert("auth_actor", actor);
            assert!(manager(&depot).is_err());
        }
        let mut depot = Depot::new();
        depot.insert("auth_actor", AuthActor::Login(session(true)));
        assert!(manager(&depot).is_ok());
    }

    #[test]
    fn creation_normalizes_uids_and_bounds_lifetime() {
        let value =
            json!({"project_id": 1, "uids": [" 00123 ", "00123", "456"], "remark": " 测试 "});
        let request: CreateTemporaryTokenRequest = serde_json::from_value(value).unwrap();
        let normalized = request.normalized().unwrap();
        assert_eq!(normalized.uids, vec!["00123", "456"]);
        assert_eq!(normalized.expires_in, Some(DEFAULT_LIFETIME));
        assert!(!normalized.never_expires);
        assert_eq!(normalized.remark.as_deref(), Some("测试"));
        for value in [
            json!({"project_id": 0, "uids": ["1"]}),
            json!({"project_id": 1, "uids": []}),
            json!({"project_id": 1, "uids": [" "]}),
            json!({"project_id": 1, "uids": ["1"], "expires_in": 59}),
            json!({"project_id": 1, "uids": ["1"], "expires_in": MAX_LIFETIME + 1}),
            json!({"project_id": 1, "uids": ["1"], "remark": "x".repeat(501)}),
            json!({"project_id": 1, "uids": (0..101).map(|i| i.to_string()).collect::<Vec<_>>()}),
        ] {
            assert!(
                serde_json::from_value::<CreateTemporaryTokenRequest>(value)
                    .unwrap()
                    .normalized()
                    .is_err()
            );
        }
        assert!(
            serde_json::from_value::<CreateTemporaryTokenRequest>(
                json!({"project_id":1,"uids":[123]})
            )
            .is_err()
        );
    }

    #[test]
    fn lifetime_supports_180_days_and_explicit_permanent_access() {
        let finite: CreateTemporaryTokenRequest =
            serde_json::from_value(json!({"project_id":1,"uids":["123"],"expires_in":15_552_000}))
                .unwrap();
        assert_eq!(finite.normalized().unwrap().expires_in, Some(MAX_LIFETIME));
        let permanent: CreateTemporaryTokenRequest =
            serde_json::from_value(json!({"project_id":1,"uids":["123"],"never_expires":true}))
                .unwrap();
        let permanent = permanent.normalized().unwrap();
        assert!(permanent.never_expires);
        assert_eq!(permanent.expires_in, None);
        let conflicting: CreateTemporaryTokenRequest = serde_json::from_value(
            json!({"project_id":1,"uids":["123"],"never_expires":true,"expires_in":86400}),
        )
        .unwrap();
        assert!(conflicting.normalized().is_err());
    }

    #[tokio::test]
    async fn uid_update_body_cannot_change_other_authorization_fields() {
        let service = Service::new(Router::with_path("{token_id}").patch(update_uids));
        // body 在 handler 前校验；禁止客户端顺便更改项目、有效期或撤销状态。
        for forbidden in ["project_id", "expires_in", "never_expires", "revoked_at"] {
            let mut body = json!({"uids":["123"]});
            body[forbidden] = json!(1);
            let response = TestClient::patch("http://127.0.0.1/1")
                .json(&body)
                .send(&service)
                .await;
            assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        }
        let request: UpdateTemporaryTokenRequest =
            serde_json::from_value(json!({"uids":[" 123 ","123","456"]})).unwrap();
        assert_eq!(normalize_uids(request.uids).unwrap(), vec!["123", "456"]);
    }

    #[test]
    fn token_format_separates_temporary_credentials() {
        let token = format!("tmp_{}", URL_SAFE_NO_PAD.encode([123_u8; 32]));
        assert!(valid_token_format(&token));
        assert!(!valid_token_format("sk-existing-app-token"));
        assert!(!valid_token_format("eyJ.jwt.token"));
        assert!(!valid_token_format(&format!("tmp_{}", "🙂".repeat(43))));
        assert_ne!(token_hash(&token), token_hash("different-token"));
    }

    #[tokio::test]
    async fn temporary_routes_reject_other_credentials_before_state_access() {
        let service = Service::new(Router::with_path("api/v1").push(routes()));
        for path in [
            "temporary/me",
            "temporary/videos",
            "temporary/videos/daily",
            "temporary/live-sessions",
            "temporary/live-sessions/daily",
        ] {
            for authorization in [
                None,
                Some("Bearer eyJ.jwt.token"),
                Some("Bearer sk-long-lived-app-token"),
            ] {
                let mut request = TestClient::get(format!("http://127.0.0.1/api/v1/{path}"));
                if let Some(value) = authorization {
                    request = request.add_header("Authorization", value, true);
                }
                let mut response = request.send(&service).await;
                assert_eq!(
                    response.status_code,
                    Some(StatusCode::UNAUTHORIZED),
                    "{path}"
                );
                assert_eq!(
                    response.headers().get(CACHE_CONTROL).unwrap(),
                    "no-store, max-age=0"
                );
                let body = response.take_json::<Value>().await.unwrap();
                assert_eq!(body["code"], "unauthorized");
            }
        }
        let mut response = TestClient::post("http://127.0.0.1/api/v1/auth/temporary-token")
            .json(&json!({"token":"eyJ.jwt.token"}))
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        assert_eq!(
            response.take_json::<Value>().await.unwrap()["code"],
            "unauthorized"
        );
    }

    #[tokio::test]
    async fn management_routes_require_login_and_are_documented() {
        let service = Service::new(Router::with_path("api/v1").push(routes()));
        let response = TestClient::post("http://127.0.0.1/api/v1/admin/temporary-tokens")
            .json(&json!({"project_id":1,"uids":["123"]}))
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        let response = TestClient::patch("http://127.0.0.1/api/v1/admin/temporary-tokens/1")
            .json(&json!({"uids":["456"]}))
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        let document = salvo::oapi::OpenApi::new("test", "1.0.0")
            .merge_router_with_base(&Router::with_path("api/v1").push(routes()), "");
        let value = serde_json::to_value(document).unwrap();
        let paths = value["paths"].as_object().unwrap();
        let token_operations = paths
            .iter()
            .find(|(path, _)| path.ends_with("admin/temporary-tokens/{token_id}"))
            .map(|(_, operations)| operations)
            .unwrap();
        assert!(token_operations["patch"].is_object());
        for suffix in [
            "admin/temporary-tokens",
            "admin/temporary-tokens/{token_id}",
            "auth/temporary-token",
            "temporary/me",
            "temporary/videos",
            "temporary/videos/daily",
            "temporary/live-sessions",
            "temporary/live-sessions/daily",
        ] {
            assert!(
                paths
                    .keys()
                    .any(|path| path.trim_start_matches('/') == format!("api/v1/{suffix}")),
                "{suffix}"
            );
        }
    }
}
