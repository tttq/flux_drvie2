//! 115 开放平台扫码授权（OAuth 2.0 Device Authorization Grant + PKCE）。
//!
//! 只负责换取 `access_token` / `refresh_token`，文件读写仍由
//! [`crate::storage::pan115::Pan115Provider`] 通过开放平台接口完成。
//! 这样既避免把网页版 Cookie 暴露给服务端，也不依赖易被风控的 webapi。

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::utils::error::StorageError;
use crate::utils::http_client::HttpClient;

const QR_BASE: &str = "https://qrcodeapi.115.com";
const QR_IMAGE_PATH: &str = "/api/1.0/web/1.0/qrcode";

/// 一次扫码会话的 PKCE 参数。
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

pub fn generate_pkce() -> Pkce {
    let mut bytes = [0u8; 64];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let verifier: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let digest = Sha256::digest(verifier.as_bytes());
    let challenge = STANDARD.encode(digest);
    Pkce {
        verifier,
        challenge,
    }
}

fn validate_client_id(client_id: &str) -> Result<(), StorageError> {
    let client_id = client_id.trim();
    if !(4..=32).contains(&client_id.len()) || !client_id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(StorageError::Config(
            "请填写有效的 115 开放平台 AppID（纯数字）".into(),
        ));
    }
    Ok(())
}

fn validate_session(uid: &str, time: i64, sign: &str, verifier: &str) -> Result<(), StorageError> {
    let uid_ok = (16..=128).contains(&uid.len()) && uid.bytes().all(|b| b.is_ascii_alphanumeric());
    let sign_ok = sign.len() == 32 && sign.bytes().all(|b| b.is_ascii_hexdigit());
    let verifier_ok = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !uid_ok || !sign_ok || !verifier_ok || time <= 0 {
        return Err(StorageError::Config(
            "扫码会话参数无效，请重新发起授权".into(),
        ));
    }
    Ok(())
}

fn api_error(payload: &Value) -> Option<String> {
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    let state = payload.get("state");
    let state_failed = match state {
        Some(Value::Bool(value)) => !*value,
        Some(Value::Number(value)) => value.as_i64() == Some(0),
        Some(Value::String(value)) => value == "0" || value == "false",
        _ => false,
    };
    let failed = code != 0 || state_failed;
    if !failed {
        return None;
    }
    Some(
        payload
            .get("message")
            .or_else(|| payload.get("error"))
            .or_else(|| payload.get("errmsg"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or("115 授权接口返回失败")
            .to_string(),
    )
}

async fn read_json(resp: reqwest::Response) -> Result<Value, StorageError> {
    let resp = HttpClient::ensure_success(resp).await?;
    resp.json().await.map_err(StorageError::from)
}

async fn parse_json(resp: reqwest::Response) -> Result<Value, StorageError> {
    let payload = read_json(resp).await?;
    if let Some(message) = api_error(&payload) {
        return Err(StorageError::Auth(message));
    }
    Ok(payload)
}

fn data_of(payload: &Value) -> Result<&Value, StorageError> {
    payload
        .get("data")
        .ok_or_else(|| StorageError::Auth("115 授权接口未返回 data 字段".into()))
}

/// 发起扫码授权，返回二维码图片（data URL）以及轮询所需参数。
pub async fn start(http: &HttpClient, client_id: &str) -> Result<Value, StorageError> {
    validate_client_id(client_id)?;
    let pkce = generate_pkce();
    let client_id = client_id.trim().to_string();
    let challenge = pkce.challenge.clone();
    let resp = http
        .send(|| {
            http.raw()
                .post(format!("{QR_BASE}/open/authDeviceCode"))
                .form(&[
                    ("client_id", client_id.as_str()),
                    ("code_challenge", challenge.as_str()),
                    ("code_challenge_method", "sha256"),
                ])
        })
        .await?;
    let payload = parse_json(resp).await?;
    let data = data_of(&payload)?;
    let uid = data
        .get("uid")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| StorageError::Auth("115 授权接口未返回 uid".into()))?
        .to_string();
    let time = data
        .get("time")
        .and_then(Value::as_i64)
        .ok_or_else(|| StorageError::Auth("115 授权接口未返回 time".into()))?;
    let sign = data
        .get("sign")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| StorageError::Auth("115 授权接口未返回 sign".into()))?
        .to_string();
    let qrcode = data
        .get("qrcode")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();

    // 服务端直接取回二维码 PNG，前端无需再访问第三方域名。
    let image_resp = http
        .send(|| {
            http.raw()
                .get(format!("{QR_BASE}{QR_IMAGE_PATH}"))
                .query(&[("uid", uid.as_str())])
        })
        .await?;
    let image_resp = HttpClient::ensure_success(image_resp).await?;
    let image = image_resp.bytes().await.map_err(StorageError::from)?;
    if image.is_empty() {
        return Err(StorageError::Auth("115 二维码图片为空".into()));
    }
    let image = format!("data:image/png;base64,{}", STANDARD.encode(&image));
    let qrcode_svg = if qrcode.is_empty() {
        None
    } else {
        qrcode::QrCode::new(qrcode.as_bytes()).ok().map(|code| {
            code.render::<qrcode::render::svg::Color>()
                .min_dimensions(220, 220)
                .dark_color(qrcode::render::svg::Color("#111827"))
                .light_color(qrcode::render::svg::Color("#ffffff"))
                .build()
        })
    };

    Ok(json!({
        "uid": uid,
        "time": time,
        "sign": sign,
        "qrcode": qrcode,
        "qrcode_image": image,
        "qrcode_svg": qrcode_svg,
        "code_verifier": pkce.verifier,
        "expires_in": 300,
    }))
}

