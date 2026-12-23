use crate::lark::im::{MessageReceiver, ReceiveIdType};
use crate::lark::message_history::CardMessageCategory;
use crate::pipeline::audit_result_sync::AuditResultSyncResult;
use crate::pipeline::project_report::{self, ProjectReportResult};
use crate::server::error::{ApiError, ApiResult, request_id_from_depot};
use crate::server::query::{self, PageQuery};
use crate::server::state::state_from_depot;
use crate::workflow::{
    AuditNoticeRunResult, LoginCheckResult, ManualRegistrationSyncResult, WorkflowRunResult,
    parse_workflow_kind,
};
use crate::workflow_run::ProjectWorkflowRunRecord;
use crate::xingtu::XingtuSession;
use crate::xingtu::account::{UploadOutcome, UploadSource};
use salvo::extract::{Extractible, Metadata};
use salvo::oapi::extract::JsonBody;
use salvo::oapi::{
    Components, EndpointArgRegister, Operation, ToParameters, ToRequestBody, ToSchema,
};
use salvo::prelude::*;
use salvo::timeout::Timeout;
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

pub mod health {
    use super::*;

    #[endpoint(tags("health"), summary = "健康检查")]
    pub async fn health(depot: &mut Depot) -> ApiResult<HealthResponse> {
        let state = state_from_depot(depot)?;
        sqlx::query("SELECT 1").fetch_one(&state.pool).await?;

        Ok(Json(HealthResponse {
            ok: true,
            status: "healthy".to_string(),
            version: crate::version::version().to_string(),
            git_commit: crate::version::GIT_COMMIT.to_string(),
            built_at: crate::version::BUILD_TIME.to_string(),
        }))
    }

    #[endpoint(tags("health"), summary = "进程存活检查")]
    pub async fn live() -> Json<LiveResponse> {
        Json(LiveResponse {
            ok: true,
            status: "alive".to_owned(),
            version: crate::version::version().to_owned(),
        })
    }

    #[endpoint(tags("health"), summary = "服务就绪检查")]
    pub async fn ready(depot: &mut Depot) -> ApiResult<ReadyResponse> {
        let state = state_from_depot(depot)?;
        sqlx::query("SELECT 1 FROM query_cache_revision WHERE singleton = true")
            .fetch_one(&state.pool)
            .await?;
        Ok(Json(ReadyResponse {
            ok: true,
            status: "ready".to_owned(),
            database: "ready".to_owned(),
            version: crate::version::version().to_owned(),
        }))
    }
}

pub fn routes() -> Router {
    Router::with_path("api/v1")
        .hoop(crate::server::error::request_context)
        .push(crate::server::login::routes())
        .push(crate::server::temporary_access::routes())
        .push(crate::server::live_replay::routes())
        .push(crate::server::audit_lookup::routes())
        .push(crate::server::admin::routes())
        .push(
            Router::with_path("projects/{activity_period_id}/report/send")
                .hoop(crate::server::auth::require_management_access)
                .post(send_project_report),
        )
        .push(
            Router::with_path("xingtu")
                .push(
                    Router::with_path("sessions")
                        .hoop(crate::server::auth::require_xingtu_session_upload_token)
                        .post(upsert_xingtu_session),
                )
                .push(
                    Router::with_path("sessions/{account_id}/check")
                        .hoop(crate::server::auth::require_default_admin)
                        .get(check_xingtu_session),
                )
                .push(
                    Router::with_path("sessions/check-all")
                        .hoop(crate::server::auth::require_default_admin)
                        .post(check_all_xingtu_sessions),
                ),
        )
        .push(
            Router::with_path("workflows")
                .hoop(crate::server::auth::require_management_access)
                .push(Router::with_path("audit/run").post(run_audit_notice))
                .push(Router::with_path("audit-results/sync").post(sync_audit_results))
                .push(Router::with_path("settlement/sync").post(super::koc::sync_settlement))
                .push(
                    Router::with_path("special-handling/sync")
                        .post(super::koc::sync_special_handling),
                )
                .push(Router::with_path("manual-sync/run").post(run_manual_sync))
                .push(Router::with_path("{kind}/run").post(run_workflow))
                .push(Router::with_path("pending/import").post(import_pending_sources)),
        )
        .push(
            Router::with_path("queries/public")
                .hoop(Timeout::new(std::time::Duration::from_secs(30)))
                .push(Router::with_path("projects").get(super::creator::projects))
                .push(Router::with_path("summary").post(super::creator::period_summary)),
        )
        .push(
            Router::with_path("queries/v2")
                .hoop(Timeout::new(std::time::Duration::from_secs(30)))
                .push(Router::with_path("koc/search").post(super::koc::search))
                .push(
                    Router::with_path("audit-extra/search")
                        .hoop_when(crate::server::auth::require_data_access, |req, _| {
                            req.headers().contains_key("authorization")
                        })
                        .post(search_audit_extra),
                ),
        )
        .push(
            Router::with_path("queries")
                .hoop(crate::server::auth::require_data_access)
                .hoop(Timeout::new(std::time::Duration::from_secs(30)))
                .push(Router::with_path("projects").get(list_current_projects))
                .push(
                    Router::with_path("projects/{project_id}/workflows/today")
                        .get(list_project_workflows_today),
                )
                .push(
                    Router::with_path("projects/{project_id}/workflows/latest")
                        .get(get_latest_project_workflow),
                )
                .push(Router::with_path("periods").get(list_periods))
                .push(Router::with_path("contents").get(list_contents))
                .push(Router::with_path("feishu-sources").get(list_feishu_sources))
                .push(Router::with_path("pending-summary").get(pending_summary))
                .push(Router::with_path("videos").get(list_videos))
                .push(Router::with_path("videos/with-metrics").get(list_videos_with_metrics))
                .push(Router::with_path("videos/summary").get(video_summary))
                .push(Router::with_path("videos/top-growth").get(top_video_growth))
                .push(
                    Router::with_path("v2/audit-extra/live-pv/weighted-acu-below")
                        .post(audit_extra_live_pv_below_weighted_acu),
                )
                .push(
                    Router::with_path("v2/audit-extra/video-play/author-total-below")
                        .post(audit_extra_video_play_below_author_total),
                )
                .push(Router::with_path("video-metrics").get(list_video_metrics))
                .push(Router::with_path("video-trace-metrics").get(list_video_trace_metrics))
                .push(Router::with_path("live-sessions").get(list_live_sessions))
                .push(Router::with_path("lives/summary").get(live_summary))
                .push(Router::with_path("v2/videos/label-summary").get(video_label_summary))
                .push(Router::with_path("v2/videos").get(list_videos_v2))
                .push(Router::with_path("v2/live-sessions").get(list_live_sessions_v2))
                .push(Router::with_path("v2/feishu-sources").get(list_feishu_sources_v2)),
        )
}

#[derive(Debug, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Path))]
struct QueryProjectPath {
    project_id: i64,
}

