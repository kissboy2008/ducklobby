use reqwest::blocking::Client;
use reqwest::Method;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

pub const APP_VERSION: &str = "0.9.2";
pub const DEFAULT_SERVER: &str = "https://lianji.icloud325.cn:18443";

#[derive(Clone, Debug)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl ApiError {
    pub fn network(e: impl std::fmt::Display) -> Self {
        Self {
            status: 0,
            code: "NETWORK".into(),
            message: format!("连接服务器失败：{e}"),
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub nickname: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AuthData {
    pub token: String,
    pub user: User,
}

#[derive(Clone, Debug, Deserialize)]
pub struct MeData {
    pub user: User,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameInfo {
    pub serial: String,
    pub name: String,
    pub file: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientRelease {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameRelease {
    pub serial: String,
    pub name: String,
    pub file: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DownloadManifest {
    pub schema: i64,
    #[serde(default)]
    pub generated_at: String,
    pub client: ClientRelease,
    #[serde(default)]
    pub games: Vec<GameRelease>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: i64,
    pub scope: String,
    pub sender_id: i64,
    pub sender: String,
    pub text: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemberView {
    pub user_id: i64,
    pub username: String,
    pub nickname: String,
    pub game_name: String,
    pub role: String,
    pub slot: i64,
    pub ready: bool,
    pub online: bool,
    pub is_self: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LaunchInfo {
    pub netplay_role: i64,
    pub game_serial: String,
    pub game_file: String,
    pub address: String,
    pub host_address: String,
    pub player_name: String,
    pub password: String,
    pub delay: i64,
    pub max_players: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomSummary {
    pub code: String,
    pub name: String,
    pub game_serial: String,
    pub game_name: String,
    #[serde(default)]
    pub rom_file: String,
    pub host_name: String,
    pub players: i64,
    pub max_players: i64,
    pub spectators: i64,
    pub input_delay: i64,
    pub mode: String,
    pub state: String,
    pub has_password: bool,
    #[serde(default)]
    pub host_address: String,
    #[serde(default)]
    pub transfer_port: i64,
    pub created_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RoomView {
    #[serde(flatten)]
    pub summary: RoomSummary,
    #[serde(default)]
    pub members: Vec<MemberView>,
    #[serde(default)]
    pub chat: Vec<ChatMessage>,
    #[serde(default)]
    pub launch: Option<LaunchInfo>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LobbyState {
    #[serde(rename = "type")]
    pub kind: String,
    pub version: String,
    pub online: i64,
    #[serde(default)]
    pub rooms: Vec<RoomSummary>,
    #[serde(default)]
    pub hall_chat: Vec<ChatMessage>,
    #[serde(default)]
    pub room: Option<RoomView>,
    #[serde(default)]
    pub games: Vec<GameInfo>,
    pub server_time: String,
}

/// Accepts a domain, IPv4 or URL with an optional port. Bare addresses get
/// https:// and the project's public port 18443. Explicit scheme/port is kept.
pub fn normalize_server(input: &str) -> String {
    let mut s = input.trim().trim_end_matches('/').to_string();
    if s.is_empty() {
        return DEFAULT_SERVER.to_string();
    }
    let had_scheme = s.starts_with("http://") || s.starts_with("https://");
    if !had_scheme {
        s = format!("https://{s}");
    }
    let after_scheme = s.split_once("://").map(|(_, r)| r).unwrap_or(&s);
    let hostport = after_scheme.split('/').next().unwrap_or(after_scheme);
    let has_port = if hostport.starts_with('[') {
        hostport.contains("]:")
    } else {
        hostport.matches(':').count() == 1
    };
    if !has_port && s.starts_with("https://") {
        s.push_str(":18443");
    }
    s
}

pub fn build_client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(6))
        .connect_timeout(Duration::from_secs(4))
        .user_agent(format!("DuckLobby/{APP_VERSION} (Windows)"))
        .build()
        .unwrap_or_else(|_| Client::new())
}

fn parse_api_error(status: u16, body: &str) -> ApiError {
    #[derive(Deserialize)]
    struct ErrInner {
        code: String,
        message: String,
    }
    #[derive(Deserialize)]
    struct ErrWrap {
        error: ErrInner,
    }
    if let Ok(e) = serde_json::from_str::<ErrWrap>(body) {
        return ApiError {
            status,
            code: e.error.code,
            message: e.error.message,
        };
    }
    ApiError {
        status,
        code: "HTTP_ERROR".into(),
        message: format!("服务器返回异常状态 HTTP {status}"),
    }
}

pub fn call<T: DeserializeOwned>(
    client: &Client,
    method: &str,
    base: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Result<T, ApiError> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let method = Method::from_bytes(method.as_bytes()).map_err(ApiError::network)?;
    let mut req = client.request(method, &url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().map_err(ApiError::network)?;
    let status = resp.status().as_u16();
    let text = resp.text().map_err(ApiError::network)?;
    if !(200..300).contains(&status) {
        return Err(parse_api_error(status, &text));
    }
    serde_json::from_str::<T>(&text).map_err(|e| ApiError {
        status,
        code: "BAD_RESPONSE".into(),
        message: format!("服务器返回数据无法解析：{e}"),
    })
}

pub fn spawn_lobby_call(
    method: &'static str,
    base: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
    tx: std::sync::mpsc::Sender<crate::NetEvent>,
) {
    let base = base.to_string();
    let token = token.to_string();
    let path = path.to_string();
    std::thread::spawn(move || {
        let client = build_client();
        let res = call::<LobbyState>(&client, method, &base, &path, Some(&token), body);
    let _ = tx.send(crate::NetEvent::State(res, None));
    });
}

pub fn revoke_session_async(base: String, token: String) {
    std::thread::spawn(move || {
        let client = build_client();
        let url = format!("{}{}", base.trim_end_matches('/'), "/api/v1/auth/logout");
        let _ = client.post(url).bearer_auth(token).send();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_forms_are_accepted() {
        assert_eq!(normalize_server("lianji.icloud325.cn"), "https://lianji.icloud325.cn:18443");
        assert_eq!(normalize_server("203.0.113.10"), "https://203.0.113.10:18443");
        assert_eq!(normalize_server("https://lianji.icloud325.cn:18443/"), "https://lianji.icloud325.cn:18443");
        assert_eq!(normalize_server("http://127.0.0.1:18080"), "http://127.0.0.1:18080");
        assert_eq!(normalize_server("https://example.com"), "https://example.com:18443");
        assert_eq!(normalize_server("https://example.com:9443"), "https://example.com:9443");
        assert_eq!(normalize_server("   "), DEFAULT_SERVER);
    }
}
