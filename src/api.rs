use crate::auth::UUAuthClient;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Deserialize)]
pub struct JoinData {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub signaling_list: Vec<String>,
    #[serde(default)]
    pub ws_connect_timeout_ms: i32,
}

fn english_message(msg: &str) -> Option<&'static str> {
    Some(match msg {
        "被控端正在被远控中，无法发起连接" => "This computer is already being controlled from another device",
        _ => return None,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    AuthenticationExpired,
    Api(i32, String),
    InvalidResponse,
    Transport,
    MissingRoom,
    InvalidDevice,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Api(2002, _) => f.write_str(crate::i18n::s(
                "被控端正在被远控中，无法发起连接（错误码 2002）",
                "This computer is already being controlled from another device; disconnect there and try again (error 2002)",
            )),
            Error::Api(code, msg) if !msg.is_empty() && !crate::i18n::english() => write!(f, "{msg} (code {code})"),
            Error::Api(code, msg) if english_message(msg).is_some() => {
                write!(f, "{} (code {code})", english_message(msg).unwrap_or_default())
            }
            Error::Api(code, msg) if !msg.is_empty() => {
                write!(f, "Connection request failed (error {code}): {msg}")
            }
            Error::AuthenticationExpired => f.write_str(crate::i18n::s(
                "登录已过期，请重新运行 `uu_port_mapping login`",
                "Sign-in expired, please run `uu_port_mapping login` again",
            )),
            Error::Transport => f.write_str(crate::i18n::s("网络连接失败", "Network connection failed")),
            Error::InvalidResponse => f.write_str(crate::i18n::s("服务器响应格式无效", "Invalid server response")),
            Error::MissingRoom => f.write_str(crate::i18n::s(
                "服务器未返回可用的房间或信令信息",
                "The server returned no usable room or signaling info",
            )),
            Error::InvalidDevice => f.write_str(crate::i18n::s("无效的设备 ID", "Invalid device ID")),
            Error::Api(code, _) => f.write_str(&crate::tr!(
                "连接请求失败（错误码 {code}）",
                "Connection request failed (error {code})"
            )),
        }
    }
}

fn path_segment(device: &str) -> Result<String, Error> {
    if device.is_empty() || device == "." || device == ".." {
        return Err(Error::InvalidDevice);
    }
    Ok(device
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect())
}

pub fn parse_join(status: u16, value: Value) -> Result<JoinData, Error> {
    let code = value
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok())
        .ok_or(Error::InvalidResponse)?;
    let msg = value
        .get("msg")
        .and_then(Value::as_str)
        .ok_or(Error::InvalidResponse)?
        .chars()
        .take(120)
        .collect::<String>();
    if code == 1120 {
        return Err(Error::AuthenticationExpired);
    }
    let code = if code == 0 && status != 200 { i32::from(status) } else { code };
    if code != 0 {
        return Err(Error::Api(code, msg));
    }
    let data = match value.get("data") {
        Some(Value::Object(o)) => {
            Some(serde_json::from_value::<JoinData>(Value::Object(o.clone())).map_err(|_| Error::InvalidResponse)?)
        }
        _ => None,
    };
    data.ok_or(Error::MissingRoom)
}

pub fn retry_delay(error: &Error, retries: usize, enabled: bool) -> Option<Duration> {
    match error {
        Error::Api(code, _) if enabled && retries < 5 && ![-1, 2002, 2006, 2007, 4042].contains(code) => {
            Some(Duration::from_millis(3000))
        }
        _ => None,
    }
}

pub struct Api {
    signer: UUAuthClient,
    http: reqwest::Client,
    base: String,
}

impl Api {
    pub fn new(signer: UUAuthClient, base: &str) -> Self {
        Self {
            signer,
            base: base.trim_end_matches('/').into(),
            http: crate::auth::http_client_builder()
                .timeout(Duration::from_secs(12))
                .build()
                .unwrap(),
        }
    }

    async fn request(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<(u16, Value), Error> {
        let text = body.map(|v| v.to_string()).unwrap_or_default();
        let response = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .headers(self.signer.build_headers(method.as_str(), path, &text))
            .body(text)
            .send()
            .await
            .map_err(|_| Error::Transport)?;
        let status = response.status().as_u16();
        Ok((status, response.json().await.map_err(|_| Error::InvalidResponse)?))
    }

    pub async fn join(&self, device: &str, force_join: bool, retry: bool) -> Result<JoinData, Error> {
        let path = format!("/api/v1/room/join/by_device/{}", path_segment(device)?);
        let mut retries = 0;
        loop {
            let result = match self
                .request(reqwest::Method::POST, &path, Some(json!({ "force_join": force_join })))
                .await
            {
                Ok((status, body)) => {
                    let shape = crate::protocol::json_shape(&body, 3);
                    let parsed = parse_join(status, body);
                    if parsed.is_err() {
                        log::warn!("Join response: status={status} shape={shape}");
                    }
                    parsed
                }
                Err(e) => Err(e),
            };
            match result {
                Ok(data) => {
                    if data.token.is_empty() || data.signaling_list.is_empty() {
                        return Err(Error::MissingRoom);
                    }
                    return Ok(data);
                }
                Err(error) => match retry_delay(&error, retries, retry) {
                    Some(delay) => {
                        tokio::time::sleep(delay).await;
                        retries += 1;
                    }
                    None => return Err(error),
                },
            }
        }
    }

    pub async fn device_list(&self) -> Result<Value, Error> {
        let (status, body) = self.request(reqwest::Method::GET, "/api/v1/device/list", None).await?;
        if body.get("code").and_then(Value::as_i64) == Some(1120) {
            return Err(Error::AuthenticationExpired);
        }
        if status != 200 || body.get("code").and_then(Value::as_i64) != Some(0) {
            return Err(Error::InvalidResponse);
        }
        body.get("data").cloned().ok_or(Error::InvalidResponse)
    }
}
