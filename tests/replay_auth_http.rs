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
        .env("CORS_DOMAIN", "dashboard.example.test")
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
    audit_lookup_contract(&client, &base, pool, &jwt).await?;
    let upload =
        || {
            client.post(format!("{base}/api/v1/xingtu/sessions"))
        .header("X-Real-IP","192.0.2.12")
        .header("User-Agent", "Windows Chrome/159.0.0.0")
        .json(&json!({"xingtu_account_id":"lookup-account","cookie":"","csrf_token":"test-only"}))
        };
    assert_eq!(upload().send().await?.status(), 401);
    let rejected = upload().bearer_auth("http-test-upload-key").send().await?;
    assert_eq!(rejected.status(), 400);
    let body = rejected.json::<serde_json::Value>().await?;
    assert_eq!(body["ok"], false);
    assert!(!body.to_string().contains("test-only"));
    let rows:Vec<(String,String,String)>=sqlx::query_as("SELECT outcome,host(source_ip),browser FROM xingtu_session_upload_history WHERE xingtu_account_id='lookup-account'").fetch_all(pool).await?;
    assert_eq!(
        rows,
        vec![(
            "malformed".to_owned(),
            "127.0.0.1".to_owned(),
            "Chrome/159".to_owned()
        )]
    );
    creator_contract(&client, &base, pool).await?;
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

