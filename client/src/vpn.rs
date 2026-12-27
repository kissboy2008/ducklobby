//! EasyTier lifecycle automation for the v0.2 Windows launcher.
//!
//! The launcher ships (or discovers) EasyTier 2.4.5 next to itself. When the
//! player enters a lobby room we start one hidden easytier-core child against
//! the project's self-hosted relay, poll its RPC portal for the DHCP virtual
//! IPv4, expose it to the UI, and terminate the child when the room is left.

use std::fs;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const NETWORK_NAME: &str = "lianji-v02";
const NETWORK_SECRET: &str = "ed9076ed8fa93e83d9d9c35be4faca76";
const RELAY_ENDPOINT: &str = "udp://lianji.icloud325.cn:18443";
const RPC_PORTAL: &str = "127.0.0.1:15999";
const WIN_CREATE_NO_WINDOW: u32 = 0x0800_0000;
const VIRTUAL_SUBNET_PREFIX: &str = "10.126.0.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VpnPhase {
    Idle,
    Starting,
    Ready,
    Error,
}

#[derive(Clone, Debug)]
pub struct VpnStatus {
    pub phase: VpnPhase,
    pub ip: Option<String>,
    pub message: String,
}

impl VpnStatus {
    fn idle() -> Self {
        Self { phase: VpnPhase::Idle, ip: None, message: "虚拟局域网未启动".into() }
    }
}

pub struct VpnManager {
    child: Option<Child>,
    room_code: Option<String>,
    mode: Option<String>,
    status: VpnStatus,
    started_at: Option<Instant>,
    last_poll: Option<Instant>,
}

impl Default for VpnManager {
    fn default() -> Self {
        Self {
            child: None,
            room_code: None,
            mode: None,
            status: VpnStatus::idle(),
            started_at: None,
            last_poll: None,
        }
    }
}

impl Drop for VpnManager {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Locate the bundled EasyTier runtime. Order: next to 启动大厅.exe, then the
/// DuckStation package's existing easytier folder (the one used by the .bat).
pub fn locate_runtime(exe_dir: &Path, duckstation_dir: &Path) -> Option<PathBuf> {
    let mut candidates = vec![exe_dir.join("easytier")];
    if let Some(parent) = exe_dir.parent() {
        candidates.push(parent.join("easytier"));
    }
    if !duckstation_dir.as_os_str().is_empty() {
        candidates.push(duckstation_dir.join("easytier"));
    }
    candidates.into_iter().find(|dir| {
        dir.join("easytier-core.exe").is_file()
            && dir.join("easytier-cli.exe").is_file()
            && dir.join("wintun.dll").is_file()
    })
}

fn sanitize_hostname(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        }
        if out.len() >= 24 {
            break;
        }
    }
    if out.is_empty() {
        "DuckLobbyPlayer".into()
    } else {
        out
    }
}

fn client_config(mode: &str, hostname: &str) -> String {
    // relay mode disables peer-to-peer so all game datagrams are forwarded by
    // the relay. p2p mode still bootstraps through the relay and punches a
    // direct path when the NATs allow it.
    let disable_p2p = if mode == "relay" { "true" } else { "false" };
    format!(
        r#"instance_name = "ducklobby-v02"
hostname = "{hostname}"
dhcp = true
listeners = [
    "udp://0.0.0.0:25668",
]
rpc_portal = "{RPC_PORTAL}"
tcp_whitelist = []
udp_whitelist = []

[network_identity]
network_name = "{NETWORK_NAME}"
network_secret = "{NETWORK_SECRET}"

[[peer]]
uri = "{RELAY_ENDPOINT}"

[flags]
disable_p2p = {disable_p2p}
enable_ipv6 = false
private_mode = true
"#
    )
}

fn parse_virtual_ip(node_json: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(node_json).ok()?;
    // easytier-cli -o json node returns a single object on 2.4.5; tolerate a
    // one-element array for forward compatibility.
    let obj = if let Some(arr) = value.as_array() { arr.first()?.clone() } else { value };
    let raw = obj.get("ipv4_addr")?.as_str()?.trim();
    let ip = raw.split('/').next().unwrap_or("").trim();
    if ip.starts_with(VIRTUAL_SUBNET_PREFIX) && ip != "10.126.0.1" {
        Some(ip.to_string())
    } else {
        None
    }
}

impl VpnManager {
    pub fn status(&self) -> VpnStatus {
        self.status.clone()
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.room_code = None;
        self.mode = None;
        self.started_at = None;
        self.last_poll = None;
        self.status = VpnStatus::idle();
    }

