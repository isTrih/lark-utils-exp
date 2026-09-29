use crate::client::LarkClient;
use crate::config::Config;
use crate::server::secret_store::ProjectFeishuCredentialCipher;
use anyhow::{Context, anyhow};
use chrono::{DateTime, Utc};
use moka::future::Cache;
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::{env, time::Duration};

const DEFAULT_FEISHU_APP_ID_ENV: &str = "DEFAULT_FEISHU_APP_ID";
const PROJECT_CLIENT_CACHE_CAPACITY: u64 = 32;
const PROJECT_CLIENT_CACHE_IDLE: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone)]
pub struct FeishuAppMetadata {
    pub feishu_app_id: i64,
    pub app_id: String,
    pub display_name: String,
    pub encryption_key_id: String,
    pub is_active: bool,
    pub project_count: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct ProjectFeishuAppBinding {
    pub project_id: i64,
    pub app: FeishuAppMetadata,
    pub bound_at: DateTime<Utc>,
    pub binding_updated_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct ResolvedFeishuAppClient {
    pub client: LarkClient,
    pub feishu_app_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct FeishuLoginApp {
    pub feishu_app_id: Option<i64>,
    pub app_id: String,
    pub app_secret: String,
    pub display_name: String,
    pub is_default: bool,
}

#[derive(Clone)]
struct CachedProjectClient {
    app_id: String,
    updated_at: DateTime<Utc>,
    client: LarkClient,
}

/// 管理飞书开放平台应用及项目绑定，并按项目解析独立客户端。
#[derive(Clone)]
pub struct ProjectFeishuAppStore {
    pool: PgPool,
    cipher: ProjectFeishuCredentialCipher,
    default_client: LarkClient,
    default_app: FeishuLoginApp,
    default_database_app_id: Option<i64>,
    base_url: String,
    clients: Cache<i64, CachedProjectClient>,
}

impl ProjectFeishuAppStore {
    pub async fn from_env(
        pool: PgPool,
        cipher: ProjectFeishuCredentialCipher,
    ) -> anyhow::Result<Self> {
        let base_url =
            env::var("LARK_BASE_URL").unwrap_or_else(|_| "https://open.feishu.cn".to_owned());
        let default_database_app_id = configured_default_feishu_app_id()?;
        let default_app = match default_database_app_id {
            Some(feishu_app_id) => {
                let mut app = load_database_login_app(&pool, &cipher, feishu_app_id).await?;
                app.feishu_app_id = None;
                app.is_default = true;
                app
            }
            None => {
                let config = Config::from_env()?;
                FeishuLoginApp {
                    feishu_app_id: None,
                    app_id: config.lark_app_id,
                    app_secret: config.lark_app_secret,
                    display_name: "默认飞书应用".to_owned(),
                    is_default: true,
                }
            }
        };
        let default_client = LarkClient::new(Config {
            lark_app_id: default_app.app_id.clone(),
            lark_app_secret: default_app.app_secret.clone(),
            lark_base_url: base_url.clone(),
        })?;
        Ok(Self {
            pool,
            cipher,
            default_client,
            default_app,
            default_database_app_id,
            base_url,
            clients: Cache::builder()
                .max_capacity(PROJECT_CLIENT_CACHE_CAPACITY)
                .time_to_idle(PROJECT_CLIENT_CACHE_IDLE)
                .build(),
        })
    }

    pub fn default_login_app(&self) -> FeishuLoginApp {
        self.default_app.clone()
    }

    pub fn default_client(&self) -> LarkClient {
        self.default_client.clone()
    }

    pub fn default_database_app_id(&self) -> Option<i64> {
        self.default_database_app_id
    }

    pub async fn login_app(&self, feishu_app_id: i64) -> anyhow::Result<Option<FeishuLoginApp>> {
        if self.default_database_app_id == Some(feishu_app_id) {
            return Ok(Some(self.default_login_app()));
        }
        load_optional_database_login_app(&self.pool, &self.cipher, feishu_app_id).await
    }

    /// 项目未绑定应用时使用 DEFAULT_FEISHU_APP_ID 指定的数据库默认客户端。
    pub async fn client_for_project(&self, project_id: i64) -> anyhow::Result<LarkClient> {
        Ok(self.resolved_client_for_project(project_id).await?.client)
    }

    pub async fn resolved_client_for_project(
        &self,
        project_id: i64,
    ) -> anyhow::Result<ResolvedFeishuAppClient> {
        let feishu_app_id = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT feishu_app_id
            FROM xingtu_project_feishu_app_binding
            WHERE project_id = $1
            "#,
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("读取项目 {project_id} 的飞书应用绑定失败"))?;

        let Some(feishu_app_id) = feishu_app_id else {
            return Ok(ResolvedFeishuAppClient {
                client: self.default_client.clone(),
                feishu_app_id: self.default_database_app_id,
            });
        };
        Ok(ResolvedFeishuAppClient {
            client: self.client_for_feishu_app(feishu_app_id).await?,
            feishu_app_id: Some(feishu_app_id),
        })
    }

    /// 审核通知未配置独立应用时，完整复用项目的数据处理应用。
    pub async fn resolved_client_for_audit_notice(
        &self,
        project_id: i64,
    ) -> anyhow::Result<ResolvedFeishuAppClient> {
        let feishu_app_id = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT feishu_app_id
            FROM xingtu_project_audit_notice_feishu_app_binding
            WHERE project_id = $1
            "#,
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("读取项目 {project_id} 的审核通知应用绑定失败"))?;
        let Some(feishu_app_id) = feishu_app_id else {
            return self.resolved_client_for_project(project_id).await;
        };
        Ok(ResolvedFeishuAppClient {
            client: self.client_for_feishu_app(feishu_app_id).await?,
            feishu_app_id: Some(feishu_app_id),
        })
    }

    /// 新审核配置显式指定发送应用；历史迁移出的空值兼容复用项目数据应用。
    pub async fn resolved_client_for_audit_config(
        &self,
        project_id: i64,
        feishu_app_id: Option<i64>,
    ) -> anyhow::Result<ResolvedFeishuAppClient> {
        let Some(feishu_app_id) = feishu_app_id else {
            return self.resolved_client_for_project(project_id).await;
        };
        Ok(ResolvedFeishuAppClient {
            client: self.client_for_feishu_app(feishu_app_id).await?,
            feishu_app_id: Some(feishu_app_id),
        })
    }

    /// 使用项目当前绑定的审核配置应用；配置未指定应用时回退到项目数据应用。
    pub async fn resolved_client_for_project_audit_config(
        &self,
        project_id: i64,
    ) -> anyhow::Result<ResolvedFeishuAppClient> {
        let feishu_app_id = sqlx::query_scalar::<_, Option<i64>>(
            r#"
            SELECT config.feishu_app_id
            FROM xingtu_project_audit_config_binding binding
            JOIN xingtu_audit_config config
                ON config.audit_config_id = binding.audit_config_id
            WHERE binding.project_id = $1
            "#,
        )
        .bind(project_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("读取项目 {project_id} 的审核配置应用失败"))?
        .flatten();
        self.resolved_client_for_audit_config(project_id, feishu_app_id)
            .await
    }

    pub async fn client_for_audit_config(
        &self,
        audit_config_id: i64,
    ) -> anyhow::Result<LarkClient> {
        let feishu_app_id = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT feishu_app_id FROM xingtu_audit_config WHERE audit_config_id = $1",
        )
        .bind(audit_config_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| anyhow!("审核配置不存在：{audit_config_id}"))?
        .ok_or_else(|| anyhow!("审核配置尚未指定飞书应用：{audit_config_id}"))?;
        self.client_for_feishu_app(feishu_app_id).await
    }