#[derive(Debug, Default, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Query))]
struct ProjectWorkflowQuery {
    /// 可选活动期次；传入后只根据该期次的 workflow_step 计算状态。
    activity_period_id: Option<i64>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PeriodSearchBody {
    pub activity_period_id: i64,
    pub project_id: Option<i64>,
    /// 公开查询只接受非空字符串，不与 conditions 混用。
    key: Option<String>,
    #[serde(default)]
    conditions: std::collections::BTreeMap<String, serde_json::Value>,
    audit_result: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

impl PeriodSearchBody {
    pub fn normalized(mut self) -> Result<Self, ApiError> {
        if let Some(key) = self.key.take() {
            if !self.conditions.is_empty() || key.trim().is_empty() {
                return Err(ApiError::bad_request("key 不能为空或与 conditions 混用"));
            }
            self.conditions.insert("key".into(), key.into());
        }
        if self.activity_period_id <= 0 || self.conditions.is_empty() {
            return Err(ApiError::bad_request(
                "期次必须为正数且 conditions 不能为空",
            ));
        }
        Ok(self)
    }

    pub fn only_key(&self) -> Option<&str> {
        if self.conditions.len() != 1 || self.audit_result.is_some() {
            return None;
        }
        self.conditions
            .get("key")?
            .as_str()
            .filter(|s| !s.trim().is_empty())
    }
}

#[endpoint(
    tags("queries"),
    summary = "查询项目今日全部工作流",
    description = "按北京时间 00:00:00 至当前时间返回该项目参与过的全部工作流。批量工作流状态只根据本项目期次的阶段台账计算，不受同批其他项目成败影响。"
)]
async fn list_project_workflows_today(
    path: QueryProjectPath,
    query: ProjectWorkflowQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<ProjectWorkflowRunRecord>> {
    if path.project_id <= 0 {
        return Err(ApiError::bad_request("project_id 必须大于 0"));
    }
    crate::server::auth::require_project_view(depot, path.project_id)?;
    let state = state_from_depot(depot)?;
    validate_project_workflow_period(&state.pool, path.project_id, query.activity_period_id)
        .await?;
    Ok(Json(
        state
            .workflow
            .workflow_run_repo
            .list_project_runs_today(path.project_id, query.activity_period_id)
            .await?,
    ))
}

#[endpoint(
    tags("queries"),
    summary = "查询项目最近一次工作流状态",
    description = "返回该项目最近参与的一次工作流；从未执行时 data 为 null。批量工作流状态和错误仅按本项目期次阶段计算。"
)]
async fn get_latest_project_workflow(
    path: QueryProjectPath,
    query: ProjectWorkflowQuery,
    depot: &mut Depot,
) -> ApiResult<Option<ProjectWorkflowRunRecord>> {
    if path.project_id <= 0 {
        return Err(ApiError::bad_request("project_id 必须大于 0"));
    }
    crate::server::auth::require_project_view(depot, path.project_id)?;
    let state = state_from_depot(depot)?;
    validate_project_workflow_period(&state.pool, path.project_id, query.activity_period_id)
        .await?;
    Ok(Json(
        state
            .workflow
            .workflow_run_repo
            .latest_project_run(path.project_id, query.activity_period_id)
            .await?,
    ))
}

async fn validate_project_workflow_period(
    pool: &sqlx::PgPool,
    project_id: i64,
    activity_period_id: Option<i64>,
) -> Result<(), ApiError> {
    let Some(activity_period_id) = activity_period_id else {
        return Ok(());
    };
    if activity_period_id <= 0 {
        return Err(ApiError::bad_request("activity_period_id 必须大于 0"));
    }
    let belongs_to_project: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM xingtu_activity_period WHERE activity_period_id = $1 AND project_id = $2)",
    )
    .bind(activity_period_id)
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    if !belongs_to_project {
        return Err(ApiError::not_found(format!(
            "活动期次 {activity_period_id} 不属于项目 {project_id}"
        )));
    }
    Ok(())
}

#[endpoint(tags("queries"), summary = "查询全部当前项目")]
async fn list_current_projects(depot: &mut Depot) -> ApiResult<Vec<query::CurrentProjectDto>> {
    let state = state_from_depot(depot)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let mut data = cache
        .get_or_try_insert("current-projects".to_string(), || async move {
            query::list_current_projects(&pool).await
        })
        .await?;
    if let Some(project_ids) = crate::server::auth::actor_from_depot(depot)?.visible_project_ids() {
        data.retain(|item| project_ids.contains(&item.project_id));
    }
    Ok(Json(data))
}

