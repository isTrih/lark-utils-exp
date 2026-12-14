use super::api::{PeriodSearchBody, RequiredJsonBody};
use super::error::{ApiError, ApiResult};
use super::state::state_from_depot;
use crate::lark::sheets::get_spreadsheet_token;
use crate::pipeline::audit_result_sync::normalize_audit_extra_value;
use crate::pipeline::bitable::read_existing_records_with_retry;
use salvo::oapi::ToSchema;
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Row};
use std::collections::HashSet;

#[derive(Serialize, ToSchema)]
struct KocRow {
    koc_uid: String,
    content: Value,
}

#[derive(Serialize, ToSchema)]
pub(super) struct KocResult {
    activity_period_id: i64,
    settlements: Vec<KocRow>,
    special_handlings: Vec<KocRow>,
}

// 保护嵌套对象、数组以及飞书文本列中序列化的 JSON。
pub(super) fn redact_hidden(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|name, _| {
                let name = name.trim();
                !(name.starts_with('<') && name.ends_with('>') || name.contains("<x>"))
            });
            fields.values_mut().for_each(redact_hidden);
        }
        Value::Array(items) => items.iter_mut().for_each(redact_hidden),
        Value::String(text) if text.trim_start().starts_with(['{', '[']) => {
            if let Ok(mut nested) = serde_json::from_str::<Value>(text) {
                redact_hidden(&mut nested);
                *text = nested.to_string();
            } else if text.contains("<x>") {
                *value = Value::Null;
            }
        }
        _ => {}
    }
}

#[endpoint(
    tags("queries"),
    summary = "按期次和 key 查询结算与特殊处理",
    description = "公开只读。传 activity_period_id 和 key 或仅 conditions.key。可传 project_id 校验归属，limit/offset 对两表分别分页，默认返回全部。不回显 key 或隐藏字段。"
)]
pub(super) async fn search(
    body: RequiredJsonBody<PeriodSearchBody>,
    depot: &mut Depot,
    res: &mut Response,
) -> ApiResult<KocResult> {
    let query = body.into_inner().normalized()?;
    res.headers_mut().insert(
        "cache-control",
        salvo::http::HeaderValue::from_static("no-store"),
    );
    Ok(Json(lookup(&state_from_depot(depot)?.pool, &query).await?))
}

async fn lookup(pool: &PgPool, query: &PeriodSearchBody) -> Result<KocResult, ApiError> {
    let key = query
        .only_key()
        .ok_or_else(|| ApiError::bad_request("仅支持非空字符串 key"))?;
    let rows = sqlx::query(
        "WITH scope AS (
            SELECT activity_period_id FROM xingtu_activity_period
            WHERE activity_period_id = $1 AND ($3::bigint IS NULL OR project_id = $3)
         )
         (SELECT true AS settlement, koc_uid, content FROM koc_settlement JOIN scope USING(activity_period_id)
          WHERE key = $2 ORDER BY koc_uid LIMIT $4 OFFSET $5)
         UNION ALL
         (SELECT false, koc_uid, content FROM koc_special_handling JOIN scope USING(activity_period_id)
          WHERE key = $2 ORDER BY koc_uid LIMIT $4 OFFSET $5)
         ORDER BY koc_uid",
    )
    .bind(query.activity_period_id)
    .bind(key)
    .bind(query.project_id)
    .bind(query.limit.map(|v| v.clamp(1,500)))
    .bind(query.offset.unwrap_or(0).max(0))
    .fetch_all(pool)
    .await?;
    let mut result = KocResult {
        activity_period_id: query.activity_period_id,
        settlements: Vec::new(),
        special_handlings: Vec::new(),
    };
    for row in rows {
        let mut content: Value = row.try_get("content")?;
        redact_hidden(&mut content);
        let item = KocRow {
            koc_uid: row.try_get("koc_uid")?,
            content,
        };
        if row.try_get("settlement")? {
            result.settlements.push(item);
        } else {
            result.special_handlings.push(item);
        }
    }
    Ok(result)
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SyncRequest {
    activity_period_id: i64,
}