    pub async fn client_for_feishu_app(&self, feishu_app_id: i64) -> anyhow::Result<LarkClient> {
        if self.default_database_app_id == Some(feishu_app_id) {
            return Ok(self.default_client.clone());
        }
        let row = sqlx::query(
            r#"
            SELECT feishu_app_id, app_id, encrypted_app_secret,
                encryption_key_id, is_active, updated_at
            FROM xingtu_feishu_app
            WHERE feishu_app_id = $1
            "#,
        )
        .bind(feishu_app_id)
        .fetch_optional(&self.pool)
        .await
        .with_context(|| format!("读取飞书应用 {feishu_app_id} 失败"))?
        .ok_or_else(|| anyhow!("飞书应用不存在：{feishu_app_id}"))?;
        let feishu_app_id: i64 = row.try_get("feishu_app_id")?;
        let app_id: String = row.try_get("app_id")?;
        let encrypted_app_secret: Vec<u8> = row.try_get("encrypted_app_secret")?;
        let encryption_key_id: String = row.try_get("encryption_key_id")?;
        let is_active: bool = row.try_get("is_active")?;
        let updated_at: DateTime<Utc> = row.try_get("updated_at")?;
        if !is_active {
            return Err(anyhow!("飞书应用已停用：{feishu_app_id}"));
        }
        if encryption_key_id != self.cipher.key_id() {
            return Err(anyhow!(
                "飞书应用 {feishu_app_id} 使用密钥 `{encryption_key_id}` 加密，当前密钥 ID 为 `{}`，请使用原密钥重新加密后再启动",
                self.cipher.key_id()
            ));
        }
        if let Some(cached) = self.clients.get(&feishu_app_id).await
            && cached.app_id == app_id
            && cached.updated_at == updated_at
        {
            return Ok(cached.client.clone());
        }

        let app_secret = self
            .cipher
            .decrypt_app_secret(feishu_app_id, &app_id, &encrypted_app_secret)
            .with_context(|| format!("解密飞书应用 {feishu_app_id} 的 APP_SECRET 失败"))?;
        let client = LarkClient::new(Config {
            lark_app_id: app_id.clone(),
            lark_app_secret: app_secret,
            lark_base_url: self.base_url.clone(),
        })
        .with_context(|| format!("创建飞书应用 {feishu_app_id} 的客户端失败"))?;
        self.clients
            .insert(
                feishu_app_id,
                CachedProjectClient {
                    app_id,
                    updated_at,
                    client: client.clone(),
                },
            )
            .await;
        Ok(client)
    }