fn status_of(payload: &Value) -> i64 {
    let value = payload.pointer("/data/status");
    match value {
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            .unwrap_or(0),
        None => 0,
    }
}

/// 轮询扫码状态；确认授权后立即用 PKCE verifier 换取 Token。
pub async fn poll(
    http: &HttpClient,
    uid: &str,
    time: i64,
    sign: &str,
    verifier: &str,
) -> Result<Value, StorageError> {
    validate_session(uid, time, sign, verifier)?;
    let time_text = time.to_string();
    let resp = http
        .send(|| {
            http.raw().get(format!("{QR_BASE}/get/status/")).query(&[
                ("uid", uid),
                ("time", time_text.as_str()),
                ("sign", sign),
            ])
        })
        .await?;
    let payload = read_json(resp).await?;
    let status = status_of(&payload);
    if let Some(message) = api_error(&payload) {
        if status == -1 || status == -2 {
            return Ok(json!({ "status": if status == -1 { "expired" } else { "canceled" } }));
        }
        return Err(StorageError::Auth(message));
    }
    let label = match status {
        -2 => "canceled",
        -1 => "expired",
        1 => "scanned",
        2 => "authorized",
        _ => "waiting",
    };
    if status != 2 {
        return Ok(json!({ "status": label }));
    }

    let resp = http
        .send(|| {
            http.raw()
                .post(format!("{QR_BASE}/open/deviceCodeToToken"))
                .form(&[("uid", uid), ("code_verifier", verifier)])
        })
        .await?;
    let payload = parse_json(resp).await?;
    let data = data_of(&payload)?;
    let access_token = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| StorageError::Auth("115 授权成功但未返回 access_token".into()))?;
    let refresh_token = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(json!({
        "status": "authorized",
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_in": data.get("expires_in").cloned().unwrap_or(Value::Null),
    }))
}

/// 网页 OAuth 授权码换 Token。官方授权页支持扫码/短信/账号密码，
/// 回调页只把一次性 code 交给服务端，PKCE verifier 不经过浏览器。
pub async fn exchange_code(
    http: &HttpClient,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Value, StorageError> {
    validate_client_id(client_id)?;
    let verifier_ok = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !verifier_ok {
        return Err(StorageError::Config(
            "115 授权会话的 PKCE verifier 无效，请重新发起授权".into(),
        ));
    }
    if code.trim().is_empty() {
        return Err(StorageError::Auth("115 授权回调缺少 code".into()));
    }
    let resp = http
        .send(|| {
            http.raw()
                .post(format!("{QR_BASE}/open/authCodeToToken"))
                .form(&[
                    ("client_id", client_id.trim()),
                    ("code", code.trim()),
                    ("code_verifier", verifier),
                    ("redirect_uri", redirect_uri),
                ])
        })
        .await?;
    let payload = parse_json(resp).await?;
    let data = data_of(&payload)?;
    let access_token = data
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| StorageError::Auth("115 授权成功但未返回 access_token".into()))?;
    let refresh_token = data
        .get("refresh_token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(json!({
        "access_token": access_token,
        "refresh_token": refresh_token,
        "expires_in": data.get("expires_in").cloned().unwrap_or(Value::Null),
        "auth_mode": "web",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_sha256_of_verifier() {
        let pkce = generate_pkce();
        assert_eq!(pkce.verifier.len(), 128);
        assert!(pkce.verifier.bytes().all(|b| b.is_ascii_hexdigit()));
        let digest = Sha256::digest(pkce.verifier.as_bytes());
        assert_eq!(pkce.challenge, STANDARD.encode(digest));
    }

    #[test]
    fn status_mapping_supports_number_and_string() {
        assert_eq!(status_of(&json!({"data": {"status": 2}})), 2);
        assert_eq!(status_of(&json!({"data": {"status": "-1"}})), -1);
        assert_eq!(status_of(&json!({"data": {}})), 0);
    }

    #[test]
    fn api_error_detects_failed_code() {
        assert!(api_error(&json!({"code": 0, "state": 1, "data": {}})).is_none());
        let message = api_error(&json!({"code": 40101017, "message": "老乡验证失败！"}));
        assert_eq!(message.as_deref(), Some("老乡验证失败！"));
    }

    #[test]
    fn session_validation_rejects_bad_input() {
        assert!(validate_session("abc", 1, "deadbeef", "short").is_err());
        assert!(validate_session(
            "950e575564493157751010d25bdae180bfaba9b9",
            1796608818,
            "9a5e0e8e0987312ecb8bcb0eee4fe897",
            &"a".repeat(64)
        )
        .is_ok());
    }
}