#[derive(Serialize, ToSchema)]
pub(super) struct SyncResult {
    activity_period_id: i64,
    records_synced: usize,
}

#[endpoint(tags("workflows"), summary = "同步指定期次结算表（需项目管理权限）")]
pub(super) async fn sync_settlement(
    body: RequiredJsonBody<SyncRequest>,
    depot: &mut Depot,
) -> ApiResult<SyncResult> {
    sync(body.into_inner().activity_period_id, "settlement", depot).await
}

#[endpoint(
    tags("workflows"),
    summary = "同步指定期次特殊处理表（需项目管理权限）"
)]
pub(super) async fn sync_special_handling(
    body: RequiredJsonBody<SyncRequest>,
    depot: &mut Depot,
) -> ApiResult<SyncResult> {
    sync(
        body.into_inner().activity_period_id,
        "special_handling",
        depot,
    )
    .await
}

async fn sync(id: i64, kind: &'static str, depot: &mut Depot) -> ApiResult<SyncResult> {
    let state = state_from_depot(depot)?;
    let pool = &state.pool;
    let project_id = super::auth::require_period_manage(depot, pool, id).await?;
    let source: (String, Option<String>) = sqlx::query_as(&format!(
        "SELECT bitable_url, {kind}_table_id FROM xingtu_activity_period
         WHERE activity_period_id=$1 AND project_id=$2"
    ))
    .bind(id)
    .bind(project_id)
    .fetch_one(pool)
    .await?;
    let (url, Some(table_id)) = source else {
        return Err(ApiError::bad_request(format!("期次未配置 {kind}_table_id")));
    };
    let token =
        get_spreadsheet_token(&url).map_err(|_| ApiError::bad_request("期次多维表地址无效"))?;
    let client = state
        .workflow
        .project_lark
        .client_for_project(project_id)
        .await?;
    let records = read_existing_records_with_retry(&client, &token, &table_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    let rows = parse_rows(records.into_iter().map(|record| record.fields))?;

    replace_rows(pool, kind, id, project_id, &url, &table_id, &rows).await?;
    Ok(Json(SyncResult {
        activity_period_id: id,
        records_synced: rows.len(),
    }))
}

async fn replace_rows(
    pool: &PgPool,
    kind: &'static str,
    id: i64,
    project_id: i64,
    url: &str,
    table_id: &str,
    rows: &[SourceRow],
) -> Result<(), ApiError> {
    // 飞书读取期间不占用数据库事务，落库前锁定期次并复核来源。
    let mut tx = pool.begin().await?;
    let current = sqlx::query_scalar::<_, i64>(&format!(
        "SELECT activity_period_id FROM xingtu_activity_period
         WHERE activity_period_id=$1 AND project_id=$2 AND bitable_url=$3
         AND {kind}_table_id=$4 FOR UPDATE"
    ))
    .bind(id)
    .bind(project_id)
    .bind(url)
    .bind(table_id)
    .fetch_optional(&mut *tx)
    .await?;
    if current.is_none() {
        return Err(ApiError::conflict("同步期间期次配置已变更，请重新同步"));
    }
    sqlx::query(&format!(
        "DELETE FROM koc_{kind} WHERE activity_period_id=$1"
    ))
    .bind(id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(&format!(
        "INSERT INTO koc_{kind} (activity_period_id, koc_uid, key, content)
         SELECT $1, koc_uid, key, content FROM jsonb_to_recordset($2)
         AS r(koc_uid text, key text, content jsonb)"
    ))
    .bind(id)
    .bind(sqlx::types::Json(&rows))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Serialize)]
struct SourceRow {
    koc_uid: String,
    key: String,
    content: Value,
}

fn parse_rows(records: impl Iterator<Item = Value>) -> Result<Vec<SourceRow>, ApiError> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (index, fields) in records.enumerate() {
        let n = index + 1;
        let Value::Object(fields) = fields else {
            return Err(ApiError::bad_request(format!("第 {n} 条记录格式无效")));
        };
        let mut content = serde_json::Map::new();
        for (name, value) in fields {
            let name = match name.trim() {
                "UID" | "koc_uid" => "uid",
                name => name,
            };
            if content
                .insert(name.to_owned(), normalize_audit_extra_value(&value))
                .is_some()
            {
                return Err(ApiError::bad_request(format!("第 {n} 条记录存在重名字段")));
            }
        }
        let mut take = |name: &str| match content.remove(name) {
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
            Some(Value::Number(number)) => Ok(number.to_string()),
            _ => Err(ApiError::bad_request(format!(
                "第 {n} 条记录缺少有效的 {name}"
            ))),
        };
        let koc_uid = take("uid")?;
        let key = take("key")?;
        if !seen.insert((koc_uid.clone(), key.clone())) {
            return Err(ApiError::conflict(format!(
                "第 {n} 条记录的期次、UID 和 key 组合重复"
            )));
        }
        rows.push(SourceRow {
            koc_uid,
            key,
            content: Value::Object(content),
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_text_fields_and_filters_nested_content() {
        let row = json!({
            "uid":[{"type":"text","text":"007"}],
            "key":{"type":1,"value":[{"text":"00123"}]},
            "金额":{"type":2,"value":15}, "<x>备注":"internal",
            "详情":[{"<成本>":34,"标签":"公开"}],
            "json":r#"{"value":{"<x>":1,"ok":true}}"#
        });
        let mut rows = parse_rows([row.clone()].into_iter()).unwrap();
        let parsed = &mut rows[0];
        assert_eq!(parsed.koc_uid, "007");
        assert_eq!(parsed.key, "00123");
        assert_eq!(parsed.content["<x>备注"], "internal");
        redact_hidden(&mut parsed.content);
        assert_eq!(
            parsed.content,
            json!({
                "金额":15,"详情":[{"标签":"公开"}],"json":r#"{"value":{"ok":true}}"#
            })
        );
        assert!(parse_rows([row.clone(), row].into_iter()).is_err());
        assert!(parse_rows([json!({"uid":"007","key":" "})].into_iter()).is_err());
    }

    #[tokio::test]
    async fn replacement_is_scoped_and_checks_the_source() -> anyhow::Result<()> {
        let Ok(database) = std::env::var("TEST_DATABASE_URL") else {
            return Ok(());
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&database)
            .await?;
        sqlx::raw_sql(
            "CREATE TEMP TABLE xingtu_activity_period (activity_period_id bigint, project_id bigint,
                bitable_url text, settlement_table_id text, special_handling_table_id text);
             INSERT INTO xingtu_activity_period VALUES (67,2,'url','a','b'),(68,2,'url','c','d');
             CREATE TEMP TABLE koc_settlement (activity_period_id bigint, koc_uid text, key text,
                content jsonb, PRIMARY KEY(activity_period_id,key,koc_uid));
             CREATE TEMP TABLE koc_special_handling (LIKE koc_settlement INCLUDING ALL);"
        ).execute(&pool).await?;
        let rows = parse_rows(
            [
                json!({"uid":"01","key":"00123","金额":30}),
                json!({"uid":"02","key":"00123","金额":12}),
            ]
            .into_iter(),
        )
        .unwrap();
        for (kind, table) in [("settlement", "a"), ("special_handling", "b")] {
            replace_rows(&pool, kind, 67, 2, "url", table, &rows)
                .await
                .unwrap();
            replace_rows(&pool, kind, 67, 2, "url", table, &rows[..1])
                .await
                .unwrap();
            assert!(
                replace_rows(&pool, kind, 67, 2, "url", "stale", &[])
                    .await
                    .is_err()
            );
        }
        let query = serde_json::from_value::<PeriodSearchBody>(json!({
            "project_id":2,"activity_period_id":67,"conditions":{"key":"00123"}
        }))?;
        let data = lookup(&pool, &query).await.unwrap();
        assert_eq!(data.settlements.len(), 1);
        assert_eq!(data.special_handlings.len(), 1);
        assert_eq!(data.settlements[0].content["金额"], 30);
        Ok(())
    }
}
