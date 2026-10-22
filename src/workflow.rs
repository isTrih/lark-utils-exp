use crate::client::LarkClient;
use crate::lark::im::{
    AuditReviewNoticeConfig, FeishuImClient, SendMessageResult, XingtuLoginNoticeConfig,
};
use crate::lark::message_history::{CardMessageCategory, CardMessageHistoryRepository};
use crate::lark::project_app::ProjectFeishuAppStore;
use crate::pipeline::audit_notice::build_pending_audit_info;
use crate::pipeline::audit_result_sync::{AuditResultSyncResult, sync_audit_results_to_database};
use crate::pipeline::workflow::run_activity_sync_workflow_with_client;
use crate::workflow_run::WorkflowRunRepository;
use crate::xingtu::account::{
    XingtuAccountRepository, XingtuProjectAccount, XingtuSessionRegistry,
};
use crate::xingtu::activity_config::{WorkflowActivityScope, XingtuActivityConfigRepository};
use crate::xingtu::data_import::{
    PendingImportResult, XingtuDataImportRepository, import_feishu_source_by_id,
    import_pending_feishu_sources_for_project,
};
use crate::xingtu::trace::{
    TraceRoundResult, XingtuTraceRunOptions, run_xingtu_trace_once_with_registry,
};
use crate::xingtu::{ExportTaskOptions, XingtuSession};
use anyhow::{Context, anyhow};
use chrono::Utc;
use chrono_tz::Asia::Shanghai;
use futures::{StreamExt, stream};
use salvo::oapi::ToSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    future::Future,
    sync::Arc,
};
use tokio::sync::Mutex;

/// 检测失败只记录诊断，保留最近一次已确认状态；检测结果只属于发起时的凭证。
pub(crate) async fn verify_and_record_login(
    repository: &XingtuAccountRepository,
    account_id: &str,
    received_at: chrono::DateTime<Utc>,
    client: &crate::xingtu::XingtuClient,
) -> anyhow::Result<crate::xingtu::CheckSessionResult> {
    let check = client.check_session().await;
    let message = match &check {
        Ok(result) => result.status_message.clone(),
        Err(error) => Some(format!("登录态检测失败（未判定失效）：{error:#}")),
    };
    let updated = repository
        .update_session_check_status(
            account_id,
            check.as_ref().ok().map(|result| result.valid),
            message.as_deref(),
            received_at,
        )
        .await?;
    if !updated {
        return Err(anyhow!("检测期间登录态已更新，已丢弃旧凭证的检测结果"));
    }
    check
}
const DEFAULT_PROJECT_CONCURRENCY: usize = 3;
const MAX_PROJECT_CONCURRENCY: usize = 16;
const DEFAULT_PROJECT_TIMEOUT_SECONDS: u64 = 60 * 60;
const MIN_PROJECT_TIMEOUT_SECONDS: u64 = 5 * 60;
const MAX_PROJECT_TIMEOUT_SECONDS: u64 = 6 * 60 * 60;
const DEFAULT_PROJECT_MAX_ATTEMPTS: u32 = 3;
const MAX_PROJECT_MAX_ATTEMPTS: u32 = 5;
const DEFAULT_PROJECT_RETRY_DELAY_SECONDS: u64 = 15;
const MIN_PROJECT_RETRY_DELAY_SECONDS: u64 = 1;
const MAX_PROJECT_RETRY_DELAY_SECONDS: u64 = 5 * 60;
const WORKFLOW_LOCK_HEARTBEAT_SECONDS: u64 = 15;

#[derive(Debug)]
pub(crate) struct WorkflowBusyError;

impl std::fmt::Display for WorkflowBusyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("已有写工作流正在运行，请稍后重试")
    }
}

impl std::error::Error for WorkflowBusyError {}

struct NotificationGuard<'a> {
    category: &'a str,
    scope: &'a str,
    payload: &'a str,
    cooldown: Duration,
}

/// 工作流类型。
#[derive(Debug, Clone, Copy, Deserialize, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowKind {
    Morning,
    Periodic,
    Night,
}

impl WorkflowKind {
    pub fn trigger_type(self) -> &'static str {
        match self {
            Self::Morning => "morning",
            Self::Periodic => "periodic",
            Self::Night => "night",
        }
    }

    pub fn should_notify_audit(self) -> bool {
        matches!(self, Self::Morning)
    }

    pub fn is_daily_final(self) -> bool {
        matches!(self, Self::Night)
    }
}

/// 单次工作流执行结果。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WorkflowRunResult {
    pub workflow_run_id: i64,
    pub workflow_kind: WorkflowKind,
    pub processed_activity_period_ids: Vec<i64>,
    pub trace: TraceRoundResult,
    pub pending_import: PendingImportResult,
    pub synced_activities: usize,
    pub audit_result_sync: Option<AuditResultSyncResult>,
    pub audit_notice_sent: bool,
    /// 单个项目失败不会阻止其他项目；失败详情在这里汇总。
    pub failed_activities: Vec<WorkflowActivityFailure>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WorkflowActivityFailure {
    pub project_id: i64,
    pub activity_period_id: i64,
    pub xingtu_account_id: String,
    pub error: String,
}

struct ActivityWorkflowResult {
    activity_period_id: i64,
    trace: TraceRoundResult,
    pending_import: PendingImportResult,
    synced_activities: usize,
    audit_result_sync: Option<AuditResultSyncResult>,
    audit_notice_sent: bool,
}

struct WorkflowBatchOutcome {
    result: WorkflowRunResult,
}

/// 单次手动登记专项同步结果。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ManualRegistrationSyncResult {
    pub synced_activities: usize,
    pub live_configs: usize,
    pub video_configs: usize,
}

/// 登录态检查结果。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct LoginCheckResult {
    pub xingtu_account_id: String,
    pub project: String,
    pub valid: bool,
    pub notice_sent: bool,
    pub status_message: Option<String>,
}

/// 单次审核通知检查结果。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AuditNoticeRunResult {
    pub audit_notice_sent: bool,
    pub pending_items: Vec<AuditNoticeItemResult>,
}

/// 单期待审核数量。
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AuditNoticeItemResult {
    pub project_name: String,
    pub period: String,
    pub video_nums: String,
    pub live_nums: String,
    pub audit_table_url: String,
}

/// 调度器和 HTTP 接口共用的工作流服务。
#[derive(Clone)]
pub struct XingtuWorkflowService {
    pub activity_repo: XingtuActivityConfigRepository,
    pub data_import_repo: XingtuDataImportRepository,
    pub account_repo: XingtuAccountRepository,
    pub message_history_repo: CardMessageHistoryRepository,
    pub workflow_run_repo: WorkflowRunRepository,
    pub session_registry: XingtuSessionRegistry,
    pub lark: LarkClient,
    pub project_lark: ProjectFeishuAppStore,
    write_lock: Arc<Mutex<()>>,
}