async fn creator_contract(
    client: &reqwest::Client,
    base: &str,
    pool: &sqlx::PgPool,
) -> anyhow::Result<()> {
    let queries = format!("{base}/api/v1/queries");
    let projects = format!("{queries}/public/projects");
    let summary = format!("{queries}/public/summary");
    for path in [
        "projects",
        "contents",
        "videos/with-metrics",
        "v2/live-sessions",
    ] {
        assert_eq!(
            client
                .get(format!("{queries}/{path}"))
                .send()
                .await?
                .status(),
            401
        );
    }
    for path in [
        "video-play/author-total-below",
        "live-pv/weighted-acu-below",
    ] {
        assert_eq!(
            client
                .post(format!("{queries}/v2/audit-extra/{path}"))
                .json(&json!({}))
                .send()
                .await?
                .status(),
            401
        );
    }
    sqlx::raw_sql(r#"
        INSERT INTO xingtu_project (project_id,project_key,display_name,notification_receive_id)
        SELECT n,'prj-'||n,'项目'||n,'chat-'||n FROM unnest(ARRAY[1,3,4]) n;
        INSERT INTO xingtu_project_account (xingtu_account_id,project_id,is_default)
        SELECT 'acc-'||n,n,true FROM unnest(ARRAY[1,3,4]) n;
        INSERT INTO xingtu_activity_period (activity_period_id,project_id,xingtu_account_id,period,task_month,bitable_url)
        SELECT 100+n,n,'acc-'||n,'活动'||n,'2026-12-01','https://example.test/base/'||n FROM unnest(ARRAY[1,3,4]) n;
    "#).execute(pool).await?;
    let res = client
        .get(&projects)
        .header("Origin", "https://dashboard.example.test")
        .send()
        .await?
        .error_for_status()?;
    assert_eq!(
        res.headers()["access-control-allow-origin"],
        "https://dashboard.example.test"
    );
    let etag = res.headers()["etag"].clone();
    let list = res.json::<serde_json::Value>().await?;
    assert_eq!(
        list[0],
        json!({"project_id":3,"activity_period_id":103,"period":"活动3"})
    );
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|row| row["project_id"] != 4 && row.as_object().unwrap().len() == 3)
    );
    sqlx::raw_sql("UPDATE query_cache_revision SET revision=revision+1; UPDATE xingtu_activity_period SET period=period WHERE activity_period_id=103;").execute(pool).await?;
    let revalidate = || client.get(&projects).header("If-None-Match", etag.clone());
    let same = revalidate().send().await?;
    assert_eq!(same.status(), 304);
    assert!(same.bytes().await?.is_empty());
    sqlx::query("UPDATE xingtu_activity_period SET period='已更新' WHERE activity_period_id=103")
        .execute(pool)
        .await?;
    let changed = revalidate().send().await?;
    assert_ne!(changed.headers()["etag"], etag);
    assert_eq!(
        changed.json::<serde_json::Value>().await?[0]["period"],
        "已更新"
    );

    let post = |id, period| {
        client
            .post(&summary)
            .json(&json!({"project_id":id,"activity_period_id":period}))
    };
    for (id, period) in [(1, 103), (3, 101), (4, 104), (2, 67)] {
        assert_eq!(post(id, period).send().await?.status(), 404);
    }
    assert_eq!(
        client
            .post(&summary)
            .json(&json!({"project_id":3,"activity_period_id":103,"conditions":{"key":"x"}}))
            .send()
            .await?
            .status(),
        400
    );
    let empty = post(3, 103)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    assert_eq!(empty["acu"]["cutoffs"][0], json!({"top":3,"value":null}));

    sqlx::raw_sql(r#"
        INSERT INTO xingtu_activity_content_config (activity_period_id,content_type,xingtu_task_id,main_table_id)
        SELECT n, kind::xingtu_content_type, kind||n,'table'||n FROM unnest(ARRAY[101,103]) n CROSS JOIN unnest(ARRAY['video','live']) kind;
        INSERT INTO xingtu_feishu_source (content_config_id,content_type,feishu_sheet_url,trigger_type,stat_date)
        SELECT content_config_id,content_type,'https://example.test/'||content_config_id,'manual','2026-12-01'
        FROM xingtu_activity_content_config WHERE activity_period_id IN (101,103);
        INSERT INTO video_content (content_config_id,video_id,author_uid,publish_time,audit_result,audit_extra)
        SELECT content_config_id,'v'||n,CASE WHEN n<3 THEN 'one' ELSE 'two' END,'2026-12-01',
            CASE WHEN n=4 THEN '拒绝' ELSE '审核通过' END,
            CASE WHEN n=1 THEN '{"extra_tag":["攻略","二创"]}'::jsonb ELSE '{"extra_tag":"攻略"}'::jsonb END
        FROM xingtu_activity_content_config CROSS JOIN generate_series(1,4) n
        WHERE activity_period_id IN (101,103) AND content_type='video';
        INSERT INTO video_daily_metric (content_config_id,feishu_source_id,stat_date,video_id,play_count)
        SELECT content_config_id,feishu_source_id,'2026-12-01'::date+d,video_id,
          CASE WHEN d=0 THEN 5 WHEN video_id='v3' THEN 23 ELSE 50000 END
        FROM xingtu_activity_content_config JOIN xingtu_feishu_source USING(content_config_id)
        JOIN video_content USING(content_config_id) CROSS JOIN generate_series(0,1) d
        WHERE activity_period_id IN (101,103);
        -- 两位主播均超 45 小时、满 2 万 PV，第 15 天各分两场播满 3600 / 3599 秒。
        INSERT INTO live_session (content_config_id,feishu_source_id,live_room_id,anchor_uid,start_time,
            live_duration_seconds,live_exposure_pv,acu,audit_result)
        SELECT content_config_id,feishu_source_id,uid||n,uid,'2026-12-01'::date+least(n,15),
          CASE WHEN n<=14 THEN 12000 WHEN n=16 AND uid='b' THEN 1799 ELSE 1800 END,
          1250, CASE WHEN n>14 THEN NULL WHEN uid='b' THEN 10 ELSE 5 END,'审核通过'
        FROM xingtu_activity_content_config JOIN xingtu_feishu_source USING(content_config_id)
        CROSS JOIN generate_series(1,16) n CROSS JOIN unnest(ARRAY['a','b']) uid
        WHERE activity_period_id IN (101,103) AND xingtu_activity_content_config.content_type='live';
        UPDATE query_cache_revision SET revision=revision+1;
    "#).execute(pool).await?;
    let rok = post(1, 101)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    assert_eq!(
        rok,
        json!({"summary":{"total_play_count":23,"total_live_exposure_pv":20000}})
    );
    let tata = post(3, 103)
        .send()
        .await?
        .error_for_status()?
        .json::<serde_json::Value>()
        .await?;
    let cuts = |value: serde_json::Value| json!([{"top":3,"value":value},{"top":10,"value":value},{"top":30,"value":value}]);
    assert_eq!(
        tata,
        json!({
            "strategy":{"total":100023,"participants":2,"cutoffs":cuts(json!(23))},
            "creative":{"total":50000,"participants":1,"cutoffs":cuts(json!(50000))},
            "acu":{"participants":2,"cutoffs":cuts(json!(5.0))},
            "live":{"total":40000},"eligibleLive":{"total":20000}
        })
    );
    sqlx::query("UPDATE xingtu_project SET is_active=false WHERE project_id=3")
        .execute(pool)
        .await?;
    assert_eq!(post(3, 103).send().await?.status(), 404);
    Ok(())
}

