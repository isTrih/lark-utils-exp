use crate::lark::im::{MessageReceiver, parse_receive_id_type};
use crate::server::secret_store::SessionCipher;
use crate::xingtu::XingtuSession;
use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::{PgPool, Row};
use std::net::IpAddr;

#[derive(Default)]
pub(crate) struct UploadSource {
    pub peer_ip: Option<IpAddr>,
    pub source_ip: Option<IpAddr>,
    pub client_os: Option<&'static str>,
    pub browser: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UploadOutcome {
    Accepted,
    Invalid,
    CheckFailed,
    Superseded,
    Malformed,
    UnknownAccount,
}

/// 数据库中的项目星图账号。
#[derive(Debug, Clone, Serialize)]
pub struct XingtuProjectAccount {
    pub xingtu_account_id: String,
    pub project_id: i64,
    pub project: String,
    pub project_display_name: String,
    pub display_name: Option<String>,
    pub receive_id_type: String,
    pub receive_id: String,
    pub ops_ids: Vec<String>,
    pub login_notice_card_template_id: String,
    pub login_check_enabled: bool,
    pub session_status: String,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_valid_at: Option<DateTime<Utc>>,
    pub last_invalid_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

impl XingtuProjectAccount {
    /// 组装登录态失效通知的消息接收者。
    pub fn message_receiver(&self) -> anyhow::Result<MessageReceiver> {
        Ok(MessageReceiver {
            receive_id_type: parse_receive_id_type(&self.receive_id_type)?,
            receive_id: self.receive_id.clone(),
            uuid: None,
        })
    }

    /// 卡片模板中使用的项目名称。
    pub fn project_name(&self) -> String {
        self.project_display_name.clone()
    }

