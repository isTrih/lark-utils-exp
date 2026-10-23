use crate::server::error::{ApiError, ApiResult};
use crate::server::state::state_from_depot;
use salvo::oapi::{ToParameters, ToSchema};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

pub fn routes() -> Router {
    Router::with_path("admin/live-sessions/{live_room_id}/replay-url")
        .hoop(crate::server::auth::require_internal_api_token)
        .get(get_replay_url)
}

#[derive(Debug, Deserialize, ToParameters)]
#[salvo(parameters(default_parameter_in = Path))]
struct ReplayPath {
    /// 直播场次 ID，按字符串传入，保留前导零。
    live_room_id: String,
}

#[derive(Debug, Default, Deserialize, Serialize, ToParameters, ToSchema)]
#[salvo(parameters(default_parameter_in = Query))]
pub struct ReplayQuery {
    /// 可选：仅查询指定内容配置；不传时查询该场次在全部配置中的最新链接。
    pub content_config_id: Option<i64>,
}

#[endpoint(
    tags("admin"),
    summary = "按直播场次 ID 查询回放链接",
    description = "仅接受 INTERNAL_API_TOKEN 的 Bearer 鉴权，不接受 MUTATION_API_TOKEN、ADMIN_API_TOKEN 或登录 JWT。返回数据库最近同步的回放 URL 字符串；不存在、空链接或星图 player 的 code 为空时返回 JSON null。不会向星图实时申请新链接，已同步链接仍受星图有效期限制。结果缓存最多 5 分钟，业务写工作流完成后共享失效。"
)]
async fn get_replay_url(
    path: ReplayPath,
    query: ReplayQuery,
    depot: &mut Depot,
) -> ApiResult<Option<String>> {
    let room = path.live_room_id.trim();
    if room.is_empty() || room.len() > 256 || room.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "live_room_id 须为 1..256 字节的非空场次 ID",
        ));
    }
    if query.content_config_id.is_some_and(|id| id <= 0) {
        return Err(ApiError::bad_request("content_config_id 必须大于 0"));
    }
    let state = state_from_depot(depot)?;
    let key = format!(
        "live-replay:{}",
        serde_json::to_string(&(room, query.content_config_id)).map_err(ApiError::internal)?
    );
    let result = state
        .query_cache
        .get_or_try_insert(key, || async {
            find_replay_url(&state.pool, room, query.content_config_id).await
        })
        .await?;
    Ok(Json(result))
}

/// 只查最新记录；最新记录为空时不回退到旧链接。
pub async fn find_replay_url(
    pool: &PgPool,
    room: &str,
    content_config_id: Option<i64>,
) -> anyhow::Result<Option<String>> {
    let value: Option<Option<String>> = sqlx::query_scalar(
        r#"SELECT live_url FROM live_session
           WHERE live_room_id = $1 AND ($2::bigint IS NULL OR content_config_id = $2)
           ORDER BY last_seen_at DESC, content_config_id DESC
           LIMIT 1"#,
    )
    .bind(room)
    .bind(content_config_id)
    .fetch_optional(pool)
    .await?;
    Ok(normalize_replay_url(value.flatten().as_deref()))
}

fn normalize_replay_url(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    let parsed = url::Url::parse(value).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if matches!(parsed.host_str(), Some("xingtu.cn" | "www.xingtu.cn"))
        && parsed.path().trim_end_matches('/') == "/player"
        && !parsed
            .query_pairs()
            .find(|(key, _)| key == "code")
            .is_some_and(|(_, code)| !code.trim().is_empty())
    {
        return None;
    }
    Some(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_endpoint_is_documented() {
        let document = serde_json::to_value(
            salvo::oapi::OpenApi::new("test", "1.0.0")
                .merge_router_with_base(&crate::server::api::routes(), ""),
        )
        .unwrap();
        let operation =
            &document["paths"]["api/v1/admin/live-sessions/{live_room_id}/replay-url"]["get"];
        assert!(operation["responses"].get("200").is_some());
        let parameters = operation["parameters"].as_array().unwrap();
        assert!(
            parameters
                .iter()
                .any(|p| p["name"] == "live_room_id" && p["required"] == true)
        );
        assert!(parameters.iter().any(|p| p["name"] == "content_config_id"));
    }

    #[test]
    fn empty_or_invalid_replays_are_json_null() {
        for value in [
            None,
            Some(""),
            Some("  "),
            Some("NULL"),
            Some("javascript:alert(1)"),
            Some("https://www.xingtu.cn/player?code="),
            Some("https://www.xingtu.cn/player?code=   "),
            Some("https://www.xingtu.cn/player?code=%20"),
            Some("https://www.xingtu.cn/player?other=1"),
            Some("https://xingtu.cn/player/?code=&other=1"),
        ] {
            let result = normalize_replay_url(value);
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::Value::Null,
                "{value:?}"
            );
        }
    }

    #[test]
    fn valid_replay_preserves_the_signed_query() {
        let value = "https://www.xingtu.cn/player?code=abc%2B123&signature=a%2Fb";
        assert_eq!(
            normalize_replay_url(Some(&format!(" {value} "))).as_deref(),
            Some(value)
        );
    }
}