async fn audit_lookup_contract(
    client: &reqwest::Client,
    base: &str,
    pool: &sqlx::PgPool,
    jwt: &str,
) -> anyhow::Result<()> {
    let lookup = format!("{base}/api/v1/queries/audit-results");
    let batch = format!("{lookup}/batch");
    for token in [MUTATION, jwt, "tmp_test"] {
        assert_eq!(
            client
                .get(&lookup)
                .bearer_auth(token)
                .send()
                .await?
                .status(),
            401
        );
        assert_eq!(
            client
                .post(&batch)
                .bearer_auth(token)
                .send()
                .await?
                .status(),
            401
        );
    }
    for query in ["", "?video_id=00123&live_room_id=00123", "?video_id=%20"] {
        assert_eq!(
            client
                .get(format!("{lookup}{query}"))
                .bearer_auth(INTERNAL)
                .send()
                .await?
                .status(),
            400
        );
    }
    assert_eq!(
        client
            .post(&batch)
            .bearer_auth(INTERNAL)
            .json(&json!({}))
            .send()
            .await?
            .status(),
        400
    );

    let video_config: i64 = sqlx::query_scalar(
        r#"WITH project AS (
            INSERT INTO xingtu_project (project_id, project_key, display_name, notification_receive_id)
            VALUES (2, 'lookup-project', '查询测试', 'lookup-chat') RETURNING project_id
        ), account AS (
            INSERT INTO xingtu_project_account (xingtu_account_id, project_id, is_default)
            SELECT 'lookup-account', project_id, true FROM project RETURNING project_id, xingtu_account_id
        ), period AS (
            INSERT INTO xingtu_activity_period (activity_period_id, project_id, xingtu_account_id, period, task_month, bitable_url)
            SELECT 67, project_id, xingtu_account_id, '查询测试', DATE '2026-10-01', 'https://example.test/base'
            FROM account RETURNING activity_period_id
        )
        INSERT INTO xingtu_activity_content_config (activity_period_id, content_type, xingtu_task_id, main_table_id)
        SELECT activity_period_id, 'video', 'lookup-video', 'test-table' FROM period
        RETURNING content_config_id"#,
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO video_content (content_config_id, video_id, publish_time, audit_result, label, audit_extra)
           SELECT $1, lpad(n::text, 5, '0'), TIMESTAMP '2026-10-01 10:00:00',
                  '审核通过', '精品', '{"key":"00123","额外":true,"nested":{"key":1}}'::jsonb
           FROM generate_series(1, 105) n"#,
    )
    .bind(video_config)
    .execute(pool)
    .await?;
    sqlx::query(
        r#"WITH config AS (
            INSERT INTO xingtu_activity_content_config (activity_period_id, content_type, xingtu_task_id, main_table_id)
            SELECT activity_period_id, 'live', 'lookup-live', 'test-table'
            FROM xingtu_activity_content_config WHERE content_config_id = $1 RETURNING content_config_id
        ), source AS (
            INSERT INTO xingtu_feishu_source (content_config_id, content_type, feishu_sheet_url, trigger_type, stat_date)
            SELECT content_config_id, 'live', 'https://example.test/live', 'manual', DATE '2026-10-01'
            FROM config RETURNING content_config_id, feishu_source_id
        )
        INSERT INTO live_session (content_config_id, feishu_source_id, live_room_id, start_time, audit_result, audit_extra)
        SELECT content_config_id, feishu_source_id, '00001', TIMESTAMP '2026-10-01 11:00:00',
               '不通过', '{"key":"00123","理由":"待补充"}'::jsonb FROM source"#,
    )
    .bind(video_config)
    .execute(pool)
    .await?;
    let video: serde_json::Value = client
        .get(&lookup)
        .query(&[("video_id", "00001")])
        .bearer_auth(INTERNAL)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(video["meta"]["total"], 1);
    assert_eq!(video["data"][0]["video_id"], "00001");
    assert_eq!(video["data"][0]["audit_result"], "审核通过");
    assert_eq!(video["data"][0]["label"], "精品");
    assert_eq!(
        video["data"][0]["audit_extra"],
        json!({"额外":true,"nested":{"key":1}})
    );
    let live: serde_json::Value = client
        .get(&lookup)
        .query(&[("live_room_id", "00001")])
        .bearer_auth(INTERNAL)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(live["meta"]["total"], 1);
    assert_eq!(live["data"][0]["live_room_id"], "00001");
    assert_eq!(live["data"][0]["audit_result"], "不通过");
    assert!(live["data"][0]["label"].is_null());
    assert_eq!(live["data"][0]["audit_extra"], json!({"理由":"待补充"}));
    let mut ids: Vec<_> = (1..=105).rev().map(|n| format!("{n:05}")).collect();
    ids.extend([" 00001 ".to_owned(), "unknown".to_owned()]);
    let mut body = json!({"video_ids":ids,"live_room_ids":["00001"],"limit":3,"offset":99});
    let page: serde_json::Value = client
        .post(&batch)
        .bearer_auth(INTERNAL)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(page["meta"]["total"], 106);
    assert_eq!(page["meta"]["next_offset"], 102);
    assert_eq!(page["data"][0]["video_id"], "00099");
    assert_eq!(page["data"][1]["video_id"], "00100");
    assert_eq!(page["data"][2]["video_id"], "00101");
    body["offset"] = json!(0);
    let first: serde_json::Value = client
        .post(&batch)
        .bearer_auth(INTERNAL)
        .json(&body)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(first["data"][0], live["data"][0]);
    assert_eq!(first["data"][1], video["data"][0]);
    period_key_contract(client, base, pool, video_config).await?;
    Ok(())
}