    /// 卡片模板变量要求 ops_ids 是逗号分隔文本。
    pub fn ops_ids_text(&self) -> String {
        self.ops_ids
            .iter()
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// 星图账号和登录态仓储。
#[derive(Clone)]
pub struct XingtuAccountRepository {
    pool: PgPool,
    cipher: SessionCipher,
}

impl XingtuAccountRepository {
    pub fn new(pool: PgPool, cipher: SessionCipher) -> Self {
        Self { pool, cipher }
    }

    /// 由数据库确定接收顺序，网络校验期间不持有连接或事务。
    pub(crate) async fn validate_upload(
        &self,
        client: &crate::xingtu::XingtuClient,
        account_id: &str,
        session: &XingtuSession,
        source: UploadSource,
    ) -> anyhow::Result<UploadOutcome> {
        let Some(received_at) = sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT clock_timestamp() FROM xingtu_project_account WHERE xingtu_account_id=$1",
        )
        .bind(account_id)
        .fetch_optional(&self.pool)
        .await?
        else {
            return Ok(UploadOutcome::UnknownAccount);
        };
        let mut outcome = if session.validate().is_err() {
            UploadOutcome::Malformed
        } else {
            match client.check_candidate(session).await {
                Ok(check) if check.valid => UploadOutcome::Accepted,
                Ok(_) => UploadOutcome::Invalid,
                Err(_) => UploadOutcome::CheckFailed,
            }
        };
        let mut tx = self.pool.begin().await?;
        if outcome == UploadOutcome::Accepted
            && !self
                .write_session(&mut tx, account_id, session, received_at)
                .await?
        {
            outcome = UploadOutcome::Superseded;
        }
        let label = match outcome {
            UploadOutcome::Accepted => "accepted",
            UploadOutcome::Invalid => "invalid",
            UploadOutcome::CheckFailed => "check_failed",
            UploadOutcome::Superseded => "superseded",
            UploadOutcome::Malformed => "malformed",
            UploadOutcome::UnknownAccount => unreachable!(),
        };
        sqlx::query(
            "INSERT INTO xingtu_session_upload_history
             (xingtu_account_id,received_at,peer_ip,source_ip,client_os,browser,outcome)
             VALUES ($1,$2,$3::text::inet,$4::text::inet,$5,$6,$7)",
        )
        .bind(account_id)
        .bind(received_at)
        .bind(source.peer_ip.map(|v| v.to_string()))
        .bind(source.source_ip.map(|v| v.to_string()))
        .bind(source.client_os)
        .bind(source.browser)
        .bind(label)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tracing::info!(account_id, outcome = label, "星图登录态上传校验完成");
        Ok(outcome)
    }

    async fn write_session(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        account_id: &str,
        session: &XingtuSession,
        received_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let payload = self.cipher.encrypt_session(account_id, session)?;
        let result = sqlx::query(
            "INSERT INTO xingtu_login_session
                (xingtu_account_id, cookie, csrf_token, extra_headers, encrypted_payload, encryption_key_id, received_at)
             VALUES ($1,NULL,NULL,'{}'::jsonb,$2,$3,$4)
             ON CONFLICT (xingtu_account_id) DO UPDATE SET
                cookie=NULL, csrf_token=NULL, session_key=NULL, user_agent=NULL, extra_headers='{}'::jsonb,
                encrypted_payload=EXCLUDED.encrypted_payload,
                encryption_key_id=EXCLUDED.encryption_key_id,
                received_at=EXCLUDED.received_at
             WHERE xingtu_login_session.received_at < EXCLUDED.received_at"
        ).bind(account_id).bind(payload).bind(self.cipher.key_id()).bind(received_at)
         .execute(&mut **tx).await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query(
            "UPDATE xingtu_project_account SET
                session_status='valid', last_checked_at=now(), last_valid_at=now(),
                last_error=NULL WHERE xingtu_account_id=$1",
        )
        .bind(account_id)
        .execute(&mut **tx)
        .await?;
        Ok(true)
    }

    /// 启动时检查现有密文并迁移旧明文，不再保留跨工作流的登录态副本。
    pub async fn check_and_migrate_sessions(&self) -> anyhow::Result<usize> {
        let rows = sqlx::query(
            r#"
            SELECT
                xingtu_account_id,
                cookie,
                csrf_token,
                session_key,
                user_agent,
                extra_headers,
                encrypted_payload,
                encryption_key_id
            FROM xingtu_login_session
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .context("读取星图登录态失败")?;

        let count = rows.len();
        let mut legacy_sessions = Vec::new();
        for row in rows {
            let xingtu_account_id: String = row.try_get("xingtu_account_id")?;
            let encrypted_payload: Option<Vec<u8>> = row.try_get("encrypted_payload")?;
            let session = if let Some(encrypted_payload) = encrypted_payload {
                let encryption_key_id: Option<String> = row.try_get("encryption_key_id")?;
                if encryption_key_id.as_deref() != Some(self.cipher.key_id()) {
                    return Err(anyhow!(
                        "星图登录态密钥标识不匹配：account_id={xingtu_account_id} stored={} configured={}",
                        encryption_key_id.as_deref().unwrap_or("missing"),
                        self.cipher.key_id()
                    ));
                }
                self.cipher
                    .decrypt_session(&xingtu_account_id, &encrypted_payload)
                    .with_context(|| format!("解密星图登录态失败：{xingtu_account_id}"))?
            } else {
                let extra_headers_value: Value = row.try_get("extra_headers")?;
                let session = XingtuSession {
                    cookie: row
                        .try_get::<Option<String>, _>("cookie")?
                        .ok_or_else(|| anyhow!("历史星图登录态缺少 cookie：{xingtu_account_id}"))?,
                    csrf_token: row.try_get::<Option<String>, _>("csrf_token")?.ok_or_else(
                        || anyhow!("历史星图登录态缺少 csrf_token：{xingtu_account_id}"),
                    )?,
                    session_key: row.try_get("session_key")?,
                    user_agent: row.try_get("user_agent")?,
                    extra_headers: serde_json::from_value(extra_headers_value).unwrap_or_default(),
                };
                legacy_sessions.push((xingtu_account_id, session.clone()));
                session
            };
            session.validate()?;
        }

        for (xingtu_account_id, session) in legacy_sessions {
            let payload = self.cipher.encrypt_session(&xingtu_account_id, &session)?;
            sqlx::query("UPDATE xingtu_login_session SET cookie=NULL,csrf_token=NULL,
                session_key=NULL,user_agent=NULL,extra_headers='{}'::jsonb,encrypted_payload=$2,encryption_key_id=$3
                WHERE xingtu_account_id=$1 AND encrypted_payload IS NULL")
                .bind(&xingtu_account_id).bind(payload).bind(self.cipher.key_id())
                .execute(&self.pool).await
                .with_context(|| format!("迁移历史明文登录态失败：{xingtu_account_id}"))?;
        }

        Ok(count)
    }

    /// 查询需要巡检登录态的项目账号。
    pub async fn list_login_check_accounts(&self) -> anyhow::Result<Vec<XingtuProjectAccount>> {
        self.list_accounts_by_filter("login_check").await
    }

    /// 查询所有项目账号，供接口返回和调试。
    pub async fn list_accounts(&self) -> anyhow::Result<Vec<XingtuProjectAccount>> {
        self.list_accounts_by_filter("all").await
    }

    async fn list_accounts_by_filter(
        &self,
        filter: &str,
    ) -> anyhow::Result<Vec<XingtuProjectAccount>> {
        let rows = sqlx::query(
            r#"
            SELECT
                account.xingtu_account_id,
                account.project_id,
                project.project_key AS project,
                project.display_name AS project_display_name,
                account.display_name,
                project.notification_receive_id_type::text AS receive_id_type,
                project.notification_receive_id AS receive_id,
                account.ops_ids,
                project.login_notice_card_template_id,
                account.login_check_enabled,
                account.session_status::text AS session_status,
                account.last_checked_at,
                account.last_valid_at,
                account.last_invalid_at,
                account.last_error
            FROM xingtu_project_account account
            JOIN xingtu_project project ON project.project_id = account.project_id
            WHERE
                account.is_active = true
                AND project.is_active = true
                AND project.notification_receive_id IS NOT NULL
                AND (
                    $1 = 'all'
                    OR ($1 = 'login_check' AND account.login_check_enabled = true)
                )
            ORDER BY project.project_key, account.xingtu_account_id
            "#,
        )
        .bind(filter)
        .fetch_all(&self.pool)
        .await
        .context("查询星图项目账号失败")?;

        rows.into_iter()
            .map(row_to_project_account)
            .collect::<anyhow::Result<Vec<_>>>()
    }

    /// 更新登录态巡检状态。
    pub async fn update_session_check_status(
        &self,
        xingtu_account_id: &str,
        valid: Option<bool>,
        error_message: Option<&str>,
        received_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        // 只在落库期间锁定凭证，防止旧请求覆盖较新上传的登录态。
        let current: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT received_at FROM xingtu_login_session WHERE xingtu_account_id = $1 FOR UPDATE",
        )
        .bind(xingtu_account_id)
        .fetch_optional(&mut *tx)
        .await?;
        if current != Some(received_at) {
            tx.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            r#"
            UPDATE xingtu_project_account
            SET
                session_status = CASE WHEN $2 IS NULL THEN session_status WHEN $2 THEN 'valid'::xingtu_session_status ELSE 'invalid'::xingtu_session_status END,
                last_checked_at = now(),
                last_valid_at = CASE WHEN $2 THEN now() ELSE last_valid_at END,
                last_invalid_at = CASE WHEN $2 = false THEN now() ELSE last_invalid_at END,
                last_error = CASE WHEN $2 = true THEN NULL ELSE $3 END
            WHERE xingtu_account_id = $1
            "#,
        )
        .bind(xingtu_account_id)
        .bind(valid)
        .bind(error_message)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("更新星图登录态检查状态失败：{xingtu_account_id}"))?;

        tx.commit().await?;
        Ok(true)
    }

    /// 将检测使用的凭证和版本一起读取，避免内存客户端与数据库凭证版本不一致。
    pub async fn session_for_check(
        &self,
        account_id: &str,
    ) -> anyhow::Result<(DateTime<Utc>, XingtuSession)> {
        let row = sqlx::query(
            "SELECT received_at, encrypted_payload, encryption_key_id FROM xingtu_login_session WHERE xingtu_account_id = $1",
        )
        .bind(account_id)
        .fetch_one(&self.pool)
        .await?;
        let key_id: Option<String> = row.try_get("encryption_key_id")?;
        if key_id.as_deref() != Some(self.cipher.key_id()) {
            return Err(anyhow!("星图登录态密钥标识不匹配：{account_id}"));
        }
        let payload: Vec<u8> = row.try_get("encrypted_payload")?;
        let session = self.cipher.decrypt_session(account_id, &payload)?;
        Ok((row.try_get("received_at")?, session))
    }
}

fn row_to_project_account(row: sqlx::postgres::PgRow) -> anyhow::Result<XingtuProjectAccount> {
    Ok(XingtuProjectAccount {
        xingtu_account_id: row.try_get("xingtu_account_id")?,
        project_id: row.try_get("project_id")?,
        project: row.try_get("project")?,
        project_display_name: row.try_get("project_display_name")?,
        display_name: row.try_get("display_name")?,
        receive_id_type: row.try_get("receive_id_type")?,
        receive_id: row.try_get("receive_id")?,
        ops_ids: row.try_get("ops_ids")?,
        login_notice_card_template_id: row.try_get("login_notice_card_template_id")?,
        login_check_enabled: row.try_get("login_check_enabled")?,
        session_status: row.try_get("session_status")?,
        last_checked_at: row.try_get("last_checked_at")?,
        last_valid_at: row.try_get("last_valid_at")?,
        last_invalid_at: row.try_get("last_invalid_at")?,
        last_error: row.try_get("last_error")?,
    })
}