#[endpoint(tags("projects"), summary = "发送项目数据汇报卡片")]
async fn send_project_report(
    path: ProjectPath,
    body: RequiredJsonBody<SendProjectReportRequest>,
    depot: &mut Depot,
) -> ApiResult<ProjectReportResponse> {
    if path.activity_period_id <= 0 {
        return Err(ApiError::bad_request("activity_period_id 必须大于 0"));
    }

    let body = body.into_inner();
    let mission = body.mission.trim();
    if mission.is_empty() {
        return Err(ApiError::bad_request("mission 不能为空"));
    }
    let chat_id = body.chat_id.trim();
    if chat_id.is_empty() {
        return Err(ApiError::bad_request("chat_id 不能为空"));
    }

    let state = state_from_depot(depot)?;
    crate::server::auth::require_period_manage(depot, &state.pool, path.activity_period_id).await?;
    let context = project_report::load_project_report_context(&state.pool, path.activity_period_id)
        .await?
        .ok_or_else(|| {
            ApiError::not_found(format!("当前启用项目不存在：{}", path.activity_period_id))
        })?;
    let report_lark = state
        .workflow
        .project_lark
        .resolved_client_for_project_audit_config(context.project_id)
        .await?;
    let context_project_id = context.project_id;
    let result = project_report::send_project_report(
        &report_lark.client,
        context,
        mission,
        body.hot_videos.as_deref(),
        chat_id,
    )
    .await?;
    let receiver = MessageReceiver {
        receive_id_type: ReceiveIdType::ChatId,
        receive_id: chat_id.to_string(),
        uuid: None,
    };
    state
        .workflow
        .message_history_repo
        .record_sent_message(
            result.message_id.as_deref(),
            CardMessageCategory::DailyReport,
            format!(
                "{} {} 日报（{}）",
                result.project, result.period, result.date
            ),
            &receiver,
            Some(&result.project),
            Some(context_project_id),
            report_lark.feishu_app_id,
            Some(result.activity_period_id),
        )
        .await;

    Ok(Json(ProjectReportResponse {
        ok: true,
        data: result,
    }))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct HealthResponse {
    pub ok: bool,
    pub status: String,
    pub version: String,
    pub git_commit: String,
    pub built_at: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LiveResponse {
    pub ok: bool,
    pub status: String,
    pub version: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ReadyResponse {
    pub ok: bool,
    pub status: String,
    pub database: String,
    pub version: String,
}

#[derive(Deserialize, ToSchema)]
struct UpsertSessionRequest {
    /// 项目星图账号 ID。
    xingtu_account_id: String,
    /// xingtu.cn 登录 Cookie。
    cookie: String,
    /// 星图 CSRF Token。
    csrf_token: String,
    /// 可选 session key。
    session_key: Option<String>,
    /// 浏览器 User-Agent。
    user_agent: Option<String>,
    #[serde(default)]
    /// 额外请求头。
    extra_headers: std::collections::HashMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, ToParameters, ToSchema)]
#[salvo(parameters(default_parameter_in = Path))]
struct AccountPath {
    /// 星图账号 ID。
    account_id: String,
}

#[derive(Debug, Deserialize, Serialize, ToParameters, ToSchema)]
#[salvo(parameters(default_parameter_in = Path))]
struct WorkflowPath {
    /// 工作流类型：morning、periodic、night。
    kind: String,
}

#[derive(Debug, Default, Deserialize, Serialize, ToSchema)]
struct WorkflowScopeRequest {
    /// 可选活动期次内部 ID；不传时按顺序执行全部符合条件的项目。
    activity_period_id: Option<i64>,
}

#[derive(Debug, Deserialize, Serialize, ToParameters, ToSchema)]
#[salvo(parameters(default_parameter_in = Path))]
struct ProjectPath {
    /// 活动期次内部 ID。
    activity_period_id: i64,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
struct SendProjectReportRequest {
    /// 今日事项 Markdown。
    mission: String,
    /// 平台热点 Markdown；为空时使用无热点模板。
    hot_videos: Option<String>,
    /// 接收消息的飞书群聊 ID。
    chat_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
struct OkResponse {
    ok: bool,
}

#[derive(Debug, Serialize, ToSchema)]
struct CheckSessionResponse {
    ok: bool,
    data: LoginCheckResult,
}

#[derive(Debug, Serialize, ToSchema)]
struct CheckAllSessionsResponse {
    ok: bool,
    data: Vec<LoginCheckResult>,
}

#[derive(Debug, Serialize, ToSchema)]
struct WorkflowRunResponse {
    ok: bool,
    data: WorkflowRunResult,
}

#[derive(Debug, Serialize, ToSchema)]
struct AuditNoticeRunResponse {
    ok: bool,
    data: AuditNoticeRunResult,
}

#[derive(Debug, Serialize, ToSchema)]
struct AuditResultSyncResponse {
    ok: bool,
    data: AuditResultSyncResult,
}

#[derive(Debug, Serialize, ToSchema)]
struct ManualRegistrationSyncResponse {
    ok: bool,
    data: ManualRegistrationSyncResult,
}

#[derive(Debug, Serialize, ToSchema)]
struct ProjectReportResponse {
    ok: bool,
    data: ProjectReportResult,
}

#[derive(Debug, Deserialize, Serialize, ToSchema)]
struct ImportPendingRequest {
    /// 最多处理多少条 pending/failed 来源。
    limit: Option<i64>,
    /// 可选活动期次内部 ID。
    activity_period_id: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
struct ImportPendingResponse {
    ok: bool,
    data: crate::xingtu::data_import::PendingImportResult,
}

/// 必填 JSON 请求体。
///
/// Salvo 官方 JsonBody 可以生成 OpenAPI schema，但解析失败时不是项目统一错误体；
/// 这里包一层，把解析错误转换为 ApiError。
#[derive(Debug)]
pub(crate) struct RequiredJsonBody<T>(T);

impl<T> RequiredJsonBody<T> {
    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

impl<'ex, T> Extractible<'ex> for RequiredJsonBody<T>
where
    T: Deserialize<'ex> + Send,
{
    fn metadata() -> &'static Metadata {
        static METADATA: Metadata = Metadata::new("");
        &METADATA
    }

    #[allow(refining_impl_trait)]
    async fn extract(req: &'ex mut Request, _depot: &'ex mut Depot) -> Result<Self, ApiError> {
        req.parse_json::<T>()
            .await
            .map(Self)
            .map_err(|error| ApiError::bad_request(format!("解析 JSON 请求体失败：{error}")))
    }
}

impl<'de, T> EndpointArgRegister for RequiredJsonBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn register(components: &mut Components, operation: &mut Operation, _arg: &str) {
        operation.request_body =
            Some(JsonBody::<T>::to_request_body(components).required(true.into()));
    }
}

/// 可选 JSON 请求体。
///
/// 工作流接口历史上允许不传 body，此包装器用于保留默认范围和 limit 行为，
/// 同时仍然向 OpenAPI 注册 JSON body schema。只有空或纯空白请求体会被视为未传；
/// 非空请求体必须是合法 JSON，避免解析失败时意外退化成“执行全部项目”。
#[derive(Debug)]
struct OptionalJsonBody<T>(Option<T>);

impl<T> OptionalJsonBody<T> {
    fn into_inner(self) -> Option<T> {
        self.0
    }
}

impl<'ex, T> Extractible<'ex> for OptionalJsonBody<T>
where
    T: Deserialize<'ex> + Send,
{
    fn metadata() -> &'static Metadata {
        static METADATA: Metadata = Metadata::new("");
        &METADATA
    }

    #[allow(refining_impl_trait)]
    async fn extract(req: &'ex mut Request, _depot: &'ex mut Depot) -> Result<Self, ApiError> {
        let is_empty = req
            .payload()
            .await
            .map(|payload| payload.iter().all(u8::is_ascii_whitespace))
            .map_err(|error| ApiError::bad_request(format!("读取 JSON 请求体失败：{error}")))?;
        if is_empty {
            return Ok(Self(None));
        }

        req.parse_json::<T>()
            .await
            .map(|value| Self(Some(value)))
            .map_err(|error| ApiError::bad_request(format!("解析 JSON 请求体失败：{error}")))
    }
}

impl<'de, T> EndpointArgRegister for OptionalJsonBody<T>
where
    T: Deserialize<'de> + ToSchema,
{
    fn register(components: &mut Components, operation: &mut Operation, _arg: &str) {
        operation.request_body = Some(JsonBody::<T>::to_request_body(components));
    }
}

fn upload_source(
    peer: Option<IpAddr>,
    real_ip: Option<&str>,
    trusted: &str,
    ua: &str,
) -> UploadSource {
    let peer_ip = peer.map(|ip| ip.to_canonical());
    let from_proxy = peer_ip.is_some_and(|peer| {
        trusted
            .split(',')
            .filter_map(|ip| ip.trim().parse::<IpAddr>().ok())
            .any(|ip| ip.to_canonical() == peer)
    });
    let source_ip = if from_proxy {
        real_ip
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
    } else {
        peer_ip
    };
    // 仅记录固定平台和浏览器主版本，避免保存完整 UA 或任意客户端输入。
    let client_os = ["Android", "iPhone", "iPad", "Windows", "Macintosh", "Linux"]
        .into_iter()
        .find(|os| ua.contains(os));
    let browser = ["Edg", "Chrome", "Firefox", "Version"]
        .into_iter()
        .find_map(|name| {
            let (_, tail) = ua.split_once(&format!("{name}/"))?;
            let major = tail.split('.').next()?.parse::<u16>().ok()?;
            let name = if name == "Version" && ua.contains("Safari/") {
                "Safari"
            } else {
                name
            };
            Some(format!("{name}/{major}"))
        });
    UploadSource {
        peer_ip,
        source_ip,
        client_os,
        browser,
    }
}

#[endpoint(
    tags("xingtu"),
    summary = "校验并更新星图登录态",
    description = "仅通过即时校验才保存。未登录返回 400，无法确认返回 503，较新凭证已生效返回 409，均保留原登录态。"
)]
async fn upsert_xingtu_session(
    req: &mut Request,
    body: RequiredJsonBody<UpsertSessionRequest>,
    depot: &mut Depot,
) -> ApiResult<OkResponse> {
    let state = state_from_depot(depot)?;
    let body = body.into_inner();
    let source = upload_source(
        req.remote_addr().ip(),
        req.header::<&str>("x-real-ip"),
        &std::env::var("XINGTU_TRUSTED_PROXY_IPS").unwrap_or_default(),
        req.header::<&str>("user-agent")
            .or(body.user_agent.as_deref())
            .unwrap_or_default(),
    );
    let session = XingtuSession {
        cookie: body.cookie,
        csrf_token: body.csrf_token,
        session_key: body.session_key,
        user_agent: body.user_agent,
        extra_headers: body.extra_headers,
    };

    let outcome = state
        .workflow
        .upsert_xingtu_session(&body.xingtu_account_id, session, source)
        .await?;
    match outcome {
        UploadOutcome::Invalid => {
            return Err(ApiError::bad_request(
                "星图返回 11001 用户未登录，未替换现有登录态",
            ));
        }
        UploadOutcome::CheckFailed => {
            return Err(ApiError::service_unavailable(
                "暂时无法确认星图登录状态，未替换现有登录态",
            ));
        }
        UploadOutcome::Superseded => {
            return Err(ApiError::conflict("已有更新的登录态生效，本次未保存"));
        }
        UploadOutcome::Malformed => {
            return Err(ApiError::bad_request("登录态必填字段为空，本次未保存"));
        }
        UploadOutcome::UnknownAccount => {
            return Err(ApiError::bad_request("未知星图账号，本次未保存"));
        }
        UploadOutcome::Accepted => {}
    }
    if let Err(error) = state.query_cache.invalidate_all_shared().await {
        tracing::error!(?error, "登录态已生效，刷新查询缓存失败");
    }
    Ok(Json(OkResponse { ok: true }))
}

