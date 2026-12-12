//! ChatGPT subscription (Codex backend) provider support.

use crate::chatgpt_instructions::DEFAULT_INSTRUCTIONS;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;
use zeroize::Zeroizing;

pub const DEFAULT_API_BASE: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_OAUTH_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
pub const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const DEFAULT_ORIGINATOR: &str = "codex_cli_rs";
pub const DEFAULT_USER_AGENT: &str = "codex_cli_rs/0.0.0 (Unknown 0; unknown) unknown";
const EXPIRY_SKEW_SECONDS: i64 = 60;

#[derive(Debug, Clone)]
pub struct Auth {
    pub access_token: Zeroizing<String>,
    pub refresh_token: Option<Zeroizing<String>>,
    pub account_id: Option<String>,
    pub expires_at: Option<i64>,
}

fn optional_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub fn load_auth(path: &Path) -> Result<Auth, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read chatgpt auth file: {error}"))?;
    let data: Value = serde_json::from_str(&text)
        .map_err(|error| format!("invalid chatgpt auth file: {error}"))?;
    let tokens = data.get("tokens").unwrap_or(&data);
    let access_token = optional_string(tokens.get("access_token"))
        .ok_or_else(|| "chatgpt auth file has no access_token".to_string())?;
    Ok(Auth {
        access_token: Zeroizing::new(access_token),
        refresh_token: optional_string(tokens.get("refresh_token")).map(Zeroizing::new),
        account_id: optional_string(tokens.get("account_id"))
            .or_else(|| optional_string(data.get("account_id"))),
        expires_at: data
            .get("expires_at")
            .and_then(Value::as_i64)
            .or_else(|| tokens.get("expires_at").and_then(Value::as_i64)),
    })
}

pub fn is_expired(auth: &Auth) -> bool {
    match auth.expires_at {
        Some(expires_at) => now_secs() >= expires_at - EXPIRY_SKEW_SECONDS,
        None => false,
    }
}

pub async fn refresh(client: &reqwest::Client, auth: &Auth) -> Result<Auth, String> {
    let refresh_token = auth
        .refresh_token
        .as_ref()
        .ok_or_else(|| "chatgpt auth has no refresh_token".to_string())?;
    let url = std::env::var("CHATGPT_OAUTH_TOKEN_URL")
        .unwrap_or_else(|_| DEFAULT_OAUTH_TOKEN_URL.to_string());
    let response = client
        .post(url)
        .json(&json!({
            "client_id": CLIENT_ID,
            "grant_type": "refresh_token",
            "refresh_token": refresh_token.as_str(),
            "scope": "openid profile email",
        }))
        .send()
        .await
        .map_err(|error| format!("chatgpt token refresh failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "chatgpt token refresh returned {}",
            response.status()
        ));
    }
    let data: Value = response
        .json()
        .await
        .map_err(|error| format!("chatgpt token refresh body invalid: {error}"))?;
    let access_token = optional_string(data.get("access_token"))
        .ok_or_else(|| "chatgpt token refresh returned no access_token".to_string())?;
    if optional_string(data.get("id_token")).is_none() {
        return Err("chatgpt token refresh returned no id_token".to_string());
    }
    let expires_at = data
        .get("expires_in")
        .and_then(Value::as_i64)
        .map(|seconds| now_secs() + seconds);
    Ok(Auth {
        access_token: Zeroizing::new(access_token),
        refresh_token: optional_string(data.get("refresh_token"))
            .map(Zeroizing::new)
            .or_else(|| auth.refresh_token.clone()),
        account_id: auth.account_id.clone(),
        expires_at,
    })
}