async fn period_key_contract(
    client: &reqwest::Client,
    base: &str,
    pool: &sqlx::PgPool,
    video_config: i64,
) -> anyhow::Result<()> {
    let period: i64 = sqlx::query_scalar(
        "SELECT activity_period_id FROM xingtu_activity_content_config WHERE content_config_id=$1",
    )
    .bind(video_config)
    .fetch_one(pool)
    .await?;
    let other: i64 = sqlx::query_scalar(
        "INSERT INTO xingtu_activity_period (project_id,xingtu_account_id,period,task_month,bitable_url)
         SELECT project_id,xingtu_account_id,'另一期',DATE '2026-11-01',bitable_url
         FROM xingtu_activity_period WHERE activity_period_id=$1 RETURNING activity_period_id"
    ).bind(period).fetch_one(pool).await?;
    sqlx::query(
        r#"INSERT INTO koc_settlement VALUES
           ($1, '001', '00123', '{"<x>备注":"hidden","明细":[{"<成本>":42,"金额":10}]}'),
           ($1, '002', '00123', '{}'), ($1, '001', 'other', '{"other":true}'),
           ($2, '001', '00123', '{"other":true}')"#,
    )
    .bind(period)
    .bind(other)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO koc_special_handling VALUES ($1,'001','00123','{}')")
        .bind(period)
        .execute(pool)
        .await?;
    let body = json!({
        "project_id": 2,
        "activity_period_id": 67,
        "conditions": {"key":"00123"},
        "limit":500,
        "offset":0
    });
    let origin = "https://dashboard.example.test";
    let koc = format!("{base}/api/v1/queries/v2/koc/search");
    let audit = format!("{base}/api/v1/queries/v2/audit-extra/search");
    for path in [&koc, &audit] {
        let preflight = client
            .request(reqwest::Method::OPTIONS, path)
            .header("Origin", origin)
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "content-type")
            .send()
            .await?;
        assert_eq!(preflight.headers()["access-control-allow-origin"], origin);
        let response = client
            .post(path)
            .header("Origin", origin)
            .json(&body)
            .send()
            .await?
            .error_for_status()?;
        assert_eq!(response.headers()["access-control-allow-origin"], origin);
        assert_eq!(response.headers()["cache-control"], "no-store");
        let data: serde_json::Value = response.json().await?;
        assert!(!data.to_string().contains(r#""00123""#));
        let short: serde_json::Value = client
            .post(path)
            .json(&json!({
                "activity_period_id":period,"key":"00123","limit":1,"offset":1
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut wrong_scope = body.clone();
        wrong_scope["project_id"] = json!(3);
        let wrong: serde_json::Value = client
            .post(path)
            .json(&wrong_scope)
            .send()
            .await?
            .json()
            .await?;
        assert!(wrong.get("scope").is_none());
        assert!(
            wrong
                .get("settlements")
                .is_none_or(|rows| rows == &json!([]))
        );
        if path == &koc {
            assert_eq!(
                short["settlements"],
                json!([{"koc_uid":"002","content":{}}])
            );
            assert_eq!(
                data["settlements"],
                json!([
                    {"koc_uid":"001","content":{"明细":[{"金额":10}]}},
                    {"koc_uid":"002","content":{}}
                ])
            );
            assert_eq!(
                data["special_handlings"],
                json!([{"koc_uid":"001","content":{}}])
            );
        } else {
            assert_eq!(short["videos"]["data"].as_array().unwrap().len(), 1);
            assert_eq!(data["videos"]["data"].as_array().unwrap().len(), 105);
            assert_eq!(data["summary"]["video_count"], 105);
            assert_eq!(data["summary"]["live_session_count"], 1);
        }
        assert!(
            !client
                .post(path)
                .json(&json!({"activity_period_id":period,"key":" "}))
                .send()
                .await?
                .status()
                .is_success()
        );
    }
    for conditions in [
        json!({"额外":true}),
        json!({"key":null}),
        json!({"key":{}}),
        json!({"key":"00123","额外":true}),
    ] {
        assert_eq!(
            client
                .post(&audit)
                .json(&json!({"activity_period_id":period,"conditions":conditions}))
                .send()
                .await?
                .status(),
            401
        );
    }
    let mut scoped = body.clone();
    scoped["conditions"]["额外"] = json!(true);
    let filtered: serde_json::Value = client
        .post(&audit)
        .bearer_auth(INTERNAL)
        .json(&scoped)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(filtered["summary"]["video_count"], 105);
    assert_eq!(filtered["summary"]["live_session_count"], 0);
    let miss = client
        .post(&audit)
        .json(&json!({"activity_period_id":period,"key":"wrong"}))
        .send()
        .await?;
    assert_eq!(miss.status(), 404);
    assert!(!miss.text().await?.contains("lookup-project"));
    for name in ["settlement", "special-handling"] {
        let path = format!("{base}/api/v1/workflows/{name}/sync");
        let request = || {
            client
                .post(&path)
                .json(&json!({"activity_period_id":period}))
        };
        assert_eq!(request().send().await?.status(), 401);
        assert_eq!(request().bearer_auth(INTERNAL).send().await?.status(), 401);
        assert_eq!(request().bearer_auth(MUTATION).send().await?.status(), 400);
    }
    sqlx::query("UPDATE xingtu_activity_period SET settlement_table_id='new-table' WHERE activity_period_id=$1")
        .bind(period).execute(pool).await?;
    let updated: serde_json::Value = client.post(&koc).json(&body).send().await?.json().await?;
    assert_eq!(updated["settlements"], json!([]));
    assert_eq!(updated["special_handlings"].as_array().unwrap().len(), 1);
    let periods = format!("{base}/api/v1/admin/projects/2/periods");
    let mut payload = json!({
        "period":"结算测试","task_month":"2026-12-01","bitable_url":"https://example.test/base/app",
        "settlement_table_id":"tblPay","special_handling_table_id":"tblOther",
        "contents":[{"content_type":"video","xingtu_task":{"task_id":"period-test"},
                     "tables":{"main_table_id":"tblMain"}}]
    });
    let created: serde_json::Value = client
        .post(&periods)
        .bearer_auth(MUTATION)
        .json(&payload)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(created["activity"]["settlement_table_id"], "tblPay");
    assert_eq!(created["activity"]["special_handling_table_id"], "tblOther");
    let id = created["activity"]["activity_period_id"].as_i64().unwrap();
    payload["settlement_table_id"] = json!("");
    payload["special_handling_table_id"] = json!("tblOther2");
    let changed: serde_json::Value = client
        .put(format!("{periods}/{id}"))
        .bearer_auth(MUTATION)
        .json(&payload)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(changed["activity"]["settlement_table_id"].is_null());
    assert_eq!(
        changed["activity"]["special_handling_table_id"],
        "tblOther2"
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