#[endpoint(
    tags("xingtu"),
    summary = "检查指定星图账号登录态",
    description = "只有星图明确返回未登录才标记 invalid；网络、限流或响应异常返回检测错误，保留最近已确认状态，不发送登录失效通知。"
)]
async fn check_xingtu_session(
    path: AccountPath,
    depot: &mut Depot,
) -> ApiResult<CheckSessionResponse> {
    let state = state_from_depot(depot)?;
    let accounts = state.workflow.account_repo.list_accounts().await?;
    let account = accounts
        .into_iter()
        .find(|account| account.xingtu_account_id == path.account_id)
        .ok_or_else(|| ApiError::bad_request(format!("未知星图账号：{}", path.account_id)))?;
    let result = state.workflow.check_single_login(&account).await?;

    Ok(Json(CheckSessionResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("xingtu"), summary = "检查所有启用巡检的星图账号登录态")]
async fn check_all_xingtu_sessions(depot: &mut Depot) -> ApiResult<CheckAllSessionsResponse> {
    let state = state_from_depot(depot)?;
    let result = state.workflow.check_all_logins().await?;

    Ok(Json(CheckAllSessionsResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("workflows"), summary = "手动执行工作流")]
async fn run_workflow(
    path: WorkflowPath,
    body: OptionalJsonBody<WorkflowScopeRequest>,
    depot: &mut Depot,
) -> ApiResult<WorkflowRunResponse> {
    let state = state_from_depot(depot)?;
    let kind = parse_workflow_kind(&path.kind)?;
    let activity_period_id = workflow_activity_period_id(body.into_inner())?;
    authorize_workflow_scope(depot, &state.pool, activity_period_id).await?;
    let request_id = request_id_from_depot(depot);
    let result = state
        .run_workflow_independent(
            kind,
            activity_period_id,
            "http".to_owned(),
            Some(request_id),
        )
        .await?;

    Ok(Json(WorkflowRunResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("workflows"), summary = "只统计并发送审核通知")]
async fn run_audit_notice(
    body: OptionalJsonBody<WorkflowScopeRequest>,
    depot: &mut Depot,
) -> ApiResult<AuditNoticeRunResponse> {
    let state = state_from_depot(depot)?;
    let activity_period_id = workflow_activity_period_id(body.into_inner())?;
    authorize_workflow_scope(depot, &state.pool, activity_period_id).await?;
    let request_id = request_id_from_depot(depot);
    let result = state
        .workflow
        .run_audit_notice_only(activity_period_id, "http", Some(&request_id))
        .await?;

    Ok(Json(AuditNoticeRunResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("workflows"), summary = "从审核表同步审核结果到数据库")]
async fn sync_audit_results(
    body: OptionalJsonBody<WorkflowScopeRequest>,
    depot: &mut Depot,
) -> ApiResult<AuditResultSyncResponse> {
    let state = state_from_depot(depot)?;
    let activity_period_id = workflow_activity_period_id(body.into_inner())?;
    authorize_workflow_scope(depot, &state.pool, activity_period_id).await?;
    let request_id = request_id_from_depot(depot);
    let result = state
        .workflow
        .sync_audit_results_only(activity_period_id, "http", Some(&request_id))
        .await;
    let result = crate::server::cache::invalidate_after_write(&state.query_cache, result).await?;

    Ok(Json(AuditResultSyncResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("workflows"), summary = "只同步直播和视频手动登记数据")]
async fn run_manual_sync(
    body: OptionalJsonBody<WorkflowScopeRequest>,
    depot: &mut Depot,
) -> ApiResult<ManualRegistrationSyncResponse> {
    let state = state_from_depot(depot)?;
    let activity_period_id = workflow_activity_period_id(body.into_inner())?;
    authorize_workflow_scope(depot, &state.pool, activity_period_id).await?;
    let request_id = request_id_from_depot(depot);
    let result = state
        .workflow
        .sync_manual_registrations_only(activity_period_id, "http", Some(&request_id))
        .await;
    let result = crate::server::cache::invalidate_after_write(&state.query_cache, result).await?;

    Ok(Json(ManualRegistrationSyncResponse {
        ok: true,
        data: result,
    }))
}

#[endpoint(tags("workflows"), summary = "补偿导入 pending/failed 飞书来源")]
async fn import_pending_sources(
    body: OptionalJsonBody<ImportPendingRequest>,
    depot: &mut Depot,
) -> ApiResult<ImportPendingResponse> {
    let state = state_from_depot(depot)?;
    let body = body.into_inner().unwrap_or(ImportPendingRequest {
        limit: Some(200),
        activity_period_id: None,
    });
    let activity_period_id = validate_activity_period_id(body.activity_period_id)?;
    authorize_workflow_scope(depot, &state.pool, activity_period_id).await?;
    let request_id = request_id_from_depot(depot);
    let imported = state
        .workflow
        .import_pending_sources(
            body.limit.unwrap_or(200),
            activity_period_id,
            "http",
            Some(&request_id),
        )
        .await;
    let imported =
        crate::server::cache::invalidate_after_write(&state.query_cache, imported).await?;

    Ok(Json(ImportPendingResponse {
        ok: true,
        data: imported,
    }))
}

fn workflow_activity_period_id(
    request: Option<WorkflowScopeRequest>,
) -> Result<Option<i64>, ApiError> {
    validate_activity_period_id(request.and_then(|request| request.activity_period_id))
}

fn validate_activity_period_id(activity_period_id: Option<i64>) -> Result<Option<i64>, ApiError> {
    if activity_period_id.is_some_and(|activity_period_id| activity_period_id <= 0) {
        return Err(ApiError::bad_request(
            "activity_period_id 必须是正整数".to_string(),
        ));
    }
    Ok(activity_period_id)
}

async fn authorize_workflow_scope(
    depot: &Depot,
    pool: &sqlx::PgPool,
    activity_period_id: Option<i64>,
) -> Result<(), ApiError> {
    match activity_period_id {
        Some(activity_period_id) => {
            crate::server::auth::require_period_manage(depot, pool, activity_period_id).await?;
            Ok(())
        }
        None if crate::server::auth::actor_from_depot(depot)?.is_default_admin() => Ok(()),
        None => Err(ApiError::forbidden(
            "非默认应用执行工作流时必须指定已获配置权限的 activity_period_id",
        )),
    }
}

#[endpoint(tags("queries"), summary = "查询启用中的活动期次配置")]
async fn list_periods(depot: &mut Depot) -> ApiResult<Vec<query::ActivityPeriodDto>> {
    let state = state_from_depot(depot)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let mut data = cache
        .get_or_try_insert("periods".to_string(), || async move {
            query::list_activity_periods(&pool).await
        })
        .await?;
    if let Some(project_ids) = crate::server::auth::actor_from_depot(depot)?.visible_project_ids() {
        data.retain(|item| project_ids.contains(&item.project_id));
    }
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询活动直播/视频内容配置")]
async fn list_contents(depot: &mut Depot) -> ApiResult<Vec<query::ContentConfigDto>> {
    let state = state_from_depot(depot)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let mut data = cache
        .get_or_try_insert("contents".to_string(), || async move {
            query::list_content_configs(&pool).await
        })
        .await?;
    if let Some(project_ids) = crate::server::auth::actor_from_depot(depot)?.visible_project_ids() {
        let period_ids = visible_period_ids(&state.pool, &project_ids).await?;
        data.retain(|item| period_ids.contains(&item.activity_period_id));
    }
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询星图导出的飞书 Sheet 来源")]
async fn list_feishu_sources(
    page: PageQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::FeishuSourceDto>> {
    crate::server::auth::require_global_query(depot)?;
    let state = state_from_depot(depot)?;
    let data = query::list_feishu_sources(&state.pool, page).await?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询飞书来源待导入/失败数量")]
async fn pending_summary(depot: &mut Depot) -> ApiResult<query::PendingSummaryDto> {
    crate::server::auth::require_global_query(depot)?;
    let state = state_from_depot(depot)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let data = cache
        .get_or_try_insert("pending-summary".to_string(), || async move {
            query::pending_summary(&pool).await
        })
        .await?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询视频/图文基础内容数据")]
async fn list_videos(page: PageQuery, depot: &mut Depot) -> ApiResult<Vec<query::VideoContentDto>> {
    crate::server::auth::require_global_query(depot)?;
    let state = state_from_depot(depot)?;
    let data = query::list_video_contents(&state.pool, page).await?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询视频每日追踪指标")]
async fn list_video_metrics(
    page: PageQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::VideoMetricDto>> {
    crate::server::auth::require_global_query(depot)?;
    let state = state_from_depot(depot)?;
    let data = query::list_video_metrics(&state.pool, page).await?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "查询视频每次追踪快照指标")]
async fn list_video_trace_metrics(
    filters: query::VideoAnalyticsQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::VideoTraceMetricDto>> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_content_scope(depot, &state.pool, filters.content_config_id).await?;
    let data = query::list_video_trace_metrics(&state.pool, filters).await?;
    Ok(Json(data))
}

#[endpoint(
    tags("queries"),
    summary = "查询直播场次最新数据",
    description = "同时返回 acu 和 live_duration_seconds（数据库真实秒数，缺失为 null）；可遍历全部 offset 分页，在前端按主播汇总。"
)]
async fn list_live_sessions(
    page: PageQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::LiveSessionDto>> {
    crate::server::auth::require_global_query(depot)?;
    let state = state_from_depot(depot)?;
    let data = query::list_live_sessions(&state.pool, page).await?;
    Ok(Json(data))
}

#[endpoint(
    tags("analytics"),
    summary = "查询视频基础信息和指标",
    description = "metrics_mode=history（默认）返回日期范围内每日快照及增长；metrics_mode=latest 仅返回范围内最后一条快照，三个增量字段为 null，适用于当前累计量表格和汇总。分页仍按视频进行，日期筛选针对指标日期。"
)]
async fn list_videos_with_metrics(
    filters: query::VideoAnalyticsQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::VideoWithMetricsDto>> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_content_scope(depot, &state.pool, filters.content_config_id).await?;
    let data = query::list_videos_with_metrics(&state.pool, filters).await?;
    Ok(Json(data))
}

#[endpoint(tags("analytics"), summary = "查询视频播放/互动/稿件/作者汇总")]
async fn video_summary(
    filters: query::VideoAnalyticsQuery,
    depot: &mut Depot,
) -> ApiResult<query::VideoSummaryDto> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_content_scope(depot, &state.pool, filters.content_config_id).await?;
    let key = cache_key("video-summary", &filters)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let data = cache
        .get_or_try_insert(
            key,
            || async move { query::video_summary(&pool, filters).await },
        )
        .await?;
    Ok(Json(data))
}

#[endpoint(tags("analytics"), summary = "查询直播观看/ACU/场次/主播汇总")]
async fn live_summary(
    filters: query::LiveAnalyticsQuery,
    depot: &mut Depot,
) -> ApiResult<query::LiveSummaryDto> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_content_scope(depot, &state.pool, filters.content_config_id).await?;
    let key = cache_key("live-summary", &filters)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let data = cache
        .get_or_try_insert(
            key,
            || async move { query::live_summary(&pool, filters).await },
        )
        .await?;
    Ok(Json(data))
}

#[endpoint(tags("analytics"), summary = "查询播放量增长最快的视频")]
async fn top_video_growth(
    filters: query::VideoGrowthQuery,
    depot: &mut Depot,
) -> ApiResult<Vec<query::VideoGrowthDto>> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_content_scope(depot, &state.pool, filters.content_config_id).await?;
    let key = cache_key("top-video-growth", &filters)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let data = cache
        .get_or_try_insert(key, || async move {
            query::top_video_growth(&pool, filters).await
        })
        .await?;
    Ok(Json(data))
}

#[endpoint(tags("analytics"), summary = "按审核标签汇总视频周报数据")]
async fn video_label_summary(
    filters: query::VideoLabelSummaryQuery,
    depot: &mut Depot,
) -> ApiResult<query::VideoLabelSummaryResponse> {
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_period_or_content_scope(
        depot,
        &state.pool,
        filters.activity_period_id,
        filters.content_config_id,
    )
    .await?;
    let key = cache_key("video-label-summary", &filters)?;
    let cache = state.query_cache.clone();
    let pool = state.pool.clone();
    let data = cache
        .get_or_try_insert(key, || async move {
            query::video_label_summary(&pool, filters).await
        })
        .await?;
    Ok(Json(data))
}

#[endpoint(
    tags("audit-extra"),
    summary = "按 audit_extra 精确查询视频、直播及最新汇总",
    description = "只读且幂等的 POST 查询接口。公开查询只需 activity_period_id 和非空字符串 key（或仅 conditions.key），可分页。其他筛选需登录并提供 project_id，服务端校验期次归属。历史期次也可查询。conditions 是 audit_extra 键值对象，至少一项、最多 20 项，多个条件使用 AND；键名和值均区分大小写，值按 JSON 业务类型精确比较，所以数字 1、字符串 \"1\" 和布尔值 true 不相等，JSON null 也不会匹配缺少该键的记录。飞书历史 `{type,value}` 传输包装会先还原为字符串、数字或布尔业务值再比较；调用方只需传业务值，不要传富文本包装。对象要求完整相等，数组要求元素和顺序完全相等。示例：{\"project_id\":1,\"activity_period_id\":2,\"conditions\":{\"rok_key\":\"ROK\",\"key\":\"<保密值>\"},\"audit_result\":\"审核通过\",\"limit\":100,\"offset\":0}。响应同时返回视频最新 video_daily_metric、直播当前最新行和不受分页影响的汇总；total_play_count 是每个命中视频最新快照的播放量之和，total_live_exposure_pv 只统计 live_exposure_pv。视频和直播分别使用相同的 limit/offset 分页。audit_extra 顶层字段名 key 是机密扩展项：允许作为筛选条件，但绝不会出现在 filters、视频或直播响应中，含该条件的请求也不会写入查询缓存。"
)]
async fn search_audit_extra(
    body: RequiredJsonBody<PeriodSearchBody>,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<crate::server::audit_extra_query::AuditExtraSearchResponse> {
    let input = body.into_inner().normalized()?;
    let activity_period_id = input.activity_period_id;
    let anonymous = super::auth::actor_from_depot(depot).is_err();
    let key_only = input.only_key().is_some();
    if anonymous && !key_only {
        return Err(ApiError::unauthorized("仅按期次和 key 精确查询可免登录"));
    }
    let state = state_from_depot(depot)?;
    let project_id = match input.project_id {
        Some(id) => id,
        None if key_only => sqlx::query_scalar::<_, i64>(
            "SELECT project_id FROM xingtu_activity_period WHERE activity_period_id = $1",
        )
        .bind(activity_period_id)
        .fetch_optional(&state.pool)
        .await?
        .ok_or_else(|| ApiError::not_found("未找到匹配记录"))?,
        None => return Err(ApiError::bad_request("请提供 project_id")),
    };
    if !anonymous {
        super::auth::require_project_view(depot, project_id)?;
    }
    let filters = super::audit_extra_query::AuditExtraSearchRequest {
        project_id,
        activity_period_id,
        conditions: input.conditions,
        audit_result: input.audit_result,
        limit: input.limit,
        offset: input.offset,
    }
    .normalized()
    .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let data = if filters.contains_sensitive_condition() {
        res.headers_mut().insert(
            "cache-control",
            salvo::http::header::HeaderValue::from_static("no-store"),
        );
        crate::server::audit_extra_query::search(&state.pool, filters).await?
    } else {
        let key = cache_key("v2-audit-extra-search", &filters)?;
        let cache = state.query_cache.clone();
        let pool = state.pool.clone();
        cache
            .get_or_try_insert(key, || async move {
                crate::server::audit_extra_query::search(&pool, filters).await
            })
            .await?
    }
    .filter(|result| !anonymous || result.summary.total_content_count > 0)
    .ok_or_else(|| {
        if anonymous {
            return ApiError::not_found("未找到匹配记录");
        }
        ApiError::not_found(format!(
            "主项目 {project_id} 不存在，或活动期次 {activity_period_id} 不属于该项目"
        ))
    })?;
    Ok(Json(data))
}

#[endpoint(
    tags("audit-extra"),
    summary = "汇总加权平均 ACU 低于门槛用户的直播 PV",
    description = "只读且幂等的 POST 聚合接口。服务端先在指定主项目和活动期次内应用可选 conditions（audit_extra 多条件 AND 精确匹配）及 audit_result，再按非空 anchor_uid 聚合。每个 UID 的加权平均 ACU = Σ(acu × live_duration_seconds) / Σ(live_duration_seconds)，只有同时具备 ACU 且 live_duration_seconds > 0 的场次参与分子和分母；完全没有有效 ACU/时长的 UID 不参与门槛判断。随后选出 weighted_average_acu 严格小于 weighted_average_acu_lt 的 UID，并汇总这些 UID 在同一筛选范围内全部场次的 live_exposure_pv；选中 UID 的其他缺少 ACU/有效时长场次仍计入场次数和 PV。空 anchor_uid 不参与聚合。conditions 可省略或传空对象，表示查询整期；示例：{\"project_id\":1,\"activity_period_id\":2,\"conditions\":{\"rok_key\":\"ROK\"},\"audit_result\":\"审核通过\",\"weighted_average_acu_lt\":10}。顶层机密条件 key 可以筛选，但不回显且不会进入缓存键。业务直播 PV 只使用 live_exposure_pv。"
)]
async fn audit_extra_live_pv_below_weighted_acu(
    body: RequiredJsonBody<crate::server::audit_extra_query::WeightedAcuLivePvRequest>,
    depot: &mut Depot,
) -> ApiResult<crate::server::audit_extra_query::WeightedAcuLivePvResponse> {
    let filters = body
        .into_inner()
        .normalized()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    let project_id = filters.project_id;
    let activity_period_id = filters.activity_period_id;
    crate::server::auth::require_project_view(depot, project_id)?;
    let data = if filters.contains_sensitive_condition() {
        crate::server::audit_extra_query::total_live_pv_below_weighted_acu(&state.pool, filters)
            .await?
    } else {
        let key = cache_key("v2-audit-extra-live-pv-weighted-acu-below", &filters)?;
        let cache = state.query_cache.clone();
        let pool = state.pool.clone();
        cache
            .get_or_try_insert(key, || async move {
                crate::server::audit_extra_query::total_live_pv_below_weighted_acu(&pool, filters)
                    .await
            })
            .await?
    }
    .ok_or_else(|| {
        ApiError::not_found(format!(
            "主项目 {project_id} 不存在，或活动期次 {activity_period_id} 不属于该项目"
        ))
    })?;
    Ok(Json(data))
}

#[endpoint(
    tags("audit-extra"),
    summary = "汇总视频总播放低于门槛用户的播放量",
    description = "只读且幂等的 POST 聚合接口。服务端先在指定主项目和活动期次内应用可选 conditions（audit_extra 多条件 AND 精确匹配）及 audit_result，再按非空 author_uid 聚合。每条视频只取 stat_date 最新、同日 imported_at 最新的一条 video_daily_metric，play_count 缺失或为空按 0；每个 UID 的 author_total_play_count 是这些视频最新播放量之和。随后选出 author_total_play_count 严格小于 author_total_play_count_lt 的 UID，并返回这些 UID 的视频数量、已有指标视频数量及总播放量。没有指标但具有 author_uid 的视频按 0 参与，因此在正数门槛下对应 UID 可能被选中。空 author_uid 不参与聚合。conditions 可省略或传空对象，表示查询整期；示例：{\"project_id\":1,\"activity_period_id\":2,\"conditions\":{\"rok_key\":\"ROK\"},\"audit_result\":\"审核通过\",\"author_total_play_count_lt\":100000}。顶层机密条件 key 可以筛选，但不回显且不会进入缓存键。"
)]
async fn audit_extra_video_play_below_author_total(
    body: RequiredJsonBody<crate::server::audit_extra_query::AuthorPlayVideoTotalRequest>,
    depot: &mut Depot,
) -> ApiResult<crate::server::audit_extra_query::AuthorPlayVideoTotalResponse> {
    let filters = body
        .into_inner()
        .normalized()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    let project_id = filters.project_id;
    let activity_period_id = filters.activity_period_id;
    crate::server::auth::require_project_view(depot, project_id)?;
    let data = if filters.contains_sensitive_condition() {
        crate::server::audit_extra_query::total_video_play_below_author_total(&state.pool, filters)
            .await?
    } else {
        let key = cache_key("v2-audit-extra-video-play-author-total-below", &filters)?;
        let cache = state.query_cache.clone();
        let pool = state.pool.clone();
        cache
            .get_or_try_insert(key, || async move {
                crate::server::audit_extra_query::total_video_play_below_author_total(
                    &pool, filters,
                )
                .await
            })
            .await?
    }
    .ok_or_else(|| {
        ApiError::not_found(format!(
            "主项目 {project_id} 不存在，或活动期次 {activity_period_id} 不属于该项目"
        ))
    })?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "统一分页查询视频内容")]
