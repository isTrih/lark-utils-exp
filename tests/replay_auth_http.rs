use chrono::Utc;
use futures::FutureExt;
use serde_json::json;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{
    panic::AssertUnwindSafe,
    process::{Child, Command, Stdio},
    str::FromStr,
    time::Duration,
};

const INTERNAL: &str = "http-test-internal-key";
const MUTATION: &str = "http-test-mutation-key";
const LEGACY: &str = "http-test-legacy-admin-key";
const JWT_SECRET: &str = "http-test-jwt-secret-at-least-32-bytes";

struct TestServer(Child);
impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn server(
    database: &str,
    directory: &std::path::Path,
    with_internal: bool,
) -> anyhow::Result<(TestServer, String)> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    drop(listener);
    let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
    command
        .current_dir(directory)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("DATABASE_URL", database)
        .env("SERVER_BIND_ADDR", address.to_string())
        .env("LARK_APP_ID", "http-test-app")
        .env("LARK_APP_SECRET", "http-test-secret")
        .env(
            "XINGTU_SESSION_ENCRYPTION_KEY",
            "MTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTE=",
        )
        .env("AUTH_JWT_SECRET", JWT_SECRET)
        .env("MUTATION_API_TOKEN", MUTATION)
        .env("ADMIN_API_TOKEN", LEGACY)
        .env("XINGTU_SESSION_UPLOAD_TOKEN", "http-test-upload-key")
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if with_internal {
        command.env("INTERNAL_API_TOKEN", INTERNAL);
    }
    let mut child = TestServer(command.spawn()?);
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    for _ in 0..200 {
        if child.0.try_wait()?.is_some() {
            anyhow::bail!("测试服务启动失败");
        }
        if client
            .get(format!("{base}/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            return Ok((child, base));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("测试服务启动超时")
}

async fn contracts(
    database: &str,
    directory: &std::path::Path,
    pool: &sqlx::PgPool,
) -> anyhow::Result<()> {
    let (child, base) = server(database, directory, true).await?;
    let client = reqwest::Client::new();
    let endpoint = format!("{base}/api/v1/admin/live-sessions/not-found/replay-url");
    let response = client.get(&endpoint).bearer_auth(INTERNAL).send().await?;
    assert_eq!(
        response.status(),
        200,
        "内部 Token 必须能越过原有 admin 管理鉴权"
    );
    assert_eq!(response.text().await?, "null");
    for token in [
        MUTATION,
        LEGACY,
        "http-test-upload-key",
        "tmp_test",
        "invalid",
    ] {
        assert_eq!(
            client
                .get(&endpoint)
                .bearer_auth(token)
                .send()
                .await?
                .status(),
            401
        );
    }
    assert_eq!(client.get(&endpoint).send().await?.status(), 401);
    sqlx::query("INSERT INTO auth_session (session_id, union_id, open_id, user_name, is_default_app, expires_at) VALUES ('http-session', 'http-union', 'http-open', 'test-user', true, now() + interval '1 hour')")
        .execute(pool).await?;
    let now = Utc::now().timestamp();
    let jwt = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({
            "sub":"http-union", "jti":"http-session", "iss":"lark-utils-exp", "aud":"lark-utils-exp",
            "iat":now, "exp":now+3600, "feishu_app_id":null, "is_default_app":true,
        }),
        &jsonwebtoken::EncodingKey::from_secret(JWT_SECRET.as_bytes()),
    )?;
    assert_eq!(
        client
            .get(format!("{base}/api/v1/auth/me"))
            .bearer_auth(&jwt)
            .send()
            .await?
            .status(),
        200
    );
    assert_eq!(
        client
            .get(&endpoint)
            .bearer_auth(&jwt)
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{base}/api/v1/admin/status"))
            .bearer_auth(INTERNAL)
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{base}/api/v1/admin/status"))
            .bearer_auth(MUTATION)
            .send()
            .await?
            .status(),
        200
    );
    drop(child);
    let (_child, base) = server(database, directory, false).await?;
    assert_eq!(
        client
            .get(format!(
                "{base}/api/v1/admin/live-sessions/not-found/replay-url"
            ))
            .bearer_auth(MUTATION)
            .send()
            .await?
            .status(),
        503
    );
    Ok(())
}

/// 真实进程、路由和鉴权回归，只连接显式配置的一次性 PostgreSQL。
#[tokio::test]
async fn replay_accepts_only_internal_token_without_granting_management_access()
-> anyhow::Result<()> {
    let Ok(database) = std::env::var("TEST_DATABASE_URL") else {
        return Ok(());
    };
    let options = PgConnectOptions::from_str(&database)?;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await?;
    let schema = format!(
        "replay_auth_test_{}_{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await?;
    let mut database = url::Url::parse(&database)?;
    database
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    let directory = std::env::temp_dir().join(&schema);
    std::fs::create_dir(&directory)?;
    let result = AssertUnwindSafe(contracts(database.as_str(), &directory, &pool))
        .catch_unwind()
        .await;
    pool.close().await;
    let cleanup = sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await;
    admin.close().await;
    std::fs::remove_dir(&directory)?;
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    cleanup?;
    Ok(())
}