    pub async fn list(&self, include_inactive: bool) -> anyhow::Result<Vec<FeishuAppMetadata>> {
        let rows = sqlx::query(feishu_app_select_sql())
            .bind(include_inactive)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(feishu_app_from_row).collect()
    }

    pub async fn get(&self, feishu_app_id: i64) -> anyhow::Result<Option<FeishuAppMetadata>> {
        let row = sqlx::query(&format!(
            "{} AND app.feishu_app_id = $2",
            feishu_app_select_sql()
        ))
        .bind(true)
        .bind(feishu_app_id)
        .fetch_optional(&self.pool)
        .await?;
        row.map(feishu_app_from_row).transpose()
    }

    pub async fn create(
        &self,
        app_id: &str,
        app_secret: &str,
        display_name: &str,
    ) -> anyhow::Result<FeishuAppMetadata> {
        let (app_id, app_secret, display_name) = validate_input(app_id, app_secret, display_name)?;
        let mut tx = self.pool.begin().await?;
        let feishu_app_id: i64 =
            sqlx::query_scalar("SELECT nextval('xingtu_feishu_app_feishu_app_id_seq')")
                .fetch_one(&mut *tx)
                .await?;
        let encrypted = self
            .cipher
            .encrypt_app_secret(feishu_app_id, app_id, app_secret)?;
        sqlx::query(
            r#"
            INSERT INTO xingtu_feishu_app (
                feishu_app_id, app_id, display_name, encrypted_app_secret, encryption_key_id
            ) VALUES ($1, $2, $3, $4, $5)
            "#,
        )
        .bind(feishu_app_id)
        .bind(app_id)
        .bind(display_name)
        .bind(encrypted)
        .bind(self.cipher.key_id())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get(feishu_app_id)
            .await?
            .ok_or_else(|| anyhow!("飞书应用创建后未能读取"))
    }

    pub async fn replace(
        &self,
        feishu_app_id: i64,
        app_id: &str,
        app_secret: &str,
        display_name: &str,
        is_active: bool,
    ) -> anyhow::Result<Option<FeishuAppMetadata>> {
        let (app_id, app_secret, display_name) = validate_input(app_id, app_secret, display_name)?;
        let encrypted = self
            .cipher
            .encrypt_app_secret(feishu_app_id, app_id, app_secret)?;
        let result = sqlx::query(
            r#"
            UPDATE xingtu_feishu_app SET app_id = $2, display_name = $3,
                encrypted_app_secret = $4, encryption_key_id = $5,
                is_active = $6, updated_at = now()
            WHERE feishu_app_id = $1
            "#,
        )
        .bind(feishu_app_id)
        .bind(app_id)
        .bind(display_name)
        .bind(encrypted)
        .bind(self.cipher.key_id())
        .bind(is_active)
        .execute(&self.pool)
        .await?;
        self.clients.invalidate(&feishu_app_id).await;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get(feishu_app_id).await
    }