async fn list_videos_v2(
    filters: query::OperationalContentQuery,
    depot: &mut Depot,
) -> ApiResult<query::PagedResponse<query::VideoContentDto>> {
    filters
        .resolved_offset()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_period_or_content_scope(
        depot,
        &state.pool,
        filters.activity_period_id,
        filters.content_config_id,
    )
    .await?;
    let data = query::list_video_contents_v2(&state.pool, filters).await?;
    Ok(Json(data))
}

#[endpoint(
    tags("queries"),
    summary = "统一分页查询直播内容",
    description = "同时返回 acu 和 live_duration_seconds（数据库真实秒数，缺失为 null）；保留期次、内容配置和北京时间日期筛选，按 has_more 与 next_cursor 遍历筛选范围内的全部场次。"
)]
async fn list_live_sessions_v2(
    filters: query::OperationalContentQuery,
    depot: &mut Depot,
) -> ApiResult<query::PagedResponse<query::LiveSessionDto>> {
    filters
        .resolved_offset()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_period_or_content_scope(
        depot,
        &state.pool,
        filters.activity_period_id,
        filters.content_config_id,
    )
    .await?;
    let data = query::list_live_sessions_v2(&state.pool, filters).await?;
    Ok(Json(data))
}

#[endpoint(tags("queries"), summary = "统一分页查询飞书来源")]
async fn list_feishu_sources_v2(
    filters: query::OperationalContentQuery,
    depot: &mut Depot,
) -> ApiResult<query::PagedResponse<query::FeishuSourceDto>> {
    filters
        .resolved_offset()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    filters
        .validate()
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let state = state_from_depot(depot)?;
    authorize_period_or_content_scope(
        depot,
        &state.pool,
        filters.activity_period_id,
        filters.content_config_id,
    )
    .await?;
    let data = query::list_feishu_sources_v2(&state.pool, filters).await?;
    Ok(Json(data))
}

