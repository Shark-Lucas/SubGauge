use super::{
    client::{Api, ApiError, Session},
    stats,
};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{
    header::{COOKIE, ORIGIN, SET_COOKIE},
    Method, StatusCode,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use url::Url;

const SITE: &str = "https://scai.my";
const REFRESH_COOKIE: &str = "new_api_refresh=";

pub fn supports(site: &str) -> bool {
    site == SITE
}

pub fn is_host(site: &str) -> bool {
    Url::parse(site).is_ok_and(|url| url.host_str() == Some("scai.my"))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ScaiSession {
    user_id: i64,
    sid: String,
    quota_per_unit: u64,
}

fn parse_session(
    v: &Value,
    cookie: Option<String>,
    quota_per_unit: u64,
) -> Result<Session, ApiError> {
    let text = |value: &Value| value.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
    Ok(Session {
        access_token: text(&v["access_token"]).ok_or("ScAI 未返回访问令牌。")?,
        refresh_token: Some(
            cookie
                .filter(|s| !s.is_empty())
                .ok_or("ScAI 未返回续期会话。")?,
        ),
        expires_at: v["access_expires_at"]
            .as_i64()
            .ok_or("ScAI 未返回会话有效期。")?,
        scai: Some(ScaiSession {
            user_id: v["user"]["id"]
                .as_i64()
                .filter(|&id| id > 0)
                .ok_or("ScAI 未返回有效用户 ID。")?,
            sid: text(&v["session"]["sid"]).ok_or("ScAI 未返回会话 ID。")?,
            quota_per_unit,
        }),
    })
}

async fn send(
    api: &Api,
    req: reqwest::RequestBuilder,
) -> Result<(Value, Option<String>), ApiError> {
    let (v, status, headers) = api.send_json(req, "ScAI 未返回有效 JSON 数据。").await?;
    if !status.is_success() || v["success"].as_bool() != Some(true) {
        return Err(ApiError {
            message: match status {
                StatusCode::UNAUTHORIZED => "ScAI 登录已过期，请重新登录。",
                StatusCode::FORBIDDEN => "ScAI 拒绝访问当前接口。",
                _ => "ScAI 请求失败，请检查登录信息或稍后重试。",
            }
            .into(),
            unauthorized: status == StatusCode::UNAUTHORIZED,
            retry_after: None,
        });
    }
    let cookie = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .find_map(|h| {
            h.strip_prefix(REFRESH_COOKIE)?
                .split(';')
                .next()
                .map(str::to_owned)
        });
    Ok((v["data"].clone(), cookie))
}

pub async fn login(
    api: &Api,
    site: &str,
    username: &str,
    password: &str,
) -> Result<Session, ApiError> {
    let status = send(api, api.client.get(format!("{site}/api/status")))
        .await?
        .0;
    let unit = status["quota_per_unit"]
        .as_u64()
        .filter(|&n| n > 0)
        .ok_or("ScAI 未返回额度换算单位。")?;
    let req = api
        .client
        .post(format!("{site}/api/user/login"))
        .json(&json!({ "username": username, "password": password }));
    let (v, cookie) = send(api, req).await?;
    if v["require_2fa"].as_bool() == Some(true) {
        return Err("该 ScAI 账号要求二次验证，当前适配仅支持账号密码登录。".into());
    }
    parse_session(&v, cookie, unit)
}

async fn auth_action(
    api: &Api,
    site: &str,
    action: &str,
    session: &Session,
) -> Result<(Value, Option<String>), ApiError> {
    let (Some(meta), Some(refresh)) = (&session.scai, &session.refresh_token) else {
        return Err(expired());
    };
    let req = api
        .client
        .request(Method::POST, format!("{site}/api/user/auth/{action}"))
        .header(ORIGIN, site)
        .header("X-Auth-Session", &meta.sid)
        .header(COOKIE, format!("{REFRESH_COOKIE}{refresh}"));
    send(api, req).await
}

fn expired() -> ApiError {
    ApiError {
        message: "ScAI 登录已过期，请重新登录。".into(),
        unauthorized: true,
        retry_after: None,
    }
}

async fn renew(api: &Api, site: &str, session: &mut Session) -> Result<(), ApiError> {
    let meta = session.scai.as_ref().ok_or_else(expired)?;
    let (v, cookie) = auth_action(api, site, "refresh", session).await?;
    let next = parse_session(&v, cookie, meta.quota_per_unit)?;
    if next.scai.as_ref() != Some(meta) {
        return Err(expired());
    }
    *session = next;
    Ok(())
}

pub async fn logout(api: &Api, site: &str, session: &Session) {
    let _ = auth_action(api, site, "logout", session).await;
}

pub async fn request(
    api: &Api,
    site: &str,
    path: &str,
    session: &mut Session,
    query: &[(String, String)],
) -> Result<Value, ApiError> {
    let remote_path = match path {
        "/user/profile" => "/api/user/self",
        "/usage" => "/api/log/self",
        _ => return Err("ScAI 不支持该用量接口。".into()),
    };
    let mut params = Vec::new();
    if path == "/usage" {
        params.push(("type", "2"));
        for (key, value) in query {
            match key.as_str() {
                "page" => params.push(("p", value)),
                "page_size" => params.push(("page_size", value)),
                "start_timestamp" => params.push(("start_timestamp", value)),
                "end_timestamp" => params.push(("end_timestamp", value)),
                "model" => params.push(("model_name", value)),
                _ => {}
            }
        }
    }
    let fetch = |session: &Session| {
        let req = api
            .client
            .get(format!("{site}{remote_path}"))
            .query(&params)
            .bearer_auth(&session.access_token)
            .header(
                "New-API-User",
                session.scai.as_ref().expect("ScAI session").user_id,
            );
        send(api, req)
    };
    let meta = session.scai.as_ref().ok_or_else(expired)?.clone();
    if session.expires_at <= Utc::now().timestamp() + 30 {
        renew(api, site, session).await?;
    }
    let (mut v, _) = match fetch(session).await {
        Err(e) if e.unauthorized => {
            renew(api, site, session).await?;
            fetch(session).await?
        }
        result => result?,
    };
    if path == "/user/profile" {
        if v["id"].as_i64() != Some(meta.user_id) {
            return Err(expired());
        }
        return Ok(json!({
            "id": meta.user_id,
            "email": v["username"].as_str().filter(|s| !s.is_empty()).ok_or("ScAI 未返回登录账号。")?,
            "role": if v["role"].as_i64().is_some_and(|n| n >= 10) { "admin" } else { "user" },
            "balance": quota(&v["quota"], meta.quota_per_unit)?,
        }));
    }
    if v["total"].as_u64() == Some(0) && v["items"].is_null() {
        v["items"] = json!([]);
    }
    let items = v["items"]
        .as_array_mut()
        .ok_or("ScAI 消费日志分页格式不兼容。")?;
    for row in items {
        *row = usage_record(row, meta.quota_per_unit)?;
    }
    Ok(v)
}

fn quota(value: &Value, unit: u64) -> Result<String, ApiError> {
    let amount = stats::decimal(value)?;
    // New API's quota_per_unit is the internal quota equivalent of one USD.
    amount
        .checked_div(Decimal::from(unit))
        .map(|n| n.normalize().to_string())
        .ok_or_else(|| "ScAI 额度换算失败。".into())
}

fn usage_record(row: &Value, unit: u64) -> Result<Value, ApiError> {
    let time = row["created_at"]
        .as_i64()
        .and_then(|s| DateTime::from_timestamp(s, 0))
        .ok_or("ScAI 消费记录缺少有效时间。")?;
    let prompt = row["prompt_tokens"]
        .as_u64()
        .ok_or("ScAI 消费记录缺少输入 Token。")?;
    let other: Value = row["other"]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let cache_read = other["cache_tokens"].as_u64();
    let read = cache_read.unwrap_or(0);
    let written = other["cache_creation_tokens"].as_u64().unwrap_or(0);
    let ordinary = if other["claude"].as_bool() == Some(true) {
        prompt
    } else {
        prompt.saturating_sub(read.saturating_add(written))
    };
    Ok(json!({
        "id": row["id"],
        "created_at": time.to_rfc3339_opts(SecondsFormat::Secs, true),
        "model": row["model_name"],
        "api_key_id": row["token_id"],
        "api_key": { "name": row["token_name"] },
        "actual_cost": quota(&row["quota"], unit)?,
        "input_tokens": ordinary,
        "output_tokens": row["completion_tokens"],
        "cache_read_tokens": read,
        "cache_unavailable": cache_read.is_none() && prompt > 0,
        "cache_creation_tokens": written,
        "duration_ms": row["use_time"].as_f64().map(|s| s * 1000.0),
        "stream": row["is_stream"],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Totals;

    #[test]
    fn missing_scai_cache_data_does_not_report_a_zero_hit_rate() {
        let raw = json!({
            "id": 1, "created_at": 1770000000_i64, "token_id": 2, "quota": 5,
            "prompt_tokens": 100, "completion_tokens": 20, "other": "{}",
        });
        let record = stats::record(&usage_record(&raw, 500000).unwrap()).unwrap();
        let mut totals = Totals::zero();
        totals.add(&record.totals);
        assert_eq!(totals.requests, 1);
        assert_eq!(totals.total_tokens, 120);
        assert!(totals.cache_unavailable);
        assert_eq!(totals.cache_rate, None);
    }
}