pub fn originator() -> String {
    std::env::var("CHATGPT_ORIGINATOR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ORIGINATOR.to_string())
}

pub fn user_agent(originator: &str) -> String {
    if let Ok(override_value) = std::env::var("CHATGPT_USER_AGENT") {
        if !override_value.trim().is_empty() {
            return override_value;
        }
    }
    format!(
        "{originator}/{} ({} 0; {}) unknown",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

pub fn default_headers(
    access_token: &str,
    account_id: Option<&str>,
    session_id: &str,
) -> Vec<(String, String)> {
    let originator = originator();
    let mut headers = vec![
        (
            "authorization".to_string(),
            format!("Bearer {access_token}"),
        ),
        ("content-type".to_string(), "application/json".to_string()),
        ("accept".to_string(), "text/event-stream".to_string()),
        ("originator".to_string(), originator.clone()),
        ("user-agent".to_string(), user_agent(&originator)),
        ("session_id".to_string(), session_id.to_string()),
    ];
    if let Some(account) = account_id {
        headers.push(("ChatGPT-Account-Id".to_string(), account.to_string()));
    }
    headers
}

pub fn new_session_id() -> String {
    let seed = format!(
        "{}-{}-{:?}",
        std::process::id(),
        now_nanos(),
        std::thread::current().id()
    );
    let digest = blake3::hash(seed.as_bytes()).to_hex();
    format!(
        "{}-{}-{}-{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    )
}

const ALLOWED_KEYS: [&str; 11] = [
    "model",
    "input",
    "instructions",
    "stream",
    "store",
    "include",
    "tools",
    "tool_choice",
    "reasoning",
    "previous_response_id",
    "truncation",
];

pub fn transform_request(request: &Value) -> Value {
    let mut object = request.as_object().cloned().unwrap_or_default();
    let base = std::env::var("CHATGPT_DEFAULT_INSTRUCTIONS")
        .unwrap_or_else(|_| DEFAULT_INSTRUCTIONS.to_string());
    let existing = object
        .get("instructions")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let instructions = if existing.is_empty() {
        base.clone()
    } else if base.is_empty() || existing.contains(&base) {
        existing
    } else {
        format!("{base}\n\n{existing}")
    };
    object.insert("instructions".into(), Value::String(instructions));
    object.insert("store".into(), json!(false));
    object.insert("stream".into(), json!(true));
    let mut include: Vec<Value> = object
        .get("include")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !include
        .iter()
        .any(|value| value.as_str() == Some("reasoning.encrypted_content"))
    {
        include.push(json!("reasoning.encrypted_content"));
    }
    object.insert("include".into(), Value::Array(include));
    if let Some(Value::Array(items)) = object.get_mut("input") {
        for item in items.iter_mut() {
            rewrite_item_ids(item);
        }
    }
    let mut out = Map::new();
    for (key, value) in object {
        if ALLOWED_KEYS.contains(&key.as_str()) {
            out.insert(key, value);
        }
    }
    Value::Object(out)
}

fn rewrite_item_ids(item: &mut Value) {
    let Some(object) = item.as_object_mut() else {
        return;
    };
    for field in ["id", "call_id"] {
        let Some(current) = object.get(field).and_then(Value::as_str) else {
            continue;
        };
        if let Some(rewritten) = rewrite_local_id(current) {
            object.insert(field.to_string(), Value::String(rewritten));
        }
    }
}

pub fn rewrite_local_id(value: &str) -> Option<String> {
    let mut parts = value.split('_');
    let hex = parts.next()?;
    let kind = parts.next()?;
    let suffix = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if hex.len() != 32 || !hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
        return None;
    }
    if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_lowercase()) {
        return None;
    }
    if let Some(extra) = suffix {
        if extra.is_empty() || !extra.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    Some(format!("{kind}_{hex}"))
}

pub fn merge_sse(body: &[u8]) -> Option<Value> {
    let text = String::from_utf8_lossy(body);
    let mut items: BTreeMap<u64, Value> = BTreeMap::new();
    let mut completed: Option<Value> = None;
    let mut failed: Option<Value> = None;
    for event in text.split("\n\n") {
        for line in event.lines() {
            let Some(payload) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let payload = payload.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            match value.get("type").and_then(Value::as_str) {
                Some("response.output_item.done") => {
                    if let (Some(index), Some(item)) = (
                        value.get("output_index").and_then(Value::as_u64),
                        value.get("item"),
                    ) {
                        items.insert(index, item.clone());
                    }
                }
                Some("response.completed") => completed = value.get("response").cloned(),
                Some("response.failed") => failed = value.get("response").cloned(),
                Some("error") => {
                    failed = Some(json!({
                        "status": "failed",
                        "error": value.get("error").cloned().unwrap_or(Value::Null),
                    }));
                }
                _ => {}
            }
        }
    }
    if let Some(mut response) = completed {
        let has_output = response
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|array| !array.is_empty());
        if !has_output && !items.is_empty() {
            response["output"] = Value::Array(items.into_values().collect());
        }
        return Some(response);
    }
    failed
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_secs() as i64)
        .unwrap_or(0)
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0)
}