fn cache_key<T: Serialize>(prefix: &str, query: &T) -> Result<String, ApiError> {
    let encoded = serde_json::to_string(query).map_err(ApiError::internal)?;
    Ok(format!("{prefix}:{encoded}"))
}

async fn visible_period_ids(
    pool: &sqlx::PgPool,
    project_ids: &[i64],
) -> Result<std::collections::HashSet<i64>, ApiError> {
    if project_ids.is_empty() {
        return Ok(std::collections::HashSet::new());
    }
    let ids = sqlx::query_scalar::<_, i64>(
        "SELECT activity_period_id FROM xingtu_activity_period WHERE project_id = ANY($1)",
    )
    .bind(project_ids)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().collect())
}

async fn authorize_content_scope(
    depot: &Depot,
    pool: &sqlx::PgPool,
    content_config_id: Option<i64>,
) -> Result<(), ApiError> {
    match content_config_id {
        Some(id) if id > 0 => {
            crate::server::auth::require_content_view(depot, pool, id).await?;
            Ok(())
        }
        Some(_) => Err(ApiError::bad_request("content_config_id 必须大于 0")),
        None => crate::server::auth::require_global_query(depot),
    }
}

async fn authorize_period_or_content_scope(
    depot: &Depot,
    pool: &sqlx::PgPool,
    activity_period_id: Option<i64>,
    content_config_id: Option<i64>,
) -> Result<(), ApiError> {
    if let Some(id) = activity_period_id {
        if id <= 0 {
            return Err(ApiError::bad_request("activity_period_id 必须大于 0"));
        }
        crate::server::auth::require_period_view(depot, pool, id).await?;
    } else if let Some(id) = content_config_id {
        if id <= 0 {
            return Err(ApiError::bad_request("content_config_id 必须大于 0"));
        }
        crate::server::auth::require_content_view(depot, pool, id).await?;
    } else {
        crate::server::auth::require_global_query(depot)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use salvo::http::StatusCode;
    use salvo::test::{ResponseExt, TestClient};
    use serde_json::{Value, json};

    #[test]
    fn upload_metadata_trusts_only_the_configured_proxy() {
        let peer = Some("172.18.0.1".parse().unwrap());
        let direct = upload_source(
            peer,
            Some("192.0.2.3"),
            "",
            "Windows Chrome/159.0.0.0 secret",
        );
        assert_eq!(direct.source_ip, peer);
        assert_eq!(direct.browser.as_deref(), Some("Chrome/159"));
        assert_eq!(direct.client_os, Some("Windows"));
        let proxied = upload_source(peer, Some("192.0.2.3"), "127.0.0.1, 172.18.0.1", "");
        assert_eq!(proxied.peer_ip, peer);
        assert_eq!(proxied.source_ip, Some("192.0.2.3".parse().unwrap()));
        assert_eq!(
            upload_source(peer, Some("invalid"), "172.18.0.1", "").source_ip,
            None
        );
    }

    #[handler]
    async fn optional_json_probe(body: OptionalJsonBody<WorkflowScopeRequest>) -> ApiResult<Value> {
        Ok(Json(match body.into_inner() {
            Some(request) => json!({
                "ok": true,
                "scope": "single",
                "activity_period_id": request.activity_period_id,
            }),
            None => json!({
                "ok": true,
                "scope": "all",
            }),
        }))
    }

    fn optional_json_test_service() -> Service {
        Service::new(Router::new().post(optional_json_probe))
    }

    fn query_validation_test_service() -> Service {
        Service::new(
            Router::with_path("api/v1/queries")
                .push(Router::with_path("v2/audit-extra/search").post(search_audit_extra))
                .push(
                    Router::with_path("v2/audit-extra/live-pv/weighted-acu-below")
                        .post(audit_extra_live_pv_below_weighted_acu),
                )
                .push(
                    Router::with_path("v2/audit-extra/video-play/author-total-below")
                        .post(audit_extra_video_play_below_author_total),
                )
                .push(Router::with_path("v2/videos").get(list_videos_v2)),
        )
    }

    #[endpoint]
    async fn query_project_path_probe(path: QueryProjectPath) -> Json<Value> {
        Json(json!({ "project_id": path.project_id }))
    }

    #[tokio::test]
    async fn project_workflow_path_extracts_project_id_from_route() {
        let service = Service::new(
            Router::with_path("api/v1/queries/projects/{project_id}/workflows/today")
                .get(query_project_path_probe),
        );
        let mut response =
            TestClient::get("http://127.0.0.1/api/v1/queries/projects/6/workflows/today")
                .send(&service)
                .await;

        assert_eq!(response.status_code, Some(StatusCode::OK));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["project_id"], 6);
    }

    #[test]
    fn workflow_scope_accepts_only_positive_activity_period_ids() {
        assert_eq!(validate_activity_period_id(None).unwrap(), None);
        assert_eq!(validate_activity_period_id(Some(2)).unwrap(), Some(2));
        assert!(validate_activity_period_id(Some(0)).is_err());
        assert!(validate_activity_period_id(Some(-1)).is_err());
    }

    #[tokio::test]
    async fn dashboard_queries_require_authentication() {
        let service = Service::new(routes());
        let mut response = TestClient::get("http://127.0.0.1/api/v1/queries/projects")
            .send(&service)
            .await;
        assert_eq!(response.status_code, Some(StatusCode::UNAUTHORIZED));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["code"], "unauthorized");
    }

    #[test]
    fn v2_paged_query_endpoints_are_documented() {
        let openapi =
            salvo::oapi::OpenApi::new("test", "1.0.0").merge_router_with_base(&routes(), "");
        for path in [
            "api/v1/queries/v2/videos",
            "api/v1/queries/v2/videos/label-summary",
            "api/v1/queries/v2/live-sessions",
            "api/v1/queries/v2/feishu-sources",
            "api/v1/queries/v2/audit-extra/search",
            "api/v1/queries/v2/audit-extra/live-pv/weighted-acu-below",
            "api/v1/queries/v2/audit-extra/video-play/author-total-below",
            "api/v1/queries/audit-results",
            "api/v1/queries/audit-results/batch",
            "api/v1/queries/projects/{project_id}/workflows/today",
            "api/v1/queries/projects/{project_id}/workflows/latest",
        ] {
            assert!(
                openapi.paths.contains_key(path),
                "missing {path}; documented paths: {:?}",
                openapi.paths.keys().collect::<Vec<_>>()
            );
        }

        let document_value = serde_json::to_value(&openapi).unwrap();
        let schemas = document_value["components"]["schemas"].as_object().unwrap();
        let live_schema = schemas
            .iter()
            .find(|(name, _)| {
                name.ends_with("LiveSessionDto") && !name.ends_with("AuditExtraLiveSessionDto")
            })
            .expect("LiveSessionDto 必须进入 OpenAPI")
            .1;
        let duration = &live_schema["properties"]["live_duration_seconds"];
        let duration_type = duration["type"].to_string();
        assert!(duration_type.contains("integer"), "{duration}");
        assert!(
            duration_type.contains("null") || duration["nullable"] == true,
            "{duration}"
        );
        assert!(live_schema["properties"].get("acu").is_some());
        let operation = &document_value["paths"]["api/v1/queries/v2/audit-extra/search"]["post"];
        assert_eq!(operation["requestBody"]["required"], true);
        for status in ["200", "400", "404"] {
            assert!(
                operation["responses"].get(status).is_some(),
                "audit-extra response {status} is undocumented"
            );
        }
        for path in [
            "api/v1/queries/projects/{project_id}/workflows/today",
            "api/v1/queries/projects/{project_id}/workflows/latest",
        ] {
            let parameters = document_value["paths"][path]["get"]["parameters"]
                .as_array()
                .unwrap_or_else(|| panic!("{path} 缺少路径参数文档"));
            assert!(parameters.iter().any(|parameter| {
                parameter["name"] == "project_id"
                    && parameter["in"] == "path"
                    && parameter["required"] == true
            }));
        }
        let document = serde_json::to_string(&document_value).unwrap();
        for expected in [
            "多个条件使用 AND",
            "键名和值均区分大小写",
            "total_play_count 是每个命中视频最新快照",
            "total_live_exposure_pv",
            "rok_key",
            "audit_extra 顶层字段名 key 是机密扩展项",
            "调用方只需传业务值，不要传富文本包装",
            "Σ(acu × live_duration_seconds) / Σ(live_duration_seconds)",
            "weighted_average_acu_lt",
            "author_total_play_count_lt",
            "没有指标但具有 author_uid 的视频按 0 参与",
        ] {
            assert!(
                document.contains(expected),
                "missing OpenAPI text: {expected}"
            );
        }
    }

    #[tokio::test]
    async fn audit_extra_search_rejects_missing_conditions_before_database_access() {
        let service = query_validation_test_service();
        let mut response =
            TestClient::post("http://127.0.0.1/api/v1/queries/v2/audit-extra/search")
                .json(&json!({
                    "project_id": 1,
                    "activity_period_id": 2,
                    "conditions": {}
                }))
                .send(&service)
                .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["code"], "bad_request");
        assert!(body["message"].as_str().unwrap().contains("conditions"));
    }

    #[tokio::test]
    async fn audit_extra_threshold_queries_validate_limits_before_database_access() {
        let service = query_validation_test_service();
        let cases = [
            (
                "http://127.0.0.1/api/v1/queries/v2/audit-extra/live-pv/weighted-acu-below",
                json!({
                    "project_id": 1,
                    "activity_period_id": 2,
                    "weighted_average_acu_lt": -1
                }),
                "weighted_average_acu_lt",
            ),
            (
                "http://127.0.0.1/api/v1/queries/v2/audit-extra/video-play/author-total-below",
                json!({
                    "project_id": 1,
                    "activity_period_id": 2,
                    "author_total_play_count_lt": -1
                }),
                "author_total_play_count_lt",
            ),
        ];

        for (url, payload, expected_field) in cases {
            let mut response = TestClient::post(url).json(&payload).send(&service).await;
            assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
            let body = response.take_json::<Value>().await.unwrap();
            assert_eq!(body["code"], "bad_request");
            assert!(body["message"].as_str().unwrap().contains(expected_field));
        }
    }

    #[tokio::test]
    async fn v2_video_query_rejects_reversed_beijing_date_range() {
        let service = query_validation_test_service();
        let mut response = TestClient::get(
            "http://127.0.0.1/api/v1/queries/v2/videos?date_from=2026-08-09&date_to=2026-08-03",
        )
        .send(&service)
        .await;
        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["code"], "bad_request");
        assert!(body["message"].as_str().unwrap().contains("date_from"));
    }

    #[tokio::test]
    async fn optional_json_body_treats_empty_or_whitespace_body_as_none() {
        let service = optional_json_test_service();
        let empty = TestClient::post("http://127.0.0.1/")
            .send(&service)
            .await
            .take_json::<Value>()
            .await
            .unwrap();
        let whitespace = TestClient::post("http://127.0.0.1/")
            .text(" \n\t")
            .send(&service)
            .await
            .take_json::<Value>()
            .await
            .unwrap();

        assert_eq!(empty["scope"], "all");
        assert_eq!(whitespace["scope"], "all");
    }

    #[tokio::test]
    async fn optional_json_body_parses_valid_json_scope() {
        let service = optional_json_test_service();
        let response = TestClient::post("http://127.0.0.1/")
            .json(&json!({ "activity_period_id": 7 }))
            .send(&service)
            .await
            .take_json::<Value>()
            .await
            .unwrap();

        assert_eq!(response["scope"], "single");
        assert_eq!(response["activity_period_id"], 7);
    }

    #[tokio::test]
    async fn optional_json_body_rejects_malformed_json_instead_of_using_all_scope() {
        let service = optional_json_test_service();
        let mut response = TestClient::post("http://127.0.0.1/")
            .raw_json(r#"{"activity_period_id":7"#)
            .send(&service)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["ok"], false);
        assert_ne!(body["scope"], "all");
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("解析 JSON 请求体失败："))
        );
    }

    #[tokio::test]
    async fn optional_json_body_rejects_nonempty_wrong_content_type() {
        let service = optional_json_test_service();
        let mut response = TestClient::post("http://127.0.0.1/")
            .text(r#"{"activity_period_id":7}"#)
            .send(&service)
            .await;

        assert_eq!(response.status_code, Some(StatusCode::BAD_REQUEST));
        let body = response.take_json::<Value>().await.unwrap();
        assert_eq!(body["ok"], false);
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains("Content-Type"))
        );
    }
}
