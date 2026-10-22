use super::*;
use crate::server::secret_store::SessionCipher;
use crate::workflow::verify_and_record_login;
use crate::xingtu::account::XingtuAccountRepository;
use futures::FutureExt;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{borrow::Cow, panic::AssertUnwindSafe, str::FromStr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn mock_client(status: &str, body: &str) -> XingtuClient {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let attempts = if status.starts_with("503") { 3 } else { 1 };
    tokio::spawn(async move {
        for _ in 0..attempts {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            stream.read(&mut request).await.unwrap();
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    XingtuClient {
        session: Arc::new(RwLock::new(Some(XingtuSession::new(
            "local-test=value",
            "local-test",
        )))),
        http: Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap(),
        base_url: Arc::from(format!("http://{address}")),
    }
}

#[tokio::test]
async fn only_explicit_login_results_determine_validity() {
    for (body, valid) in [
        (r#"{"base_resp":{"status_code":0}}"#, true),
        (r#"{"base_resp":{"status_code":"0"}}"#, true),
        (
            r#"{"base_resp":{"status_code":11001,"status_message":"用户未登录"}}"#,
            false,
        ),
        (
            r#"{"base_resp":{"status_code":"11001","status_message":"用户未登录"}}"#,
            false,
        ),
    ] {
        assert_eq!(
            mock_client("200 OK", body)
                .await
                .check_session()
                .await
                .unwrap()
                .valid,
            valid
        );
    }
    for body in [
        r#"{"base_resp":{}}"#,
        r#"{"base_resp":null}"#,
        r#"{}"#,
        r#"{"base_resp":{"status_code":"bad"}}"#,
        r#"{"base_resp":{"status_code":false}}"#,
        r#"{"base_resp":{"status_code":403,"status_message":"权限不足"}}"#,
        "<html>请验证</html>",
    ] {
        assert!(
            mock_client("200 OK", body)
                .await
                .check_session()
                .await
                .is_err(),
            "{body}"
        );
    }
    for status in [
        "401 Unauthorized",
        "403 Forbidden",
        "503 Service Unavailable",
    ] {
        assert!(
            mock_client(status, "{}")
                .await
                .check_session()
                .await
                .is_err()
        );
    }
}

async fn database_contract(pool: &sqlx::PgPool) -> anyhow::Result<()> {
    let migrations = sqlx::migrate!("./migrations");
    sqlx::migrate::Migrator {
        migrations: Cow::Owned(
            migrations
                .iter()
                .filter(|m| m.version != 20_260_812_000_200)
                .cloned()
                .collect(),
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    }
    .run(pool)
    .await?;
    let project: i64 = sqlx::query_scalar("INSERT INTO xingtu_project (project_key, display_name, notification_receive_id) VALUES ('session-test', 'session-test', 'local-test-chat') RETURNING project_id").fetch_one(pool).await?;
    sqlx::query("INSERT INTO xingtu_project_account (xingtu_account_id, project_id, session_status) VALUES ('session-test', $1, 'invalid')").bind(project).execute(pool).await?;
    let repository = XingtuAccountRepository::new(pool.clone(), SessionCipher::for_test());
    let session = XingtuSession::new("test-cookie=value", "test-csrf");
    let revision = repository.upsert_session("session-test", &session).await?;
    let state = || async {
        sqlx::query_as::<_, (String, Option<String>, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::DateTime<chrono::Utc>>)>("SELECT session_status::text, last_error, last_valid_at, last_invalid_at FROM xingtu_project_account WHERE xingtu_account_id = 'session-test'").fetch_one(pool).await
    };
    assert_eq!(state().await?.0, "unknown", "新凭证必须清除旧的失效状态");
    let success = mock_client(
        "200 OK",
        r#"{"base_resp":{"status_code":0,"status_message":"Success"}}"#,
    )
    .await;
    assert!(
        verify_and_record_login(&repository, "session-test", revision, &success)
            .await?
            .valid
    );
    let valid_state = state().await?;
    assert_eq!(valid_state.0, "valid");
    assert!(valid_state.1.is_none());
    assert!(valid_state.2.is_some());
    for (status, body) in [
        ("200 OK", "<html>风控验证</html>"),
        (
            "200 OK",
            r#"{"base_resp":{"status_code":999,"status_message":"请求被限制"}}"#,
        ),
        ("503 Service Unavailable", "{}"),
    ] {
        let client = mock_client(status, body).await;
        assert!(
            verify_and_record_login(&repository, "session-test", revision, &client)
                .await
                .is_err()
        );
        let state = state().await?;
        assert_eq!(state.0, "valid");
        assert!(state.1.unwrap().contains("检测失败"));
        assert_eq!(state.2, valid_state.2);
        assert_eq!(state.3, valid_state.3);
    }
    let invalid = mock_client(
        "200 OK",
        r#"{"base_resp":{"status_code":11001,"status_message":"用户未登录"}}"#,
    )
    .await;
    assert!(
        !verify_and_record_login(&repository, "session-test", revision, &invalid)
            .await?
            .valid
    );
    assert_eq!(state().await?.0, "invalid");
    assert!(state().await?.3.is_some());
    let new_revision = repository.upsert_session("session-test", &session).await?;
    assert_ne!(new_revision, revision);
    assert_eq!(state().await?.0, "unknown");
    assert!(
        !repository
            .update_session_check_status("session-test", Some(false), Some("过时响应"), revision)
            .await?
    );
    assert_eq!(state().await?.0, "unknown");
    let malformed = mock_client("200 OK", "{}").await;
    assert!(
        verify_and_record_login(&repository, "session-test", new_revision, &malformed)
            .await
            .is_err()
    );
    assert_eq!(
        state().await?.0,
        "unknown",
        "检测失败不能把新凭证标为 invalid"
    );
    let success = mock_client("200 OK", r#"{"base_resp":{"status_code":"0"}}"#).await;
    verify_and_record_login(&repository, "session-test", new_revision, &success).await?;
    assert_eq!(state().await?.0, "valid");
    assert!(state().await?.1.is_none());

    // 旧请求先发出，但在新凭证验证成功后才返回，不能把状态覆盖回 invalid。
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0_u8; 4096];
        stream.read(&mut request).await.unwrap();
        started_tx.send(()).unwrap();
        release_rx.await.unwrap();
        let body = r#"{"base_resp":{"status_code":11001}}"#;
        stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    });
    let old_client = XingtuClient {
        session: Arc::new(RwLock::new(Some(session.clone()))),
        http: Client::new(),
        base_url: Arc::from(format!("http://{address}")),
    };
    let old_repository = repository.clone();
    let old_check = tokio::spawn(async move {
        verify_and_record_login(&old_repository, "session-test", new_revision, &old_client).await
    });
    started_rx.await?;
    let latest = repository.upsert_session("session-test", &session).await?;
    let (read_revision, read_session) = repository.session_for_check("session-test").await?;
    assert_eq!(read_revision, latest);
    assert_eq!(read_session.cookie, session.cookie);
    let success = mock_client("200 OK", r#"{"base_resp":{"status_code":0}}"#).await;
    verify_and_record_login(&repository, "session-test", latest, &success).await?;
    release_tx.send(()).unwrap();
    assert!(old_check.await?.is_err());
    server.await?;
    assert_eq!(state().await?.0, "valid");
    assert!(state().await?.1.is_none());
    Ok(())
}

#[tokio::test]
async fn upload_and_detection_preserve_confirmed_status_in_postgres() -> anyhow::Result<()> {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return Ok(());
    };
    let options = PgConnectOptions::from_str(&url)?;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await?;
    let schema = format!(
        "session_check_test_{}_{}",
        std::process::id(),
        chrono::Utc::now().timestamp_micros()
    );
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await?;
    let result = AssertUnwindSafe(database_contract(&pool))
        .catch_unwind()
        .await;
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