    pub async fn bind_project(
        &self,
        project_id: i64,
        feishu_app_id: i64,
    ) -> anyhow::Result<ProjectFeishuAppBinding> {
        let mut tx = self.pool.begin().await?;
        lock_active_app(&mut tx, feishu_app_id).await?;
        sqlx::query(
            r#"
            INSERT INTO xingtu_project_feishu_app_binding (project_id, feishu_app_id)
            VALUES ($1, $2)
            ON CONFLICT (project_id) DO UPDATE SET
                feishu_app_id = EXCLUDED.feishu_app_id, updated_at = now()
            "#,
        )
        .bind(project_id)
        .bind(feishu_app_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_project_binding(project_id)
            .await?
            .ok_or_else(|| anyhow!("项目飞书应用绑定后未能读取"))
    }

    pub async fn get_project_binding(
        &self,
        project_id: i64,
    ) -> anyhow::Result<Option<ProjectFeishuAppBinding>> {
        get_project_binding_from_table(&self.pool, project_id, "xingtu_project_feishu_app_binding")
            .await
    }

    pub async fn unbind_project(&self, project_id: i64) -> anyhow::Result<bool> {
        let result =
            sqlx::query("DELETE FROM xingtu_project_feishu_app_binding WHERE project_id = $1")
                .bind(project_id)
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn bind_audit_notice_project(
        &self,
        project_id: i64,
        feishu_app_id: i64,
    ) -> anyhow::Result<ProjectFeishuAppBinding> {
        let mut tx = self.pool.begin().await?;
        lock_active_app(&mut tx, feishu_app_id).await?;
        sqlx::query(
            r#"
            INSERT INTO xingtu_project_audit_notice_feishu_app_binding
                (project_id, feishu_app_id)
            VALUES ($1, $2)
            ON CONFLICT (project_id) DO UPDATE SET
                feishu_app_id = EXCLUDED.feishu_app_id, updated_at = now()
            "#,
        )
        .bind(project_id)
        .bind(feishu_app_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            UPDATE xingtu_audit_config config SET feishu_app_id = $2
            FROM xingtu_project_audit_config_binding binding
            WHERE binding.project_id = $1
              AND config.audit_config_id = binding.audit_config_id
            "#,
        )
        .bind(project_id)
        .bind(feishu_app_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_audit_notice_project_binding(project_id)
            .await?
            .ok_or_else(|| anyhow!("项目审核通知应用绑定后未能读取"))
    }

    pub async fn get_audit_notice_project_binding(
        &self,
        project_id: i64,
    ) -> anyhow::Result<Option<ProjectFeishuAppBinding>> {
        get_project_binding_from_table(
            &self.pool,
            project_id,
            "xingtu_project_audit_notice_feishu_app_binding",
        )
        .await
    }

    pub async fn unbind_audit_notice_project(&self, project_id: i64) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "DELETE FROM xingtu_project_audit_notice_feishu_app_binding WHERE project_id = $1",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"
            UPDATE xingtu_audit_config config SET feishu_app_id = NULL
            FROM xingtu_project_audit_config_binding binding
            WHERE binding.project_id = $1
              AND config.audit_config_id = binding.audit_config_id
            "#,
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(result.rows_affected() > 0)
    }
}

async fn get_project_binding_from_table(
    pool: &PgPool,
    project_id: i64,
    table: &str,
) -> anyhow::Result<Option<ProjectFeishuAppBinding>> {
    let sql = format!(
        r#"
        SELECT binding.project_id, binding.created_at AS bound_at,
            binding.updated_at AS binding_updated_at,
            app.feishu_app_id, app.app_id, app.display_name, app.encryption_key_id,
            app.is_active, app.created_at, app.updated_at,
            (SELECT count(DISTINCT project_id) FROM (
                SELECT project_id FROM xingtu_project_feishu_app_binding
                WHERE feishu_app_id = app.feishu_app_id
                UNION
                SELECT project_id FROM xingtu_project_audit_notice_feishu_app_binding
                WHERE feishu_app_id = app.feishu_app_id
                UNION
                SELECT binding.project_id
                FROM xingtu_project_audit_config_binding binding
                JOIN xingtu_audit_config config
                  ON config.audit_config_id = binding.audit_config_id
                WHERE config.feishu_app_id = app.feishu_app_id
            ) projects) AS project_count
        FROM {table} binding
        JOIN xingtu_feishu_app app ON app.feishu_app_id = binding.feishu_app_id
        WHERE binding.project_id = $1
        "#
    );
    let row = sqlx::query(&sql)
        .bind(project_id)
        .fetch_optional(pool)
        .await?;
    row.map(|row| {
        Ok(ProjectFeishuAppBinding {
            project_id: row.try_get("project_id")?,
            bound_at: row.try_get("bound_at")?,
            binding_updated_at: row.try_get("binding_updated_at")?,
            app: feishu_app_from_row(row)?,
        })
    })
    .transpose()
}

fn configured_default_feishu_app_id() -> anyhow::Result<Option<i64>> {
    let Some(value) = env::var(DEFAULT_FEISHU_APP_ID_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let feishu_app_id = value
        .parse::<i64>()
        .map_err(|_| anyhow!("DEFAULT_FEISHU_APP_ID 必须是数据库中的正整数应用 ID"))?;
    if feishu_app_id <= 0 {
        return Err(anyhow!(
            "DEFAULT_FEISHU_APP_ID 必须是数据库中的正整数应用 ID"
        ));
    }
    Ok(Some(feishu_app_id))
}

async fn load_optional_database_login_app(
    pool: &PgPool,
    cipher: &ProjectFeishuCredentialCipher,
    feishu_app_id: i64,
) -> anyhow::Result<Option<FeishuLoginApp>> {
    let row = sqlx::query(
        r#"
        SELECT app_id, display_name, encrypted_app_secret, encryption_key_id, is_active
        FROM xingtu_feishu_app
        WHERE feishu_app_id = $1
        "#,
    )
    .bind(feishu_app_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if !row.try_get::<bool, _>("is_active")? {
        return Err(anyhow!("飞书应用已停用：{feishu_app_id}"));
    }
    let app_id: String = row.try_get("app_id")?;
    let encryption_key_id: String = row.try_get("encryption_key_id")?;
    if encryption_key_id != cipher.key_id() {
        return Err(anyhow!(
            "飞书应用 {feishu_app_id} 的密钥版本与当前服务不一致"
        ));
    }
    let encrypted: Vec<u8> = row.try_get("encrypted_app_secret")?;
    Ok(Some(FeishuLoginApp {
        feishu_app_id: Some(feishu_app_id),
        app_secret: cipher.decrypt_app_secret(feishu_app_id, &app_id, &encrypted)?,
        app_id,
        display_name: row.try_get("display_name")?,
        is_default: false,
    }))
}

async fn load_database_login_app(
    pool: &PgPool,
    cipher: &ProjectFeishuCredentialCipher,
    feishu_app_id: i64,
) -> anyhow::Result<FeishuLoginApp> {
    load_optional_database_login_app(pool, cipher, feishu_app_id)
        .await?
        .ok_or_else(|| anyhow!("DEFAULT_FEISHU_APP_ID 指向的飞书应用不存在：{feishu_app_id}"))
}

fn validate_input<'a>(
    app_id: &'a str,
    app_secret: &'a str,
    display_name: &'a str,
) -> anyhow::Result<(&'a str, &'a str, &'a str)> {
    let (app_id, app_secret, display_name) =
        (app_id.trim(), app_secret.trim(), display_name.trim());
    if app_id.is_empty() || app_secret.is_empty() || display_name.is_empty() {
        return Err(anyhow!("app_id、app_secret 和 display_name 均不能为空"));
    }
    Ok((app_id, app_secret, display_name))
}

async fn lock_active_app(
    tx: &mut Transaction<'_, Postgres>,
    feishu_app_id: i64,
) -> anyhow::Result<()> {
    let active = sqlx::query_scalar::<_, bool>(
        "SELECT is_active FROM xingtu_feishu_app WHERE feishu_app_id = $1 FOR SHARE",
    )
    .bind(feishu_app_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(|| anyhow!("飞书应用不存在：{feishu_app_id}"))?;
    if !active {
        return Err(anyhow!("飞书应用已停用：{feishu_app_id}"));
    }
    Ok(())
}

fn feishu_app_select_sql() -> &'static str {
    r#"
    SELECT app.feishu_app_id, app.app_id, app.display_name, app.encryption_key_id,
        app.is_active, app.created_at, app.updated_at,
        (SELECT count(DISTINCT project_id) FROM (
            SELECT project_id FROM xingtu_project_feishu_app_binding
            WHERE feishu_app_id = app.feishu_app_id
            UNION
            SELECT project_id FROM xingtu_project_audit_notice_feishu_app_binding
            WHERE feishu_app_id = app.feishu_app_id
            UNION
            SELECT binding.project_id
            FROM xingtu_project_audit_config_binding binding
            JOIN xingtu_audit_config config
              ON config.audit_config_id = binding.audit_config_id
            WHERE config.feishu_app_id = app.feishu_app_id
        ) projects) AS project_count
    FROM xingtu_feishu_app app
    WHERE ($1::boolean OR app.is_active = true)
    "#
}

fn feishu_app_from_row(row: sqlx::postgres::PgRow) -> anyhow::Result<FeishuAppMetadata> {
    Ok(FeishuAppMetadata {
        feishu_app_id: row.try_get("feishu_app_id")?,
        app_id: row.try_get("app_id")?,
        display_name: row.try_get("display_name")?,
        encryption_key_id: row.try_get("encryption_key_id")?,
        is_active: row.try_get("is_active")?,
        project_count: row.try_get("project_count")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}