    fn spawn_core(&mut self, runtime: &Path, base_dir: &Path, mode: &str, hostname: &str) -> Result<(), String> {
        let vpn_dir = base_dir.join("vpn");
        fs::create_dir_all(&vpn_dir).map_err(|e| format!("创建 VPN 配置目录失败：{e}"))?;
        let config_path = vpn_dir.join("client.toml");
        let mut f = fs::File::create(&config_path).map_err(|e| format!("写入 VPN 配置失败：{e}"))?;
        f.write_all(client_config(mode, &sanitize_hostname(hostname)).as_bytes())
            .map_err(|e| format!("写入 VPN 配置失败：{e}"))?;
        drop(f);
        let core = runtime.join("easytier-core.exe");
        let log_path = vpn_dir.join("core.log");
        let log_out = fs::File::create(&log_path).map_err(|e| format!("创建 EasyTier 日志失败：{e}"))?;
        let log_err = log_out.try_clone().map_err(|e| format!("创建 EasyTier 日志失败：{e}"))?;
        let child = Command::new(&core)
            .arg("-c")
            .arg(&config_path)
            .arg("--console-log-level")
            .arg("debug")
            .arg("--file-log-level")
            .arg("debug")
            .arg("--file-log-dir")
            .arg(&vpn_dir)
            .current_dir(runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_out))
            .stderr(Stdio::from(log_err))
            .creation_flags(WIN_CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("启动 EasyTier 失败：{e}"))?;
        self.child = Some(child);
        self.started_at = Some(Instant::now());
        self.last_poll = None;
        Ok(())
    }

    fn query_ip(&self, runtime: &Path) -> Option<String> {
        let cli = runtime.join("easytier-cli.exe");
        let output = Command::new(&cli)
            .args(["-p", RPC_PORTAL, "-o", "json", "node"])
            .creation_flags(WIN_CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_virtual_ip(&String::from_utf8_lossy(&output.stdout))
    }

    /// Advance state. `desired` is Some((room_code, mode)) while the local
    /// account is in a room. Called from the UI loop.
    pub fn tick(
        &mut self,
        runtime: Option<&Path>,
        base_dir: &Path,
        desired: Option<(&str, &str)>,
        elevated: bool,
        hostname: &str,
    ) -> VpnStatus {
        let Some((room, mode)) = desired else {
            if self.child.is_some() || self.status.phase != VpnPhase::Idle {
                self.stop();
            }
            return self.status.clone();
        };
        if !elevated {
            self.stop();
            self.status = VpnStatus { phase: VpnPhase::Error, ip: None, message: "虚拟局域网需要管理员权限，正在申请或请右键以管理员身份运行".into() };
            return self.status.clone();
        }
        let Some(runtime) = runtime else {
            self.stop();
            self.status = VpnStatus { phase: VpnPhase::Error, ip: None, message: "未找到 EasyTier 运行组件（easytier-core.exe / easytier-cli.exe / wintun.dll）".into() };
            return self.status.clone();
        };
        let same = self.child.is_some() && self.room_code.as_deref() == Some(room) && self.mode.as_deref() == Some(mode);
        if !same {
            self.stop();
            self.room_code = Some(room.to_string());
            self.mode = Some(mode.to_string());
            match self.spawn_core(runtime, base_dir, mode, hostname) {
                Ok(()) => {
                    self.status = VpnStatus { phase: VpnPhase::Starting, ip: None, message: "正在启动虚拟局域网…".into() };
                }
                Err(e) => {
                    self.status = VpnStatus { phase: VpnPhase::Error, ip: None, message: e };
                    return self.status.clone();
                }
            }
        }
        if let Some(child) = &mut self.child {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    self.child = None;
                    self.status = VpnStatus {
                        phase: VpnPhase::Error,
                        ip: None,
                        message: format!("EasyTier 进程提前退出（{exit}）。请确认已允许管理员权限，且 15999/25668 端口空闲"),
                    };
                    return self.status.clone();
                }
                Ok(None) => {}
                Err(e) => {
                    self.status = VpnStatus { phase: VpnPhase::Error, ip: None, message: format!("检查 EasyTier 状态失败：{e}") };
                    return self.status.clone();
                }
            }
        }
        let should_poll = self.last_poll.map(|t| t.elapsed() >= Duration::from_millis(700)).unwrap_or(true);
        if should_poll && self.status.phase != VpnPhase::Ready {
            self.last_poll = Some(Instant::now());
            if let Some(ip) = self.query_ip(runtime) {
                self.status = VpnStatus { phase: VpnPhase::Ready, ip: Some(ip.clone()), message: format!("虚拟局域网已就绪 · 本机虚拟 IP {ip}") };
            } else if self.started_at.map(|t| t.elapsed() > Duration::from_secs(20)).unwrap_or(false) {
                self.status = VpnStatus {
                    phase: VpnPhase::Error,
                    ip: None,
                    message: "连接虚拟局域网超时：未能从中继 lianji.icloud325.cn:18443 取得虚拟 IP".into(),
                };
            }
        }
        self.status.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_easytier_node_json() {
        let sample = r#"{"peer_id":1763934132,"ipv4_addr":"10.126.0.2/24","proxy_cidrs":[],"hostname":"DuckLobbyTest"}"#;
        assert_eq!(parse_virtual_ip(sample).as_deref(), Some("10.126.0.2"));
    }

    #[test]
    fn rejects_blank_or_relay_or_physical_addresses() {
        assert_eq!(parse_virtual_ip(r#"{"ipv4_addr":""}"#), None);
        assert_eq!(parse_virtual_ip(r#"{"ipv4_addr":"10.126.0.1/24"}"#), None);
        assert_eq!(parse_virtual_ip(r#"{"ipv4_addr":"192.168.1.8/24"}"#), None);
        assert_eq!(parse_virtual_ip("not json"), None);
    }

    #[test]
    fn config_has_mode_and_identity() {
        let p2p = client_config("p2p", "HostA");
        assert!(p2p.contains("disable_p2p = false"));
        assert!(p2p.contains("udp://lianji.icloud325.cn:18443"));
        assert!(p2p.contains("network_name = \"lianji-v02\""));
        assert!(p2p.contains("rpc_portal = \"127.0.0.1:15999\""));
        let relay = client_config("relay", "HostA");
        assert!(relay.contains("disable_p2p = true"));
    }

    #[test]
    fn hostname_is_ascii_safe() {
        assert_eq!(sanitize_hostname("验收 房主 A!"), "A");
        assert_eq!(sanitize_hostname("玩家"), "DuckLobbyPlayer");
        assert_eq!(sanitize_hostname("DuckLobby_User-01"), "DuckLobby_User-01");
    }
}