impl XingtuWorkflowService {
    pub fn new(
        activity_repo: XingtuActivityConfigRepository,
        data_import_repo: XingtuDataImportRepository,
        account_repo: XingtuAccountRepository,
        message_history_repo: CardMessageHistoryRepository,
        workflow_run_repo: WorkflowRunRepository,
        session_registry: XingtuSessionRegistry,
        lark: LarkClient,
        project_lark: ProjectFeishuAppStore,
    ) -> Self {
        Self {
            activity_repo,
            data_import_repo,
            account_repo,
            message_history_repo,
            workflow_run_repo,
            session_registry,
            lark,
            project_lark,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    /// 接收并保存某个项目星图账号的登录态。
    pub async fn upsert_xingtu_session(
        &self,
        xingtu_account_id: &str,
        session: XingtuSession,
    ) -> anyhow::Result<()> {
        let received_at = self
            .account_repo
            .upsert_session(xingtu_account_id, &session)
            .await?;
        let client = self
            .session_registry
            .set_session(xingtu_account_id, session)
            .await?;
        match verify_and_record_login(&self.account_repo, xingtu_account_id, received_at, &client)
            .await
        {
            Ok(result) if result.valid => {
                if let Err(error) = self
                    .workflow_run_repo
                    .clear_notification("login_invalid", xingtu_account_id)
                    .await
                {
                    tracing::error!(account_id = xingtu_account_id, error = ?error, "清理登录失效通知冷却状态失败");
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(account_id = xingtu_account_id, error = ?error, "登录态已保存，但即时校验未能确认状态");
            }
        }
        Ok(())
    }

    /// 从数据库恢复已保存的登录态到内存注册表。
    pub async fn restore_sessions_from_db(&self) -> anyhow::Result<usize> {
        let sessions = self.account_repo.list_stored_sessions().await?;
        let count = sessions.len();

        for stored in sessions {
            self.session_registry
                .set_session(&stored.xingtu_account_id, stored.session)
                .await?;
        }

        Ok(count)
    }

    /// 执行每日早、手动周期或每日晚工作流。
    ///
    /// 三种工作流共享拉取、导入和同步步骤；只有每日早会额外通知审核。
    pub async fn run_workflow(
        &self,
        kind: WorkflowKind,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<WorkflowRunResult> {
        let _guard = self.write_lock.lock().await;
        self.run_workflow_exclusive(kind, activity_period_id, trigger_source, request_id)
            .await
    }

    /// 仅在当前实例没有写工作流运行或排队时执行。
    ///
    /// 定时器使用此入口，避免上一批耗时过长时把后续固定时点积压成连续补跑。
    /// 返回 `None` 表示当前实例或其他实例已有工作流运行，本次触发已安全跳过。
    pub async fn try_run_scheduled_workflow(
        &self,
        kind: WorkflowKind,
    ) -> anyhow::Result<Option<WorkflowRunResult>> {
        let Ok(_guard) = self.write_lock.try_lock() else {
            return Ok(None);
        };
        match self
            .run_workflow_exclusive(kind, None, "scheduler", None)
            .await
        {
            Ok(result) => Ok(Some(result)),
            Err(error) if error.downcast_ref::<WorkflowBusyError>().is_some() => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn run_workflow_exclusive(
        &self,
        kind: WorkflowKind,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<WorkflowRunResult> {
        let run_id = self
            .begin_exclusive_run(
                kind.trigger_type(),
                activity_period_id,
                trigger_source,
                request_id,
            )
            .await?;
        let outcome = self
            .with_run_heartbeat(
                run_id,
                self.run_workflow_inner(run_id, kind, activity_period_id),
            )
            .await;
        match &outcome {
            Ok(outcome) if outcome.result.failed_activities.is_empty() => {
                self.workflow_run_repo
                    .finish_run_success(run_id, json!({ "result": &outcome.result }))
                    .await?;
            }
            Ok(outcome) => {
                let error_summary = outcome
                    .result
                    .failed_activities
                    .iter()
                    .map(|failure| {
                        format!(
                            "project_id={} activity_period_id={}: {}",
                            failure.project_id, failure.activity_period_id, failure.error
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("；");
                let summary = json!({ "result": &outcome.result });
                if outcome.result.processed_activity_period_ids.is_empty() {
                    self.workflow_run_repo
                        .finish_run_all_projects_failed(run_id, summary, &error_summary)
                        .await?;
                } else {
                    self.workflow_run_repo
                        .finish_run_partial_failure(run_id, summary, &error_summary)
                        .await?;
                }
            }
            Err(error) => {
                self.workflow_run_repo
                    .finish_run_failure(run_id, "failed", "operation_failed", &format!("{error:#}"))
                    .await?;
            }
        }
        self.workflow_run_repo.release_run_lease(run_id).await?;

        if let Err(error) = &outcome {
            self.send_workflow_error_notices(kind, error).await;
        }

        outcome.map(|outcome| outcome.result)
    }

    async fn run_workflow_inner(
        &self,
        workflow_run_id: i64,
        kind: WorkflowKind,
        activity_period_id: Option<i64>,
    ) -> anyhow::Result<WorkflowBatchOutcome> {
        let pull_started_at = Utc::now();
        let activity_scopes = self
            .activity_repo
            .list_workflow_activity_scopes(pull_started_at, activity_period_id)
            .await
            .context("读取当前自动工作流活动失败")?;
        let project_concurrency = workflow_project_concurrency();
        let project_timeout = workflow_project_timeout();
        let project_max_attempts = workflow_project_max_attempts();
        let project_retry_delay = workflow_project_retry_delay();
        tracing::info!(
            workflow = kind.trigger_type(),
            requested_activity_period_id = ?activity_period_id,
            activity_scopes = ?activity_scopes,
            project_concurrency,
            project_timeout_seconds = project_timeout.as_secs(),
            project_max_attempts,
            project_retry_delay_seconds = project_retry_delay.as_secs(),
            "自动工作流已确定并行项目范围"
        );
        let mut outcomes = stream::iter(activity_scopes.into_iter().enumerate())
            .map(|(index, activity_scope)| {
                let service = self.clone();
                async move {
                    let result = service
                        .run_activity_workflow_with_retry(
                            workflow_run_id,
                            kind,
                            activity_scope.clone(),
                            pull_started_at,
                            index > 0,
                            project_timeout,
                            project_max_attempts,
                            project_retry_delay,
                        )
                        .await;
                    if let Err(error) = &result {
                        service.send_workflow_error_notices(kind, error).await;
                    }
                    (activity_scope, result)
                }
            })
            .buffer_unordered(project_concurrency)
            .collect::<Vec<_>>()
            .await;
        outcomes.sort_by_key(|(scope, _)| scope.activity_period_id);
        Ok(aggregate_activity_outcomes(workflow_run_id, kind, outcomes))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_activity_workflow_with_retry(
        &self,
        workflow_run_id: i64,
        kind: WorkflowKind,
        activity_scope: WorkflowActivityScope,
        pull_started_at: chrono::DateTime<Utc>,
        jitter_before_first_export: bool,
        project_timeout: Duration,
        max_attempts: u32,
        retry_delay: Duration,
    ) -> anyhow::Result<ActivityWorkflowResult> {
        let deadline = tokio::time::Instant::now() + project_timeout;

        for attempt in 1..=max_attempts {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            tracing::info!(
                workflow = kind.trigger_type(),
                project_id = activity_scope.project_id,
                activity_period_id = activity_scope.activity_period_id,
                attempt,
                max_attempts,
                remaining_seconds = remaining.as_secs(),
                "开始执行项目工作流尝试"
            );
            let result = match tokio::time::timeout(
                remaining,
                self.run_activity_workflow(
                    workflow_run_id,
                    kind,
                    activity_scope.clone(),
                    pull_started_at,
                    jitter_before_first_export,
                ),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    let message = format!(
                        "活动期次 `{}` account_id={} 执行超过 {} 秒，已取消并继续处理后续项目",
                        activity_scope.activity_period_id,
                        activity_scope.xingtu_account_id,
                        project_timeout.as_secs()
                    );
                    if let Err(error) = self
                        .workflow_run_repo
                        .fail_running_steps_for_activity(
                            workflow_run_id,
                            activity_scope.activity_period_id,
                            "项目工作流执行超时，已取消当前步骤并释放并发槽",
                        )
                        .await
                    {
                        tracing::error!(
                            workflow_run_id,
                            activity_period_id = activity_scope.activity_period_id,
                            error = ?error,
                            "记录项目工作流超时失败"
                        );
                    }
                    return Err(anyhow!(message));
                }
            };

            match result {
                Ok(result) => {
                    if attempt > 1 {
                        tracing::info!(
                            workflow = kind.trigger_type(),
                            project_id = activity_scope.project_id,
                            activity_period_id = activity_scope.activity_period_id,
                            attempt,
                            "项目工作流自动重试成功"
                        );
                    }
                    return Ok(result);
                }
                Err(error) if attempt < max_attempts && is_retryable_workflow_error(&error) => {
                    let delay = retry_delay_for_attempt(retry_delay, attempt);
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if delay >= remaining {
                        return Err(error).context(format!(
                            "活动期次 `{}` 已没有足够的项目执行预算用于自动重试",
                            activity_scope.activity_period_id
                        ));
                    }
                    tracing::warn!(
                        workflow = kind.trigger_type(),
                        project_id = activity_scope.project_id,
                        activity_period_id = activity_scope.activity_period_id,
                        attempt,
                        next_attempt = attempt + 1,
                        retry_delay_seconds = delay.as_secs(),
                        error = ?error,
                        "项目工作流发生可恢复错误，将自动重试"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(error) => {
                    if attempt < max_attempts {
                        tracing::warn!(
                            workflow = kind.trigger_type(),
                            project_id = activity_scope.project_id,
                            activity_period_id = activity_scope.activity_period_id,
                            attempt,
                            error = ?error,
                            "项目工作流发生确定性错误，不执行无效重试"
                        );
                    }
                    return Err(error).context(format!(
                        "活动期次 `{}` 工作流执行失败（尝试 {attempt}/{max_attempts}）",
                        activity_scope.activity_period_id
                    ));
                }
            }
        }

        Err(anyhow!(
            "活动期次 `{}` 已耗尽 {} 秒项目执行预算",
            activity_scope.activity_period_id,
            project_timeout.as_secs()
        ))
    }

    async fn run_activity_workflow(
        &self,
        workflow_run_id: i64,
        kind: WorkflowKind,
        activity_scope: WorkflowActivityScope,
        pull_started_at: chrono::DateTime<Utc>,
        jitter_before_first_export: bool,
    ) -> anyhow::Result<ActivityWorkflowResult> {
        let project_id = activity_scope.project_id;
        let activity_period_id = activity_scope.activity_period_id;
        let xingtu_account_id = activity_scope.xingtu_account_id;
        let audit_notice_enabled = activity_scope.audit_notice_enabled;
        let project_lark = self
            .project_lark
            .client_for_project(project_id)
            .await
            .with_context(|| {
                format!(
                    "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 初始化项目 {project_id} 的飞书客户端失败"
                )
            })?;
        tracing::info!(
            workflow = kind.trigger_type(),
            project_id,
            activity_period_id,
            xingtu_account_id,
            "开始执行项目完整工作流"
        );

        let trace = self
            .tracked_step(workflow_run_id, activity_period_id, "xingtu_export", async {
                run_xingtu_trace_once_with_registry(
                    &self.activity_repo,
                    &self.session_registry,
                    XingtuTraceRunOptions {
                        export_options: ExportTaskOptions::default(),
                        activity_period_id: Some(activity_period_id),
                        jitter_before_first_export,
                        trigger_type: kind.trigger_type().to_string(),
                        is_daily_final: kind.is_daily_final(),
                        pull_started_at,
                        created_by: format!("workflow:{}", kind.trigger_type()),
                    },
                )
                .await
                .with_context(|| {
                    format!(
                        "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 拉取星图源数据链接失败"
                    )
                })
            })
            .await?;

        let pending_import = self
            .tracked_step(workflow_run_id, activity_period_id, "pending_import", async {
                import_pending_feishu_sources_for_project(
                    &self.data_import_repo,
                    &project_lark,
                    200,
                    Some(activity_period_id),
                    project_id,
                )
                .await
                .with_context(|| {
                    format!(
                        "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 导入 pending 来源失败"
                    )
                })
            })
            .await?;

        let synced_activities = self
            .tracked_step(workflow_run_id, activity_period_id, "table_sync", async {
                let activity_configs = self
                    .activity_repo
                    .list_sync_activity_configs(
                        self.data_import_repo.clone(),
                        pull_started_at,
                        Some(activity_period_id),
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 读取同步配置失败"
                        )
                    })?;
                let count = activity_configs.len();
                run_activity_sync_workflow_with_client(project_lark.clone(), activity_configs)
                    .await
                    .with_context(|| {
                        format!(
                            "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 同步数据到飞书多维表失败"
                        )
                    })?;
                Ok(count)
            })
            .await?;

        let audit_result_sync = if kind.is_daily_final() {
            tracing::info!(
                workflow = kind.trigger_type(),
                activity_period_id,
                "开始从审核表同步审核结果"
            );
            Some(
                self.tracked_step(
                    workflow_run_id,
                    activity_period_id,
                    "audit_result_sync",
                    async {
                        self.sync_audit_results_from_db(Some(activity_period_id))
                            .await
                            .with_context(|| {
                                format!(
                                    "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 从审核表同步结果失败"
                                )
                            })
                    },
                )
                .await?,
            )
        } else {
            None
        };

        let audit_notice_sent = if kind.should_notify_audit() && audit_notice_enabled {
            self.tracked_step(
                workflow_run_id,
                activity_period_id,
                "audit_notice",
                async {
                    self.run_audit_notice_from_db(Some(activity_period_id), true)
                        .await
                        .with_context(|| {
                            format!(
                                "活动期次 `{activity_period_id}` account_id={xingtu_account_id} 发送审核通知失败"
                            )
                        })
                },
            )
            .await?
            .audit_notice_sent
        } else if kind.should_notify_audit() {
            tracing::info!(
                project_id,
                activity_period_id,
                "该期次已关闭审核通知，跳过通知步骤"
            );
            false
        } else {
            false
        };

        tracing::info!(
            workflow = kind.trigger_type(),
            project_id,
            activity_period_id,
            xingtu_account_id,
            "项目完整工作流执行完成"
        );
        Ok(ActivityWorkflowResult {
            activity_period_id,
            trace,
            pending_import,
            synced_activities,
            audit_result_sync,
            audit_notice_sent,
        })
    }

    /// 只导入已有 pending 来源。
    pub async fn import_pending_sources(
        &self,
        limit: i64,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<PendingImportResult> {
        let _guard = self.write_lock.lock().await;
        let run_id = self
            .begin_exclusive_run(
                "pending_import",
                activity_period_id,
                trigger_source,
                request_id,
            )
            .await?;
        let operation =
            self.tracked_optional_step(run_id, activity_period_id, "pending_import", async {
                let project_ids = self
                    .data_import_repo
                    .list_pending_project_ids(activity_period_id)
                    .await?;
                let mut total = PendingImportResult::default();
                let mut remaining = limit.max(1);
                for project_id in project_ids {
                    if remaining == 0 {
                        break;
                    }
                    let lark = self.project_lark.client_for_project(project_id).await?;
                    let result = import_pending_feishu_sources_for_project(
                        &self.data_import_repo,
                        &lark,
                        remaining,
                        activity_period_id,
                        project_id,
                    )
                    .await?;
                    remaining = remaining.saturating_sub(result.discovered_sources as i64);
                    merge_pending_import_result(&mut total, result);
                }
                Ok(total)
            });
        let result = self.with_run_heartbeat(run_id, operation).await;
        self.finish_serializable_run(run_id, &result).await?;
        self.workflow_run_repo.release_run_lease(run_id).await?;
        result
    }

    /// 管理端对单个 failed/dead-letter 来源执行精确重试。
    pub async fn retry_failed_source_only(
        &self,
        feishu_source_id: i64,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<PendingImportResult> {
        let _guard = self.write_lock.lock().await;
        let run_id = self
            .begin_exclusive_run("source_retry", None, trigger_source, request_id)
            .await?;
        let operation = self.tracked_optional_step(run_id, None, "source_retry", async {
            if !self
                .data_import_repo
                .retry_failed_source(feishu_source_id)
                .await?
            {
                return Err(anyhow!("未找到可重试来源：{feishu_source_id}"));
            }
            let project_id = self
                .data_import_repo
                .project_id_for_source(feishu_source_id)
                .await?
                .ok_or_else(|| anyhow!("未找到来源所属项目：{feishu_source_id}"))?;
            let lark = self.project_lark.client_for_project(project_id).await?;
            import_feishu_source_by_id(&self.data_import_repo, &lark, feishu_source_id).await
        });
        let result = self.with_run_heartbeat(run_id, operation).await;
        self.finish_serializable_run(run_id, &result).await?;
        self.workflow_run_repo.release_run_lease(run_id).await?;
        result
    }

    /// 只统计待审核数量并发送审核通知，不执行拉取、导入或同步。
    pub async fn run_audit_notice_only(
        &self,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<AuditNoticeRunResult> {
        let _guard = self.write_lock.lock().await;
        let run_id = self
            .begin_exclusive_run(
                "audit_notice",
                activity_period_id,
                trigger_source,
                request_id,
            )
            .await?;
        let operation =
            self.tracked_optional_step(run_id, activity_period_id, "audit_notice", async {
                self.run_audit_notice_from_db(activity_period_id, activity_period_id.is_none())
                    .await
            });
        let result = self.with_run_heartbeat(run_id, operation).await;
        self.finish_serializable_run(run_id, &result).await?;
        self.workflow_run_repo.release_run_lease(run_id).await?;
        result
    }

    /// 只从当前启用活动的审核表回写审核结果，不执行其他同步步骤。
    pub async fn sync_audit_results_only(
        &self,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<AuditResultSyncResult> {
        let _guard = self.write_lock.lock().await;
        let run_id = self
            .begin_exclusive_run(
                "audit_result_sync",
                activity_period_id,
                trigger_source,
                request_id,
            )
            .await?;
        let operation =
            self.tracked_optional_step(run_id, activity_period_id, "audit_result_sync", async {
                self.sync_audit_results_from_db(activity_period_id).await
            });
        let result = self.with_run_heartbeat(run_id, operation).await;
        self.finish_serializable_run(run_id, &result).await?;
        self.workflow_run_repo.release_run_lease(run_id).await?;
        result
    }

    /// 只同步直播/视频手动登记数据，不执行星图拉取、来源导入或审核通知。
    pub async fn sync_manual_registrations_only(
        &self,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<ManualRegistrationSyncResult> {
        let _guard = self.write_lock.lock().await;
        let run_id = self
            .begin_exclusive_run(
                "manual_sync",
                activity_period_id,
                trigger_source,
                request_id,
            )
            .await?;
        let operation =
            self.tracked_optional_step(run_id, activity_period_id, "manual_sync", async {
                self.sync_manual_registrations_inner(activity_period_id)
                    .await
            });
        let result = self.with_run_heartbeat(run_id, operation).await;
        self.finish_serializable_run(run_id, &result).await?;
        self.workflow_run_repo.release_run_lease(run_id).await?;
        result
    }

    async fn sync_manual_registrations_inner(
        &self,
        activity_period_id: Option<i64>,
    ) -> anyhow::Result<ManualRegistrationSyncResult> {
        let activity_configs = self
            .activity_repo
            .list_manual_sync_activity_configs(self.data_import_repo.clone(), activity_period_id)
            .await
            .context("读取手动登记同步配置失败")?;
        let result = ManualRegistrationSyncResult {
            synced_activities: activity_configs.len(),
            live_configs: activity_configs
                .iter()
                .filter(|activity| activity.live.is_some())
                .count(),
            video_configs: activity_configs
                .iter()
                .filter(|activity| activity.video.is_some())
                .count(),
        };

        tracing::info!(
            activities = result.synced_activities,
            live_configs = result.live_configs,
            video_configs = result.video_configs,
            "开始执行手动登记专项同步"
        );
        let mut configs_by_project = BTreeMap::<i64, Vec<_>>::new();
        for config in activity_configs {
            configs_by_project
                .entry(config.project_id)
                .or_default()
                .push(config);
        }
        for (project_id, configs) in configs_by_project {
            let lark = self.project_lark.client_for_project(project_id).await?;
            run_activity_sync_workflow_with_client(lark, configs)
                .await
                .with_context(|| format!("同步项目 {project_id} 的手动登记数据失败"))?;
        }
        tracing::info!("手动登记专项同步完成");

        Ok(result)
    }

    async fn tracked_step<T, F>(
        &self,
        run_id: i64,
        activity_period_id: i64,
        step_name: &str,
        operation: F,
    ) -> anyhow::Result<T>
    where
        T: Serialize,
        F: Future<Output = anyhow::Result<T>>,
    {
        self.tracked_optional_step(run_id, Some(activity_period_id), step_name, operation)
            .await
    }

    async fn tracked_optional_step<T, F>(
        &self,
        run_id: i64,
        activity_period_id: Option<i64>,
        step_name: &str,
        operation: F,
    ) -> anyhow::Result<T>
    where
        T: Serialize,
        F: Future<Output = anyhow::Result<T>>,
    {
        let step_id = self
            .workflow_run_repo
            .start_step(run_id, activity_period_id, step_name, None)
            .await?;
        let result = operation.await;
        match &result {
            Ok(value) => {
                self.workflow_run_repo
                    .finish_step_success(step_id, json!({ "result": value }))
                    .await?;
            }
            Err(error) => {
                self.workflow_run_repo
                    .finish_step_failure(step_id, &format!("{error:#}"))
                    .await?;
            }
        }
        result
    }

    async fn with_run_heartbeat<T, F>(&self, run_id: i64, operation: F) -> anyhow::Result<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        tokio::pin!(operation);
        let mut heartbeat =
            tokio::time::interval(Duration::from_secs(WORKFLOW_LOCK_HEARTBEAT_SECONDS));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                outcome = &mut operation => break outcome,
                _ = heartbeat.tick() => {
                    match self.workflow_run_repo.heartbeat_run(run_id).await {
                        Ok(true) => {}
                        Ok(false) => break Err(anyhow!(
                            "工作流运行租约或台账已失效，已停止当前工作流"
                        )),
                        Err(error) => break Err(error).context(
                            "续租工作流运行心跳失败，已停止当前工作流以避免跨实例重复执行",
                        ),
                    }
                }
            }
        }
    }

    async fn begin_exclusive_run(
        &self,
        kind: &str,
        activity_period_id: Option<i64>,
        trigger_source: &str,
        request_id: Option<&str>,
    ) -> anyhow::Result<i64> {
        let run_id = self
            .workflow_run_repo
            .start_run(kind, activity_period_id, trigger_source, request_id)
            .await?;
        let acquired = match self.workflow_run_repo.try_acquire_run_lease(run_id).await {
            Ok(acquired) => acquired,
            Err(error) => {
                if let Err(finish_error) = self
                    .workflow_run_repo
                    .finish_run_failure(
                        run_id,
                        "failed",
                        "lock_failed",
                        &format!("获取跨实例工作流锁失败：{error}"),
                    )
                    .await
                {
                    tracing::error!(run_id, error = ?finish_error, "记录工作流锁故障失败");
                }
                return Err(error).context("获取跨实例工作流锁失败");
            }
        };
        if !acquired {
            self.workflow_run_repo
                .finish_run_failure(run_id, "blocked", "workflow_busy", "已有写工作流正在运行")
                .await?;
            return Err(WorkflowBusyError.into());
        };
        Ok(run_id)
    }

    async fn finish_serializable_run<T>(
        &self,
        run_id: i64,
        result: &anyhow::Result<T>,
    ) -> anyhow::Result<()>
    where
        T: Serialize,
    {
        match result {
            Ok(value) => {
                self.workflow_run_repo
                    .finish_run_success(run_id, json!({ "result": value }))
                    .await
            }
            Err(error) => {
                self.workflow_run_repo
                    .finish_run_failure(run_id, "failed", "operation_failed", &format!("{error:#}"))
                    .await
            }
        }
    }

    /// 检查单个星图账号登录态。
    pub async fn check_single_login(
        &self,
        account: &XingtuProjectAccount,
    ) -> anyhow::Result<LoginCheckResult> {
        let (received_at, session) = self
            .account_repo
            .session_for_check(&account.xingtu_account_id)
            .await?;
        let client = crate::xingtu::XingtuClient::new()?;
        client.set_session(session).await?;
        let check = verify_and_record_login(
            &self.account_repo,
            &account.xingtu_account_id,
            received_at,
            &client,
        )
        .await;

        match check {
            Ok(result) => {
                let notice_sent = if result.valid {
                    if let Err(error) = self
                        .workflow_run_repo
                        .clear_notification("login_invalid", &account.xingtu_account_id)
                        .await
                    {
                        tracing::error!(
                            account_id = %account.xingtu_account_id,
                            error = ?error,
                            "清理登录失效通知冷却状态失败"
                        );
                    }
                    false
                } else {
                    self.send_login_invalid_notice(account, result.status_message.as_deref())
                        .await
                        .is_some()
                };

                Ok(LoginCheckResult {
                    xingtu_account_id: account.xingtu_account_id.clone(),
                    project: account.project.clone(),
                    valid: result.valid,
                    notice_sent,
                    status_message: result.status_message,
                })
            }
            Err(error) => Err(error.context("登录态检测失败，未修改有效性或发送失效通知")),
        }
    }

    /// 巡检所有启用的星图账号登录态。
    pub async fn check_all_logins(&self) -> anyhow::Result<Vec<LoginCheckResult>> {
        let accounts = self.account_repo.list_login_check_accounts().await?;
        let mut results = Vec::with_capacity(accounts.len());
        let mut failed = Vec::new();

        for account in accounts {
            match self.check_single_login(&account).await {
                Ok(result) => results.push(result),
                Err(error) => {
                    tracing::warn!(account_id = %account.xingtu_account_id, error = ?error, "账号检测失败，继续巡检其他账号");
                    failed.push(account.xingtu_account_id);
                }
            }
        }
        if !failed.is_empty() {
            return Err(anyhow!(
                "登录态巡检完成：成功 {} 个，检测失败 {} 个（{}）；检测失败不代表登录失效",
                results.len(),
                failed.len(),
                failed.join(",")
            ));
        }
        Ok(results)
    }

    async fn send_login_invalid_notice(
        &self,
        account: &XingtuProjectAccount,
        status_message: Option<&str>,
    ) -> Option<SendMessageResult> {
        let error_detail = login_invalid_error_detail(&account.xingtu_account_id, status_message);
        self.send_error_notice(
            account,
            "星图登陆状态失效",
            &error_detail,
            NotificationGuard {
                category: "login_invalid",
                scope: &account.xingtu_account_id,
                payload: status_message.unwrap_or("invalid"),
                cooldown: Duration::from_secs(12 * 60 * 60),
            },
        )
        .await
    }

    async fn send_workflow_error_notices(&self, kind: WorkflowKind, error: &anyhow::Error) {
        let accounts = match self.account_repo.list_accounts().await {
            Ok(accounts) => accounts,
            Err(account_error) => {
                tracing::error!(
                    "工作流失败后查询通知账号失败：workflow={} error={account_error:?}",
                    kind.trigger_type()
                );
                return;
            }
        };
        let error_chain = format!("{error:#}");
        let error_type = classify_workflow_error(&error_chain);
        let notice_accounts = select_workflow_error_notice_accounts(&accounts, &error_chain);

        for account in notice_accounts {
            let error_detail =
                workflow_error_detail(&account.xingtu_account_id, kind, error_type, error);
            if self
                .send_error_notice(
                    account,
                    error_type,
                    &error_detail,
                    NotificationGuard {
                        category: "workflow_error",
                        scope: &format!("{}:{}", account.xingtu_account_id, kind.trigger_type()),
                        payload: error_type,
                        cooldown: Duration::from_secs(60 * 60),
                    },
                )
                .await
                .is_none()
            {
                tracing::error!(
                    "发送工作流错误通知失败：workflow={} account_id={}",
                    kind.trigger_type(),
                    account.xingtu_account_id
                );
            }
        }
    }

    async fn send_error_notice(
        &self,
        account: &XingtuProjectAccount,
        error_type: &str,
        error_detail: &str,
        guard: NotificationGuard<'_>,
    ) -> Option<SendMessageResult> {
        let receiver = account.message_receiver().ok()?;
        let claimed = match self
            .workflow_run_repo
            .claim_notification(guard.category, guard.scope, guard.payload, guard.cooldown)
            .await
        {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!(error = ?error, guard_category = guard.category, guard_scope = guard.scope, "申请通知去重租约失败");
                return None;
            }
        };
        if !claimed {
            tracing::info!(
                guard_category = guard.category,
                guard_scope = guard.scope,
                "相同业务通知仍在冷却窗口，跳过发送"
            );
            return None;
        }
        let notice = XingtuLoginNoticeConfig {
            template_id: account.login_notice_card_template_id.clone(),
            ops_ids: account.ops_ids_text(),
            project_name: account.project_name(),
            error_type: error_type.to_string(),
            error_detail: error_detail.to_string(),
        };

        let project_lark = match self
            .project_lark
            .resolved_client_for_project(account.project_id)
            .await
        {
            Ok(client) => client,
            Err(error) => {
                tracing::error!(project_id = account.project_id, error = ?error, "初始化项目飞书客户端失败，无法发送错误通知");
                return None;
            }
        };
        match FeishuImClient::new(&project_lark.client)
            .send_xingtu_login_notice(&receiver, &notice)
            .await
        {
            Ok(result) => {
                let project_name = account.project_name();
                self.message_history_repo
                    .record_sent_message(
                        result.message_id.as_deref(),
                        CardMessageCategory::ErrorLog,
                        format!("{project_name}：{error_type}"),
                        &receiver,
                        Some(&project_name),
                        Some(account.project_id),
                        project_lark.feishu_app_id,
                        None,
                    )
                    .await;
                if let Err(error) = self
                    .workflow_run_repo
                    .mark_notification_sent(guard.category, guard.scope)
                    .await
                {
                    tracing::error!(error = ?error, guard_category = guard.category, guard_scope = guard.scope, "更新通知去重状态失败");
                }
                Some(result)
            }
            Err(error) => {
                if let Err(release_error) = self
                    .workflow_run_repo
                    .release_notification(guard.category, guard.scope)
                    .await
                {
                    tracing::error!(error = ?release_error, guard_category = guard.category, guard_scope = guard.scope, "释放通知去重租约失败");
                }
                tracing::error!(
                    "发送星图/工作流错误通知失败：account_id={} error_type={} error={error:?}",
                    account.xingtu_account_id,
                    error_type
                );
                None
            }
        }
    }

    async fn sync_audit_results_from_db(
        &self,
        activity_period_id: Option<i64>,
    ) -> anyhow::Result<AuditResultSyncResult> {
        let configs = self
            .activity_repo
            .list_audit_result_sync_configs(activity_period_id)
            .await?;
        let mut configs_by_project = BTreeMap::<i64, Vec<_>>::new();
        for config in configs {
            configs_by_project
                .entry(config.project_id)
                .or_default()
                .push(config);
        }
        let mut total = AuditResultSyncResult::default();
        for (project_id, configs) in configs_by_project {
            let lark = self.project_lark.client_for_project(project_id).await?;
            let result = sync_audit_results_to_database(&lark, &self.data_import_repo, configs)
                .await
                .with_context(|| format!("同步项目 {project_id} 的审核结果失败"))?;
            total.tables_processed += result.tables_processed;
            total.records_read += result.records_read;
            total.reviewed_records += result.reviewed_records;
            total.database_rows_updated += result.database_rows_updated;
        }
        Ok(total)
    }

    async fn run_audit_notice_from_db(
        &self,
        activity_period_id: Option<i64>,
        respect_tracking_window: bool,
    ) -> anyhow::Result<AuditNoticeRunResult> {
        let notice_configs = self
            .activity_repo
            .build_audit_notice_configs_from_db(
                respect_tracking_window.then(Utc::now),
                activity_period_id,
            )
            .await?;

        if notice_configs.is_empty() {
            return Ok(AuditNoticeRunResult {
                audit_notice_sent: false,
                pending_items: Vec::new(),
            });
        }

        let mut pending_items = Vec::new();
        let mut audit_notice_sent = false;

        for notice_config in notice_configs {
            let project_data_lark = self
                .project_lark
                .client_for_project(notice_config.project_id)
                .await?;
            let project_name = notice_config.project_name.clone();
            let audit_info = build_pending_audit_info(&project_data_lark, &notice_config)
                .await
                .with_context(|| format!("构建项目 `{project_name}` 审核通知卡片参数失败"))?;
            pending_items.extend(audit_info.iter().map(|item| AuditNoticeItemResult {
                project_name: project_name.clone(),
                period: item.period.clone(),
                video_nums: item.video_nums.clone(),
                live_nums: item.live_nums.clone(),
                audit_table_url: item.audit_table_url.clone(),
            }));

            if audit_info.is_empty() {
                tracing::info!(project = %project_name, "项目没有待审核记录，跳过审核通知");
                continue;
            }
            if notice_config.auditor_ids.trim().is_empty() {
                tracing::info!(project = %project_name, "项目没有启用的审核人，跳过审核通知");
                continue;
            }

            let summary = audit_notice_summary(&project_name, &audit_info);
            let guard_scope = format!("{}:{}", project_name, notice_config.receiver.receive_id);
            let claimed = self
                .workflow_run_repo
                .claim_notification(
                    "audit",
                    &guard_scope,
                    &summary,
                    Duration::from_secs(12 * 60 * 60),
                )
                .await?;
            if !claimed {
                tracing::info!(project = %project_name, "待审核集合未变化且仍在冷却窗口，跳过重复通知");
                continue;
            }
            let card = AuditReviewNoticeConfig::with_template(
                notice_config.card_template_id.trim(),
                notice_config.auditor_ids.trim(),
                notice_config.project_name.trim(),
                audit_info,
            );
            let notice_lark = self
                .project_lark
                .resolved_client_for_audit_config(
                    notice_config.project_id,
                    notice_config.sender_feishu_app_id,
                )
                .await
                .with_context(|| format!("初始化项目 `{project_name}` 的审核通知飞书应用失败"))?;
            let result = FeishuImClient::new(&notice_lark.client)
                .send_audit_review_notice(&notice_config.receiver, &card)
                .await
                .with_context(|| format!("发送项目 `{project_name}` 审核通知失败"));
            let result = match result {
                Ok(result) => result,
                Err(error) => {
                    self.workflow_run_repo
                        .release_notification("audit", &guard_scope)
                        .await?;
                    return Err(error);
                }
            };
            tracing::info!(
                project = %project_name,
                message_id = ?result.message_id,
                "项目审核通知发送完成"
            );
            self.message_history_repo
                .record_sent_message(
                    result.message_id.as_deref(),
                    CardMessageCategory::Audit,
                    summary,
                    &notice_config.receiver,
                    Some(&project_name),
                    Some(notice_config.project_id),
                    notice_lark.feishu_app_id,
                    None,
                )
                .await;
            self.workflow_run_repo
                .mark_notification_sent("audit", &guard_scope)
                .await?;
            audit_notice_sent = true;
        }

        Ok(AuditNoticeRunResult {
            audit_notice_sent,
            pending_items,
        })
    }
}

fn audit_notice_summary(
    project_name: &str,
    audit_info: &[crate::lark::im::AuditInfoItem],
) -> String {
    let periods = audit_info
        .iter()
        .map(|item| {
            format!(
                "{}（视频 {}，直播 {}）",
                item.period, item.video_nums, item.live_nums
            )
        })
        .collect::<Vec<_>>()
        .join("；");
    format!("{project_name} 审核通知：{periods}")
}

fn workflow_project_concurrency() -> usize {
    let Some(value) = env::var("WORKFLOW_PROJECT_CONCURRENCY")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return DEFAULT_PROJECT_CONCURRENCY;
    };
    match value.parse::<usize>() {
        Ok(value @ 1..=MAX_PROJECT_CONCURRENCY) => value,
        _ => {
            tracing::warn!(
                value,
                default = DEFAULT_PROJECT_CONCURRENCY,
                "WORKFLOW_PROJECT_CONCURRENCY 无效，使用默认值"
            );
            DEFAULT_PROJECT_CONCURRENCY
        }
    }
}

fn workflow_project_timeout() -> Duration {
    Duration::from_secs(parse_workflow_project_timeout_seconds(
        env::var("WORKFLOW_PROJECT_TIMEOUT_SECONDS").ok().as_deref(),
    ))
}

fn parse_workflow_project_timeout_seconds(value: Option<&str>) -> u64 {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_PROJECT_TIMEOUT_SECONDS;
    };
    match value.parse::<u64>() {
        Ok(seconds) => seconds.clamp(MIN_PROJECT_TIMEOUT_SECONDS, MAX_PROJECT_TIMEOUT_SECONDS),
        Err(error) => {
            tracing::warn!(
                value,
                error = ?error,
                default_seconds = DEFAULT_PROJECT_TIMEOUT_SECONDS,
                "WORKFLOW_PROJECT_TIMEOUT_SECONDS 无效，使用默认值"
            );
            DEFAULT_PROJECT_TIMEOUT_SECONDS
        }
    }
}

fn workflow_project_max_attempts() -> u32 {
    parse_workflow_project_max_attempts(env::var("WORKFLOW_PROJECT_MAX_ATTEMPTS").ok().as_deref())
}

fn parse_workflow_project_max_attempts(value: Option<&str>) -> u32 {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_PROJECT_MAX_ATTEMPTS;
    };
    match value.parse::<u32>() {
        Ok(attempts) => attempts.clamp(1, MAX_PROJECT_MAX_ATTEMPTS),
        Err(error) => {
            tracing::warn!(
                value,
                error = ?error,
                default = DEFAULT_PROJECT_MAX_ATTEMPTS,
                "WORKFLOW_PROJECT_MAX_ATTEMPTS 无效，使用默认值"
            );
            DEFAULT_PROJECT_MAX_ATTEMPTS
        }
    }
}

fn workflow_project_retry_delay() -> Duration {
    Duration::from_secs(parse_workflow_project_retry_delay_seconds(
        env::var("WORKFLOW_PROJECT_RETRY_DELAY_SECONDS")
            .ok()
            .as_deref(),
    ))
}

fn parse_workflow_project_retry_delay_seconds(value: Option<&str>) -> u64 {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return DEFAULT_PROJECT_RETRY_DELAY_SECONDS;
    };
    match value.parse::<u64>() {
        Ok(seconds) => seconds.clamp(
            MIN_PROJECT_RETRY_DELAY_SECONDS,
            MAX_PROJECT_RETRY_DELAY_SECONDS,
        ),
        Err(error) => {
            tracing::warn!(
                value,
                error = ?error,
                default_seconds = DEFAULT_PROJECT_RETRY_DELAY_SECONDS,
                "WORKFLOW_PROJECT_RETRY_DELAY_SECONDS 无效，使用默认值"
            );
            DEFAULT_PROJECT_RETRY_DELAY_SECONDS
        }
    }
}

fn retry_delay_for_attempt(base_delay: Duration, completed_attempts: u32) -> Duration {
    let multiplier = 1_u64 << completed_attempts.saturating_sub(1).min(8);
    Duration::from_secs(
        base_delay
            .as_secs()
            .saturating_mul(multiplier)
            .min(MAX_PROJECT_RETRY_DELAY_SECONDS),
    )
}

fn is_retryable_workflow_error(error: &anyhow::Error) -> bool {
    let message = format!("{error:#}");
    let lowercase = message.to_ascii_lowercase();
    let permanent_markers = [
        "未登录",
        "登录态",
        "登陆态",
        "未配置",
        "不能为空",
        "不支持",
        "不存在或未启用",
        "fieldnamenotfound",
        "permission denied",
        "forbidden",
        "cookie",
        "csrf",
    ];

    !permanent_markers
        .iter()
        .any(|marker| message.contains(marker) || lowercase.contains(marker))
}

fn bounded_workflow_error(error: &anyhow::Error) -> String {
    const MAX_CHARS: usize = 4_000;
    format!("{error:#}").chars().take(MAX_CHARS).collect()
}

fn aggregate_activity_outcomes(
    workflow_run_id: i64,
    kind: WorkflowKind,
    outcomes: Vec<(
        WorkflowActivityScope,
        anyhow::Result<ActivityWorkflowResult>,
    )>,
) -> WorkflowBatchOutcome {
    let mut trace = TraceRoundResult::default();
    let mut pending_import = PendingImportResult::default();
    let mut synced_activities = 0;
    let mut audit_result_sync = kind.is_daily_final().then(AuditResultSyncResult::default);
    let mut audit_notice_sent = false;
    let mut processed_activity_period_ids = Vec::new();
    let mut failed_activities = Vec::new();

    for (scope, result) in outcomes {
        match result {
            Ok(activity) => {
                processed_activity_period_ids.push(activity.activity_period_id);
                trace.traced_count += activity.trace.traced_count;
                trace.skipped_count += activity.trace.skipped_count;
                trace.results.extend(activity.trace.results);
                merge_pending_import_result(&mut pending_import, activity.pending_import);
                synced_activities += activity.synced_activities;
                audit_notice_sent |= activity.audit_notice_sent;
                if let (Some(total), Some(current)) =
                    (audit_result_sync.as_mut(), activity.audit_result_sync)
                {
                    merge_audit_result_sync_result(total, current);
                }
            }
            Err(error) => {
                tracing::error!(
                    workflow = kind.trigger_type(),
                    project_id = scope.project_id,
                    activity_period_id = scope.activity_period_id,
                    xingtu_account_id = %scope.xingtu_account_id,
                    error = ?error,
                    "单个项目工作流失败，其他项目不受影响"
                );
                failed_activities.push(WorkflowActivityFailure {
                    project_id: scope.project_id,
                    activity_period_id: scope.activity_period_id,
                    xingtu_account_id: scope.xingtu_account_id,
                    error: bounded_workflow_error(&error),
                });
            }
        }
    }

    WorkflowBatchOutcome {
        result: WorkflowRunResult {
            workflow_run_id,
            workflow_kind: kind,
            processed_activity_period_ids,
            trace,
            pending_import,
            synced_activities,
            audit_result_sync,
            audit_notice_sent,
            failed_activities,
        },
    }
}

fn merge_pending_import_result(total: &mut PendingImportResult, current: PendingImportResult) {
    total.discovered_sources += current.discovered_sources;
    total.imported_sources += current.imported_sources;
    total.partial_sources += current.partial_sources;
    total.failed_sources += current.failed_sources;
    total.dead_lettered_sources += current.dead_lettered_sources;
    total.persisted_rows += current.persisted_rows;
    total.quarantined_rows += current.quarantined_rows;
    total.failures.extend(current.failures);
}

fn merge_audit_result_sync_result(
    total: &mut AuditResultSyncResult,
    current: AuditResultSyncResult,
) {
    total.tables_processed += current.tables_processed;
    total.records_read += current.records_read;
    total.reviewed_records += current.reviewed_records;
    total.database_rows_updated += current.database_rows_updated;
}

fn select_workflow_error_notice_accounts<'a>(
    accounts: &'a [XingtuProjectAccount],
    error_chain: &str,
) -> Vec<&'a XingtuProjectAccount> {
    let has_account_match = accounts
        .iter()
        .any(|account| error_chain.contains(&account.xingtu_account_id));
    let mut receiver_keys = BTreeSet::new();

    accounts
        .iter()
        .filter(|account| !has_account_match || error_chain.contains(&account.xingtu_account_id))
        .filter(|account| {
            receiver_keys.insert((
                account.receive_id_type.as_str(),
                account.receive_id.as_str(),
            ))
        })
        .collect()
}

fn login_invalid_error_detail(xingtu_account_id: &str, status_message: Option<&str>) -> String {
    let mut lines = vec![
        "星图登陆态失效，请及时更新星图登陆态。".to_string(),
        format!("账号ID:{xingtu_account_id}"),
    ];

    if let Some(message) = status_message
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        lines.push(format!("错误信息:{message}"));
    }

    lines.push(beijing_timestamp());
    lines.join("\n")
}

fn classify_workflow_error(error_chain: &str) -> &'static str {
    let lowercase = error_chain.to_ascii_lowercase();
    if error_chain.contains("未登录")
        || error_chain.contains("登录态")
        || error_chain.contains("登陆态")
        || lowercase.contains("cookie")
        || lowercase.contains("csrf")
    {
        return "星图登陆状态失效";
    }

    if error_chain.contains("星图接口失败")
        || error_chain.contains("星图长任务失败")
        || error_chain.contains("等待星图导出结果超时")
        || error_chain.contains("星图任务导出失败")
        || lowercase.contains("xingtu.cn")
    {
        return "星图数据拉取失败";
    }

    "工作流执行失败"
}

fn workflow_error_detail(
    xingtu_account_id: &str,
    kind: WorkflowKind,
    error_type: &str,
    error: &anyhow::Error,
) -> String {
    let introduction = match error_type {
        "星图登陆状态失效" => "星图登陆态失效，请及时更新星图登陆态。",
        "星图数据拉取失败" => "星图数据拉取失败，请及时检查星图返回信息。",
        _ => "自动化工作流执行失败，请及时检查。",
    };
    let error_chain = format!("{error:#}");
    let root_cause = error
        .chain()
        .last()
        .map(ToString::to_string)
        .unwrap_or_else(|| error.to_string());
    let mut lines = vec![
        introduction.to_string(),
        format!("工作流:{}", kind.trigger_type()),
        format!("错误信息:{root_cause}"),
    ];

    if error_chain != root_cause {
        lines.push(format!("错误上下文:{error_chain}"));
    }

    lines.push(format!("账号ID:{xingtu_account_id}"));
    lines.push(beijing_timestamp());
    lines.join("\n")
}

fn beijing_timestamp() -> String {
    Utc::now()
        .with_timezone(&Shanghai)
        .format("%Y:%m:%d %H:%M:%S")
        .to_string()
}

pub fn parse_workflow_kind(value: &str) -> anyhow::Result<WorkflowKind> {
    match value.trim().to_ascii_lowercase().as_str() {
        "morning" => Ok(WorkflowKind::Morning),
        "periodic" => Ok(WorkflowKind::Periodic),
        "night" => Ok(WorkflowKind::Night),
        other => Err(anyhow!("未知工作流类型：{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workflow_scope(project_id: i64, activity_period_id: i64) -> WorkflowActivityScope {
        WorkflowActivityScope {
            project_id,
            activity_period_id,
            xingtu_account_id: format!("account-{project_id}"),
            audit_notice_enabled: true,
        }
    }

    #[test]
    fn one_project_failure_keeps_other_project_result() {
        let outcome = aggregate_activity_outcomes(
            100,
            WorkflowKind::Periodic,
            vec![
                (workflow_scope(1, 10), Err(anyhow!("project one failed"))),
                (
                    workflow_scope(2, 11),
                    Ok(ActivityWorkflowResult {
                        activity_period_id: 11,
                        trace: TraceRoundResult::default(),
                        pending_import: PendingImportResult::default(),
                        synced_activities: 2,
                        audit_result_sync: None,
                        audit_notice_sent: false,
                    }),
                ),
            ],
        );

        assert_eq!(outcome.result.processed_activity_period_ids, vec![11]);
        assert_eq!(outcome.result.synced_activities, 2);
        assert_eq!(outcome.result.failed_activities.len(), 1);
        assert_eq!(outcome.result.failed_activities[0].activity_period_id, 10);
    }

    #[test]
    fn workflow_error_detail_is_bounded() {
        let error = anyhow!("{}", "x".repeat(5_000));
        assert_eq!(bounded_workflow_error(&error).chars().count(), 4_000);
    }

    fn workflow_account(
        xingtu_account_id: &str,
        project: &str,
        receive_id: &str,
    ) -> XingtuProjectAccount {
        XingtuProjectAccount {
            xingtu_account_id: xingtu_account_id.to_string(),
            project_id: 1,
            project: project.to_string(),
            project_display_name: project.to_string(),
            display_name: None,
            receive_id_type: "chat_id".to_string(),
            receive_id: receive_id.to_string(),
            ops_ids: Vec::new(),
            login_notice_card_template_id: "template".to_string(),
            login_check_enabled: true,
            session_status: "unknown".to_string(),
            last_checked_at: None,
            last_valid_at: None,
            last_invalid_at: None,
            last_error: None,
        }
    }

    #[test]
    fn workflow_error_notice_targets_the_activity_account() {
        let accounts = vec![
            workflow_account("account-a", "project-a", "shared-chat"),
            workflow_account("account-b", "project-b", "shared-chat"),
        ];

        let selected = select_workflow_error_notice_accounts(
            &accounts,
            "活动期次 `2` account_id=account-b 同步数据失败",
        );

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].xingtu_account_id, "account-b");
    }

    #[test]
    fn workflow_error_notice_deduplicates_a_shared_receiver() {
        let accounts = vec![
            workflow_account("account-a", "project-a", "shared-chat"),
            workflow_account("account-b", "project-b", "shared-chat"),
        ];

        let selected = select_workflow_error_notice_accounts(&accounts, "读取工作流活动范围失败");

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].receive_id, "shared-chat");
    }

    #[test]
    fn workflow_error_classifier_distinguishes_xingtu_and_login_failures() {
        assert_eq!(
            classify_workflow_error("星图任务导出失败：123: 星图长任务失败：reason=文档创建失败"),
            "星图数据拉取失败"
        );
        assert_eq!(
            classify_workflow_error("星图接口失败：status_code=1001 status_message=未登录"),
            "星图登陆状态失效"
        );
        assert_eq!(
            classify_workflow_error("同步活动数据到飞书多维表失败"),
            "工作流执行失败"
        );
    }

    #[test]
    fn audit_history_summary_contains_project_period_and_counts() {
        let summary = audit_notice_summary(
            "ROK",
            &[crate::lark::im::AuditInfoItem::new(
                "2026年8月第十五期",
                12,
                3,
                "https://example.feishu.cn/base/audit",
            )],
        );

        assert_eq!(
            summary,
            "ROK 审核通知：2026年8月第十五期（视频 12，直播 3）"
        );
    }

    #[test]
    fn login_invalid_detail_contains_account_reason_and_beijing_time() {
        let detail = login_invalid_error_detail("demo-xingtu-account", Some("未登录"));
        let lines = detail.lines().collect::<Vec<_>>();

        assert_eq!(lines[0], "星图登陆态失效，请及时更新星图登陆态。");
        assert_eq!(lines[1], "账号ID:demo-xingtu-account");
        assert_eq!(lines[2], "错误信息:未登录");
        assert_eq!(lines[3].len(), 19);
        assert_eq!(&lines[3][4..5], ":");
        assert_eq!(&lines[3][7..8], ":");
        assert_eq!(&lines[3][10..11], " ");
    }

    #[test]
    fn workflow_error_detail_keeps_external_xingtu_reason() {
        let error = anyhow!("星图长任务失败：status=4 reason=文档创建失败")
            .context("拉取星图内容失败：project=ROK account_id=demo-xingtu-account");
        let detail = workflow_error_detail(
            "demo-xingtu-account",
            WorkflowKind::Periodic,
            "星图数据拉取失败",
            &error,
        );

        assert!(detail.contains("错误信息:星图长任务失败：status=4 reason=文档创建失败"));
        assert!(detail.contains("project=ROK"));
        assert!(detail.contains("账号ID:demo-xingtu-account"));
    }

    #[test]
    fn project_retry_settings_have_safe_defaults_and_bounds() {
        assert_eq!(parse_workflow_project_max_attempts(None), 3);
        assert_eq!(parse_workflow_project_max_attempts(Some("0")), 1);
        assert_eq!(parse_workflow_project_max_attempts(Some("20")), 5);
        assert_eq!(parse_workflow_project_retry_delay_seconds(None), 15);
        assert_eq!(parse_workflow_project_retry_delay_seconds(Some("0")), 1);
        assert_eq!(parse_workflow_project_retry_delay_seconds(Some("999")), 300);
        assert_eq!(parse_workflow_project_timeout_seconds(None), 3_600);
        assert_eq!(parse_workflow_project_timeout_seconds(Some("1")), 300);
        assert_eq!(
            parse_workflow_project_timeout_seconds(Some("999999")),
            21_600
        );
    }

    #[test]
    fn project_retry_uses_bounded_exponential_backoff() {
        let base = Duration::from_secs(15);
        assert_eq!(retry_delay_for_attempt(base, 1), Duration::from_secs(15));
        assert_eq!(retry_delay_for_attempt(base, 2), Duration::from_secs(30));
        assert_eq!(retry_delay_for_attempt(base, 3), Duration::from_secs(60));
        assert_eq!(
            retry_delay_for_attempt(Duration::from_secs(300), 5),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn project_retry_skips_permanent_auth_and_configuration_errors() {
        assert!(!is_retryable_workflow_error(&anyhow!(
            "星图接口失败：用户未登录"
        )));
        assert!(!is_retryable_workflow_error(&anyhow!("项目未配置飞书应用")));
        assert!(!is_retryable_workflow_error(&anyhow!("FieldNameNotFound")));
        assert!(is_retryable_workflow_error(&anyhow!("连接飞书服务超时")));
        assert!(is_retryable_workflow_error(&anyhow!("服务端返回 503")));
    }
}
