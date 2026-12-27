mod api;
mod downloads;
mod roms;
mod romtransfer;
mod vpn;

use api::*;
use eframe::egui::{self, Align, Align2, Color32, FontFamily, FontId, Layout, RichText, ScrollArea, Stroke, TextEdit, TextStyle};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

static CONFIG_DIR_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

fn is_process_elevated() -> bool {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation: TOKEN_ELEVATION = zeroed();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut core::ffi::c_void,
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

/// Relaunch this executable elevated via the Windows UAC prompt. The caller
/// exits only after ShellExecuteW reports that the elevated process started.
fn request_elevation() -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败：{e}"))?;
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file: Vec<u16> = exe.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    // ShellExecuteW has no environment parameter. Pass the effective config
    // directory explicitly so an elevated relaunch keeps isolated test config
    // (and any non-default operator config) instead of falling back to APPDATA.
    let params = format!("--config-dir \"{}\"", config_dir().display());
    let params_w: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), file.as_ptr(), params_w.as_ptr(), std::ptr::null(), SW_SHOWNORMAL) };
    if result as isize > 32 {
        Ok(())
    } else {
        Err(format!("管理员授权未完成（ShellExecuteW={}），已取消或系统拒绝", result as isize))
    }
}

// Neon Arcade theme (ui-ux-pro-max: neon purple + rose action on midnight indigo).
const BG: Color32 = Color32::from_rgb(10, 13, 36);
const PANEL: Color32 = Color32::from_rgb(23, 27, 66);
const PANEL_HI: Color32 = Color32::from_rgb(35, 42, 98);
const INPUT_BG: Color32 = Color32::from_rgb(13, 18, 51);
const BORDER: Color32 = Color32::from_rgb(62, 68, 154);
const TEXT: Color32 = Color32::from_rgb(247, 245, 255);
const MUTED: Color32 = Color32::from_rgb(170, 180, 232);
const GOLD: Color32 = Color32::from_rgb(255, 92, 147);
const TEAL: Color32 = Color32::from_rgb(34, 211, 238);
const GREEN: Color32 = Color32::from_rgb(62, 230, 168);
const RED: Color32 = Color32::from_rgb(255, 107, 129);
const ORANGE: Color32 = Color32::from_rgb(255, 178, 74);
const VIOLET: Color32 = Color32::from_rgb(124, 58, 237);
const SURFACE_DARK: Color32 = Color32::from_rgb(15, 19, 52);
const SURFACE_GLOW: Color32 = Color32::from_rgb(30, 26, 80);

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LocalConfig {
    server_url: String,
    username: String,
    #[serde(default)]
    token: Option<String>,
    game_nickname: String,
    room_password: String,
    #[serde(default)]
    duckstation_exe: String,
    #[serde(default)]
    vpn_ready: bool,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER.into(),
            username: String::new(),
            token: None,
            game_nickname: "Player".into(),
            room_password: "wasd".into(),
            duckstation_exe: String::new(),
            vpn_ready: false,
        }
    }
}

fn config_dir() -> PathBuf {
    if let Some(d) = CONFIG_DIR_OVERRIDE.get() {
        return d.clone();
    }
    if let Ok(d) = std::env::var("DUCKLOBBY_CONFIG_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    // Production config lives beside 启动大厅.exe. Copying/moving only the exe
    // therefore lands in a directory without config.json and forces login.
    launcher_dir()
}

fn launcher_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn config_file_path() -> PathBuf {
    config_dir().join("config.json")
}

/// Resolves the saved duckstation.exe. Relative values are anchored at the
/// launcher directory so moving the whole folder (exe + config + duckstation)
/// keeps working. Absolute values support storing DuckStation anywhere.
fn resolve_duckstation_exe(stored: &str) -> Option<PathBuf> {
    resolve_duckstation_exe_at(stored, &launcher_dir())
}

/// canonicalize() returns \\?\C:\... extended-length paths on Windows. Keep
/// the normalized path for filesystem calls but present/store the familiar form.
fn canonical_clean(path: &Path) -> PathBuf {
    let p = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

fn resolve_duckstation_exe_at(stored: &str, launcher_base: &Path) -> Option<PathBuf> {
    let s = stored.trim().trim_matches('"').trim();
    if s.is_empty() {
        return None;
    }
    let raw = PathBuf::from(s);
    let p = if raw.is_relative() { launcher_base.join(raw) } else { raw };
    if p.is_file() && p.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case("duckstation.exe")).unwrap_or(false) {
        Some(canonical_clean(&p))
    } else {
        None
    }
}

/// Store as .\duckstation\duckstation.exe when it is inside the launcher
/// directory (portable); otherwise keep the canonical absolute path.
fn encode_duckstation_exe(path: &Path) -> String {
    encode_duckstation_exe_at(path, &launcher_dir())
}

fn encode_duckstation_exe_at(path: &Path, launcher_base: &Path) -> String {
    let canon = canonical_clean(path);
    let base = canonical_clean(launcher_base);
    if let Ok(rel) = canon.strip_prefix(&base) {
        format!(".\\{}", rel.to_string_lossy().replace('/', "\\"))
    } else {
        canon.to_string_lossy().to_string()
    }
}

fn load_config() -> LocalConfig {
    let path = config_dir().join("config.json");
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<LocalConfig>(&s).ok())
        .map(|mut c| {
            if c.game_nickname.trim().is_empty() {
                c.game_nickname = "Player".into();
            }
            if c.server_url.trim().is_empty() {
                c.server_url = DEFAULT_SERVER.into();
            }
            c
        })
        .unwrap_or_default()
}

fn try_save_config(cfg: &LocalConfig) -> Result<(), String> {
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建配置目录失败：{e}"))?;
    let s = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败：{e}"))?;
    fs::write(dir.join("config.json"), s).map_err(|e| format!("写入配置失败：{e}"))
}

fn save_config(cfg: &LocalConfig) {
    let _ = try_save_config(cfg);
}

/// Native Windows "Open" dialog restricted to an existing executable.
fn pick_duckstation_exe(initial: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = vec![0u16; 32768];
    let initial_path = resolve_duckstation_exe(initial).or_else(|| {
        let s = initial.trim().trim_matches('"');
        if s.is_empty() { None } else { Some(PathBuf::from(s)) }
    });
    if let Some(p) = &initial_path {
        let wide: Vec<u16> = p.as_os_str().encode_wide().take(buf.len() - 1).collect();
        buf[..wide.len()].copy_from_slice(&wide);
    }
    let filter: Vec<u16> = "DuckStation 主程序 (duckstation.exe)\0duckstation.exe\0可执行文件 (*.exe)\0*.exe\0所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择 duckstation.exe（游戏设置）".encode_utf16().chain(std::iter::once(0)).collect();
    let initial_dir_wide: Option<Vec<u16>> = initial_path
        .as_ref()
        .and_then(|p| p.parent())
        .filter(|p| p.is_dir())
        .map(|p| p.as_os_str().encode_wide().chain(std::iter::once(0)).collect());
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title.as_ptr();
    if let Some(dir) = &initial_dir_wide {
        ofn.lpstrInitialDir = dir.as_ptr();
    }
    ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let picked = PathBuf::from(std::ffi::OsString::from_wide(&buf[..end]));
    if picked.is_file() && picked.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case("duckstation.exe")).unwrap_or(false) {
        Some(picked)
    } else {
        None
    }
}

fn auto_detect_duckstation() -> Option<PathBuf> {
    let base = launcher_dir();
    let mut candidates = vec![
        base.join("duckstation").join("duckstation.exe"),
        base.join("duckstation").join("duckstation").join("duckstation.exe"),
    ];
    if let Some(parent) = base.parent() {
        candidates.push(parent.join("duckstation").join("duckstation.exe"));
        candidates.push(parent.join("duckstation").join("duckstation").join("duckstation.exe"));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("duckstation").join("duckstation.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[derive(Debug)]
enum NetEvent {
    Auth(Result<AuthData, ApiError>),
    State(Result<LobbyState, ApiError>, Option<u64>),
    Me(Result<MeData, ApiError>),
    Manifest(Result<DownloadManifest, String>),
    DownloadProgress(downloads::DownloadProgress),
    DownloadDone { kind: String, label: String, result: Result<downloads::DownloadDone, String> },
    RomTransfer(romtransfer::TransferEvent),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Auth,
    Lobby,
}

struct LobbyApp {
    cfg: LocalConfig,
    screen: Screen,
    restoring: bool,
    token: Option<String>,
    user: Option<User>,
    lobby: Option<LobbyState>,
    connected: bool,
    busy: bool,
    error: Option<String>,
    notice: Option<String>,
    tx: Sender<NetEvent>,
    rx: Receiver<NetEvent>,
    generation: Arc<AtomicU64>,
    // auth form
    server_input: String,
    auth_register: bool,
    auth_game_settings: bool,
    auth_password: String,
    auth_confirm: String,
    show_password: bool,
    // lobby form
    selected_room: Option<String>,
    create_name: String,
    create_game_serial: String,
    create_max_players: i64,
    create_delay: i64,
    create_mode: String,
    hall_input: String,
    // join dialog
    join_open: bool,
    join_password: String,
    join_error: Option<String>,
    // room
    room_input: String,
    host_address: String,
    started_local: Option<String>,
    elevated: bool,
    elevation_attempted: bool,
    no_elevate: bool,
    vpn: vpn::VpnManager,
    vpn_status: vpn::VpnStatus,
    vpn_autofill: Option<String>,
    game_child: Option<std::process::Child>,
    pending_leave: Option<String>,
    last_leave_attempt: Option<Instant>,
    return_notice: Option<String>,
    downloads: Option<DownloadManifest>,
    manifest_requested: bool,
    manifest_error: Option<String>,
    download: Option<downloads::DownloadProgress>,
    update_ready: Option<PathBuf>,
    download_notice: Option<String>,
    download_error: Option<String>,
    config_save_error: Option<String>,
    roms: Vec<roms::LocalRom>,
    rom_transfer: Option<romtransfer::TransferProgress>,
    rom_transfer_notice: Option<String>,
    rom_transfer_error: Option<String>,
    rom_transfer_file_active: Option<String>,
    share: Option<romtransfer::ShareHandle>,
    share_key: Option<String>,
    reported_endpoint_key: Option<String>,
    ping_ms: Option<u64>,
}

impl LobbyApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_fonts_and_style(&cc.egui_ctx);
        let mut cfg = load_config();
        let elevated = is_process_elevated();
        let no_elevate = std::env::var("DUCKLOBBY_NO_ELEVATE").map(|v| v == "1").unwrap_or(false);
        let mut elevation_attempted = no_elevate;
        let mut first_run_error: Option<String> = None;
        let mut first_run_notice: Option<String> = None;
        // R-005: on the very first run, request UAC once and let the elevated
        // instance validate the bundled EasyTier/Wintun runtime. The old
        // process exits immediately after the elevated window is created.
        if !elevated && !no_elevate && !cfg.vpn_ready {
            elevation_attempted = true;
            match request_elevation() {
                Ok(()) => std::process::exit(0),
                Err(e) => {
                    elevation_attempted = false;
                    first_run_error = Some(format!("首次运行自动准备虚拟局域网需要管理员授权：{e}。之后进入房间时还会再请求一次。"));
                }
            }
        }
        if elevated && !cfg.vpn_ready {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let ds_dir = resolve_duckstation_exe(&cfg.duckstation_exe).and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default();
                    if vpn::locate_runtime(dir, &ds_dir).is_some() {
                        cfg.vpn_ready = true;
                        save_config(&cfg);
                        first_run_notice = Some("虚拟局域网运行组件已自动准备就绪（EasyTier 2.4.5 / Wintun）".into());
                    }
                }
            }
        }
        let vpn = vpn::VpnManager::default();
        let vpn_status = vpn.status();
        let (tx, rx) = mpsc::channel();
        let resolved_ds = resolve_duckstation_exe(&cfg.duckstation_exe);
        let path_ready = resolved_ds.is_some();
        let saved_token = cfg.token.clone().filter(|t| !t.is_empty());
        let token = if path_ready { saved_token.clone() } else { None };
        if saved_token.is_some() && !path_ready {
            first_run_error = Some("启动大厅位置或游戏设置已变化，原来的 duckstation.exe 找不到。请重新选择游戏位置并登入一次。".into());
            cfg.token = None;
        }
        let restoring = token.is_some();
        let screen = if restoring { Screen::Lobby } else { Screen::Auth };
        let auth_register = false;
        let auth_game_settings = !path_ready;
        let server_input = cfg.server_url.clone();
        let scanned_roms = resolved_ds.as_ref().and_then(|p| p.parent()).map(roms::scan_roms).unwrap_or_default();
        let initial_rom = scanned_roms
            .iter()
            .find(|r| r.serial.eq_ignore_ascii_case("SLES-00095"))
            .or_else(|| scanned_roms.first())
            .cloned();
        let initial_serial = initial_rom.as_ref().map(|r| r.serial.clone()).unwrap_or_default();
        let app = Self {
            auth_password: String::new(),
            auth_confirm: String::new(),
            show_password: false,
            server_input,
            auth_register,
            auth_game_settings,
            cfg,
            screen,
            restoring,
            token,
            user: None,
            lobby: None,
            connected: false,
            busy: false,
            error: first_run_error,
            notice: first_run_notice,
            tx,
            rx,
            generation: Arc::new(AtomicU64::new(0)),
            selected_room: None,
            create_name: String::new(),
            create_game_serial: initial_serial,
            create_max_players: 2,
            create_delay: 1,
            create_mode: "p2p".into(),
            hall_input: String::new(),
            join_open: false,
            join_password: String::new(),
            join_error: None,
            room_input: String::new(),
            host_address: String::new(),
            started_local: None,
            elevated,
            elevation_attempted,
            no_elevate,
            vpn,
            vpn_status,
            vpn_autofill: None,
            game_child: None,
            pending_leave: None,
            last_leave_attempt: None,
            return_notice: None,
            downloads: None,
            manifest_requested: false,
            manifest_error: None,
            download: None,
            update_ready: None,
            download_notice: None,
            download_error: None,
            config_save_error: None,
            roms: scanned_roms,
            rom_transfer: None,
            rom_transfer_notice: None,
            rom_transfer_error: None,
            rom_transfer_file_active: None,
            share: None,
            share_key: None,
            reported_endpoint_key: None,
            ping_ms: None,
        };
        if restoring {
            app.spawn_resume();
        }
        app
    }

    fn spawn_resume(&self) {
        let Some(token) = self.token.clone() else { return };
        let base = self.cfg.server_url.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let client = build_client();
            let res = call::<MeData>(&client, "GET", &base, "/api/v1/auth/me", Some(&token), None);
            let _ = tx.send(NetEvent::Me(res));
        });
    }

    fn start_polling(&self) {
        let Some(token) = self.token.clone() else { return };
        let base = self.cfg.server_url.clone();
        let tx = self.tx.clone();
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let generations = self.generation.clone();
        std::thread::spawn(move || {
            let client = build_client();
            loop {
                if generations.load(Ordering::SeqCst) != gen {
                    return;
                }
                let started = Instant::now();
                let res = call::<LobbyState>(&client, "GET", &base, "/api/v1/lobby", Some(&token), None);
                let rtt_ms = started.elapsed().as_millis() as u64;
                let unauthorized = matches!(&res, Err(e) if e.status == 401);
                let _ = tx.send(NetEvent::State(res, Some(rtt_ms)));
                if unauthorized {
                    return;
                }
                for _ in 0..8 {
                    std::thread::sleep(Duration::from_millis(100));
                    if generations.load(Ordering::SeqCst) != gen {
                        return;
                    }
                }
            }
        });
    }

    fn active_base(&self) -> String {
        self.cfg.server_url.clone()
    }

    fn exe_dir(&self) -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    /// Resolve solely from the user-confirmed duckstation.exe. Empty means not
    /// configured (auth screen / game settings enforces a valid selection).
    fn duckstation_dir(&self) -> PathBuf {
        resolve_duckstation_exe(&self.cfg.duckstation_exe)
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_default()
    }

    /// R-005: if the player entered a room from a non-elevated process, relaunch
    /// through UAC once. The saved token restores the session and the room in
    /// the elevated instance, which then starts EasyTier automatically.
    fn maybe_elevate_for_room(&mut self) {
        let in_room = self.lobby.as_ref().and_then(|s| s.room.as_ref()).is_some();
        if !in_room || self.elevated || self.no_elevate || self.elevation_attempted {
            return;
        }
        self.elevation_attempted = true;
        save_config(&self.cfg);
        match request_elevation() {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                self.vpn_status = vpn::VpnStatus {
                    phase: vpn::VpnPhase::Error,
                    ip: None,
                    message: format!("需要管理员权限才能启动虚拟局域网：{e}。请关闭后右键“以管理员身份运行”。"),
                };
            }
        }
    }

    fn tick_vpn(&mut self) {
        let room = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| {
            (
                r.summary.code.clone(),
                r.summary.mode.clone(),
                r.members.iter().any(|m| m.is_self && m.role == "host"),
            )
        });
        let desired = room.as_ref().map(|(c, m, _)| (c.as_str(), m.as_str()));
        let ds_dir = self.duckstation_dir();
        let runtime = vpn::locate_runtime(&self.exe_dir(), &ds_dir);
        let hostname = self.user.as_ref().map(|u| u.username.as_str()).unwrap_or("DuckLobbyPlayer");
        let st = self.vpn.tick(runtime.as_deref(), &config_dir(), desired, self.elevated, hostname);
        if let Some((_, _, true)) = room {
            match (&st.phase, &st.ip) {
                (vpn::VpnPhase::Ready, Some(ip)) => {
                    self.host_address = ip.clone();
                    self.vpn_autofill = Some(ip.clone());
                }
                _ => {
                    if let Some(old) = self.vpn_autofill.take() {
                        if self.host_address == old {
                            self.host_address.clear();
                        }
                    }
                }
            }
        }
        self.vpn_status = st;
    }

    fn submit_auth(&mut self, register: bool) {
        if self.busy {
            return;
        }
        self.error = None;
        self.notice = None;
        if let Some(exe) = resolve_duckstation_exe(&self.cfg.duckstation_exe) {
            self.cfg.duckstation_exe = encode_duckstation_exe(&exe);
        } else {
            self.auth_game_settings = true;
            self.error = Some("请先在游戏设置选择 duckstation.exe".into());
            return;
        }
        let server = normalize_server(&self.server_input);
        let username = self.cfg.username.trim().to_string();
        let password = self.auth_password.clone();
        if username.is_empty() || password.is_empty() {
            self.error = Some("请填写英文ID和密码".into());
            return;
        }
        if register {
            let valid_id = (3..=20).contains(&username.chars().count())
                && username.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !valid_id {
                self.error = Some("注册ID只能使用 3–20 位英文字母、数字或下划线（英文ID同时作为游戏昵称）".into());
                return;
            }
            if password != self.auth_confirm {
                self.error = Some("两次输入的密码不一致".into());
                return;
            }
            if password.chars().count() < 8 {
                self.error = Some("密码至少需要 8 个字符".into());
                return;
            }
        }
        self.busy = true;
        self.server_input = server.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let client = build_client();
            let (path, body) = if register {
                (
                    "/api/v1/auth/register",
                    json!({"username": username, "password": password}),
                )
            } else {
                ("/api/v1/auth/login", json!({"username": username, "password": password}))
            };
            let res = call::<AuthData>(&client, "POST", &server, path, None, Some(body));
            let _ = tx.send(NetEvent::Auth(res));
        });
    }

    fn lobby_action(&mut self, method: &'static str, path: &str, body: Value) {
        let Some(token) = self.token.clone() else { return };
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        self.notice = None;
        spawn_lobby_call(method, &self.active_base(), path, &token, Some(body), self.tx.clone());
    }

    /// Terminate the DuckStation process this launcher started, if any, and
    /// reap it so no orphan keeps the room's game session alive.
    fn stop_game_process(&mut self) {
        if let Some(mut child) = self.game_child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Manual "return to lobby"/"leave room": close our game process first,
    /// then ask the server to leave/dissolve the room.
    fn return_to_lobby(&mut self) {
        self.stop_game_process();
        self.started_local = None;
        self.pending_leave = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| r.summary.code.clone());
        self.last_leave_attempt = None;
        self.flush_pending_leave();
    }

    /// Send (or retry) the leave request. Used both for manual return and for
    /// automatic return after DuckStation exits on its own.
    fn flush_pending_leave(&mut self) {
        if self.busy {
            return;
        }
        let Some(code) = self.pending_leave.clone() else { return };
        let current = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| r.summary.code.clone());
        if current.as_deref() != Some(code.as_str()) {
            self.pending_leave = None;
            self.last_leave_attempt = None;
            return;
        }
        if let Some(t) = self.last_leave_attempt {
            if t.elapsed() < Duration::from_secs(1) {
                return;
            }
        }
        self.last_leave_attempt = Some(Instant::now());
        self.lobby_action("POST", &format!("/api/v1/rooms/{code}/leave"), json!({}));
    }

    /// Poll the DuckStation child. When the user closes the game window the
    /// game process exits; immediately leave the room so both host and guests
    /// return to the lobby and the backend room stops showing "playing".
    fn tick_game(&mut self) {
        let mut exited = None;
        if let Some(child) = self.game_child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => exited = Some(status),
                Ok(None) => {}
                Err(e) => {
                    self.game_child = None;
                    self.error = Some(format!("监控游戏进程失败：{e}"));
                }
            }
        }
        if let Some(status) = exited {
            self.game_child = None;
            self.started_local = None;
            self.return_notice = Some(format!("游戏已退出（{status}），已自动返回大厅"));
            self.pending_leave = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| r.summary.code.clone());
            self.last_leave_attempt = None;
            self.flush_pending_leave();
        }
    }

    fn request_downloads(&mut self) {
        if self.manifest_requested {
            return;
        }
        self.manifest_requested = true;
        self.manifest_error = None;
        downloads::fetch_manifest(&self.active_base(), self.tx.clone());
    }

    fn selected_rom(&self) -> Option<&roms::LocalRom> {
        self.roms.iter().find(|r| r.file == self.create_game_serial || r.serial == self.create_game_serial)
    }

    fn rescan_roms(&mut self) {
        self.roms = roms::scan_roms(&self.duckstation_dir());
        if !self.roms.iter().any(|r| r.file == self.create_game_serial || r.serial == self.create_game_serial) {
            if let Some(first) = self.roms.iter().find(|r| r.serial.eq_ignore_ascii_case("SLES-00095")).or_else(|| self.roms.first()) {
                self.create_game_serial = first.serial.clone();
            } else {
                self.create_game_serial.clear();
            }
        }
    }

    /// Host side: once the room overlay is ready, bind a read-only ROM server
    /// to our EasyTier IP and publish only its endpoint in room metadata.
    fn tick_rom_share(&mut self) {
        let info = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| {
            let is_host = r.members.iter().any(|m| m.is_self && m.role == "host");
            (r.summary.code.clone(), is_host, if r.summary.rom_file.is_empty() && !r.summary.game_serial.is_empty() {
                format!("{}.chd", r.summary.game_serial)
            } else { r.summary.rom_file.clone() })
        });
        let Some((code, is_host, file)) = info else {
            self.share = None;
            self.share_key = None;
            self.reported_endpoint_key = None;
            return;
        };
        if !is_host {
            self.share = None;
            self.share_key = None;
            self.reported_endpoint_key = None;
            return;
        }
        let vpn_ready = matches!(self.vpn_status.phase, vpn::VpnPhase::Ready);
        let ip: Option<std::net::IpAddr> = self.host_address.trim().parse().ok();
        if !vpn_ready || ip.is_none() || file.is_empty() || !roms::is_safe_rom_name(&file) {
            return;
        }
        let key = format!("{code}|{file}|{}", self.host_address);
        if self.share_key.as_deref() != Some(key.as_str()) {
            let path = self.duckstation_dir().join("roms").join(&file);
            let Ok(meta) = fs::metadata(&path) else {
                self.rom_transfer_error = Some(format!("房主本机找不到待分享 ROM：{}", path.display()));
                return;
            };
            if !meta.is_file() || meta.len() == 0 {
                self.rom_transfer_error = Some(format!("房主 ROM 文件为空或不是普通文件：{}", path.display()));
                return;
            }
            if self.elevated && !self.no_elevate {
                ensure_rom_firewall_rule();
            }
            match romtransfer::start_share(ip.unwrap(), path, file.clone(), meta.len()) {
                Ok(handle) => {
                    self.rom_transfer_notice = Some(format!("房主 ROM 直传服务已开启：{}:{} · {}（{}）", self.host_address, handle.port, file, roms::format_mb(meta.len())));
                    self.share = Some(handle);
                    self.share_key = Some(key);
                    self.reported_endpoint_key = None;
                }
                Err(e) => {
                    self.rom_transfer_error = Some(format!("开启房主 ROM 直传服务失败：{e}"));
                    self.share_key = None;
                }
            }
        }
        if let Some(handle) = &self.share {
            let report_key = format!("{code}|{}|{}", self.host_address, handle.port);
            if self.reported_endpoint_key.as_deref() != Some(report_key.as_str()) {
                if let Some(token) = self.token.clone() {
                    self.reported_endpoint_key = Some(report_key);
                    let path = format!("/api/v1/rooms/{code}/host-endpoint");
                    spawn_lobby_call("POST", &self.active_base(), &path, &token, Some(json!({"host_address": self.host_address, "transfer_port": handle.port})), self.tx.clone());
                }
            }
        }
    }

    fn host_endpoint_for_guest(room: &RoomView) -> Option<(String, u16)> {
        let port = room.summary.transfer_port;
        if (1..=65535).contains(&port) && !room.summary.host_address.is_empty() {
            Some((room.summary.host_address.clone(), port as u16))
        } else {
            None
        }
    }

    fn required_rom_file(room: &RoomView) -> String {
        if !room.summary.rom_file.is_empty() {
            room.summary.rom_file.clone()
        } else {
            format!("{}.chd", room.summary.game_serial)
        }
    }

    fn local_rom_ready(&self, room: &RoomView) -> bool {
        let f = Self::required_rom_file(room);
        roms::is_safe_rom_name(&f) && fs::metadata(self.duckstation_dir().join("roms").join(&f)).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
    }

    fn start_guest_rom_transfer(&mut self, room: &RoomView) {
        if self.rom_transfer.is_some() || self.rom_transfer_file_active.is_some() {
            return;
        }
        let file = Self::required_rom_file(room);
        if !roms::is_safe_rom_name(&file) {
            self.rom_transfer_error = Some(format!("房间 ROM 文件名不合法：{file}"));
            return;
        }
        let Some((host, port)) = Self::host_endpoint_for_guest(room) else {
            self.rom_transfer_error = Some("房主尚未就绪或还未开启 ROM 直传，请等待几秒后重试".into());
            return;
        };
        self.rom_transfer_error = None;
        self.rom_transfer_notice = None;
        self.rom_transfer_file_active = Some(file.clone());
        self.rom_transfer = Some(romtransfer::TransferProgress { file: file.clone(), downloaded: 0, total: 0, speed_bps: 0.0 });
        romtransfer::spawn_download(host, port, file, self.duckstation_dir().join("roms"), self.tx.clone());
    }

    fn start_client_update(&mut self, rel: &ClientRelease) {
        if self.download.is_some() || self.update_ready.is_some() {
            return;
        }
        self.download_notice = None;
        self.download_error = None;
        let update_dir = config_dir().join("update");
        let dest = update_dir.join(format!("ducklobby-{}.exe", rel.version));
        downloads::spawn_download(
            self.active_base(),
            "client".into(),
            format!("启动大厅 v{}", rel.version),
            rel.url.clone(),
            dest,
            rel.size,
            rel.sha256.clone(),
            self.tx.clone(),
        );
    }

    /// Apply a verified launcher update after this process exits. The helper
    /// script is a hidden PowerShell process outside the install folder's lock.
    fn apply_update_and_restart(&mut self, ctx: &egui::Context) {
        use std::os::windows::process::CommandExt;
        let Some(new_exe) = self.update_ready.clone() else { return };
        let Ok(current) = std::env::current_exe() else {
            self.download_error = Some("无法获取当前启动大厅路径".into());
            return;
        };
        let update_dir = config_dir().join("update");
        if let Err(e) = fs::create_dir_all(&update_dir) {
            self.download_error = Some(format!("创建更新脚本目录失败：{e}"));
            return;
        }
        let script_path = update_dir.join("apply_update.ps1");
        let log_path = update_dir.join("apply_update.log");
        let script = [
            "param([int]$OldPid,[string]$NewExe,[string]$Target,[string]$WorkDir,[string]$Log)",
            "$ErrorActionPreference='Stop'",
            "try {",
            "  Wait-Process -Id $OldPid -Timeout 30 -ErrorAction SilentlyContinue",
            "  Start-Sleep -Milliseconds 400",
            "  $done=$false",
            "  for($i=0;$i -lt 60;$i++){",
            "    try { Copy-Item -LiteralPath $NewExe -Destination $Target -Force -ErrorAction Stop; $done=$true; break } catch { Start-Sleep -Milliseconds 300 }",
            "  }",
            "  if(-not $done){ throw 'cannot replace launcher exe (file still locked or permission denied)' }",
            "  Remove-Item -LiteralPath $NewExe -Force -ErrorAction SilentlyContinue",
            "  Start-Process -FilePath $Target -WorkingDirectory $WorkDir",
            "  ('ok '+(Get-Date -Format o)) | Set-Content -LiteralPath $Log -Encoding UTF8",
            "} catch { ('error '+$_.Exception.Message) | Set-Content -LiteralPath $Log -Encoding UTF8 }",
        ].join("\r\n");
        if let Err(e) = fs::write(&script_path, script) {
            self.download_error = Some(format!("写入更新脚本失败：{e}"));
            return;
        }
        let work_dir = current.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."));
        let mut cmd = std::process::Command::new("powershell.exe");
        cmd.arg("-NoProfile").arg("-ExecutionPolicy").arg("Bypass").arg("-WindowStyle").arg("Hidden").arg("-File").arg(&script_path)
            .arg("-OldPid").arg(std::process::id().to_string())
            .arg("-NewExe").arg(&new_exe)
            .arg("-Target").arg(&current)
            .arg("-WorkDir").arg(&work_dir)
            .arg("-Log").arg(&log_path)
            .creation_flags(0x08000000);
        match cmd.spawn() {
            Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Err(e) => self.download_error = Some(format!("启动更新脚本失败：{e}")),
        }
    }

    fn logout(&mut self, message: Option<String>) {
        self.stop_game_process();
        self.pending_leave = None;
        self.last_leave_attempt = None;
        self.return_notice = None;
        self.downloads = None;
        self.manifest_requested = false;
        self.manifest_error = None;
        self.download = None;
        self.update_ready = None;
        self.download_notice = None;
        self.download_error = None;
        self.rom_transfer = None;
        self.rom_transfer_notice = None;
        self.rom_transfer_error = None;
        self.rom_transfer_file_active = None;
        self.share = None;
        self.share_key = None;
        self.reported_endpoint_key = None;
        self.ping_ms = None;
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Some(token) = self.token.take() {
            revoke_session_async(self.active_base(), token);
        }
        self.cfg.token = None;
        if let Err(e) = try_save_config(&self.cfg) {
            self.config_save_error = Some(format!("保存配置失败（{}）：{e}", config_file_path().display()));
        } else {
            self.config_save_error = None;
        }
        self.user = None;
        self.lobby = None;
        self.screen = Screen::Auth;
        self.restoring = false;
        self.connected = false;
        self.busy = false;
        self.auth_password.clear();
        self.auth_confirm.clear();
        self.auth_register = false;
        self.auth_game_settings = resolve_duckstation_exe(&self.cfg.duckstation_exe).is_none();
        self.join_open = false;
        self.selected_room = None;
        self.error = message.or_else(|| self.config_save_error.clone());
        self.notice = None;
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                NetEvent::Auth(Ok(auth)) => {
                    self.busy = false;
                    self.error = None;
                    self.token = Some(auth.token.clone());
                    self.cfg.token = Some(auth.token);
                    self.cfg.server_url = self.server_input.clone();
                    self.cfg.username = auth.user.username.clone();
                    self.cfg.game_nickname = auth.user.username.clone();
                    self.user = Some(auth.user);
                    self.screen = Screen::Lobby;
                    self.restoring = false;
                    self.connected = true;
                    self.auth_password.clear();
                    self.auth_confirm.clear();
                    self.notice = Some("登录成功，已进入大厅".into());
                    if let Err(e) = try_save_config(&self.cfg) {
                        let msg = format!("登录成功，但配置保存失败（{}）：{e}。请检查启动大厅所在目录是否可写。", config_file_path().display());
                        self.config_save_error = Some(msg.clone());
                        self.error = Some(msg);
                    } else {
                        self.config_save_error = None;
                    }
                    self.start_polling();
                    self.request_downloads();
                }
                NetEvent::Auth(Err(e)) => {
                    self.busy = false;
                    self.error = Some(e.message);
                }
                NetEvent::Me(Ok(me)) => {
                    self.cfg.username = me.user.username.clone();
                    self.cfg.game_nickname = me.user.username.clone();
                    save_config(&self.cfg);
                    self.user = Some(me.user);
                    self.restoring = false;
                    self.connected = true;
                    self.start_polling();
                    self.request_downloads();
                }
                NetEvent::Me(Err(e)) => {
                    self.logout(Some(if e.status == 401 {
                        "上次登录已过期，请重新登入".into()
                    } else {
                        e.message
                    }));
                }
                NetEvent::State(Ok(st), rtt_ms) => {
                    self.connected = true;
                    if let Some(ms) = rtt_ms {
                        self.ping_ms = Some(ms);
                    }
                    self.busy = false;
                    self.error = self.config_save_error.clone();
                    let had_room = self.lobby.as_ref().and_then(|s| s.room.as_ref()).is_some();
                    self.lobby = Some(st);
                    let room_now = self.lobby.as_ref().and_then(|s| s.room.as_ref()).map(|r| r.summary.code.clone());
                    if let Some(code) = self.pending_leave.clone() {
                        if room_now.as_deref() != Some(code.as_str()) {
                            self.pending_leave = None;
                            self.last_leave_attempt = None;
                            if had_room {
                                if let Some(msg) = self.return_notice.take() {
                                    self.notice = Some(msg);
                                }
                            }
                        }
                    }
                }
                NetEvent::State(Err(e), rtt_ms) => {
                    self.busy = false;
                    if e.status == 401 {
                        self.logout(Some("登录已失效，请重新登入".into()));
                    } else if e.status == 0 {
                        self.connected = false;
                        self.ping_ms = None;
                    } else {
                        if let Some(ms) = rtt_ms {
                            self.ping_ms = Some(ms);
                        }
                        self.error = Some(e.message);
                    }
                }
                NetEvent::Manifest(Ok(m)) => {
                    self.manifest_error = None;
                    self.downloads = Some(m);
                }
                NetEvent::Manifest(Err(e)) => {
                    self.manifest_error = Some(e);
                }
                NetEvent::DownloadProgress(p) => {
                    self.download = Some(p);
                }
                NetEvent::DownloadDone { kind, label, result } => {
                    self.download = None;
                    match result {
                        Ok(done) => {
                            self.download_error = None;
                            self.download_notice = Some(format!("{label} 下载完成，大小与 SHA-256 校验通过。"));
                            if kind == "client" {
                                self.update_ready = Some(done.path);
                            }
                        }
                        Err(e) => {
                            self.download_error = Some(format!("{label}：{e}"));
                        }
                    }
                }
                NetEvent::RomTransfer(romtransfer::TransferEvent::Progress(p)) => {
                    self.rom_transfer = Some(p);
                    self.rom_transfer_error = None;
                }
                NetEvent::RomTransfer(romtransfer::TransferEvent::Done { file, result }) => {
                    self.rom_transfer = None;
                    self.rom_transfer_file_active = None;
                    match result {
                        Ok(path) => {
                            self.rom_transfer_error = None;
                            self.rom_transfer_notice = Some(format!("{file} 已从房主直传完成，SHA-256 校验通过：{path}"));
                            self.rescan_roms();
                        }
                        Err(e) => {
                            self.rom_transfer_error = Some(format!("{file} 直传失败：{e}"));
                        }
                    }
                }
            }
            ctx.request_repaint();
        }
    }

    fn send_hall_chat(&mut self) {
        let text = self.hall_input.trim().to_string();
        if text.is_empty() || self.busy {
            return;
        }
        self.hall_input.clear();
        self.lobby_action("POST", "/api/v1/chat", json!({"text": text}));
    }

    fn create_room(&mut self) {
        if self.busy {
            return;
        }
        let Some(rom) = self.selected_rom().cloned() else {
            self.error = Some(format!("roms 文件夹里没有可用镜像。请把 .chd/.iso/.img/.pbp 文件放到 {} 后点刷新。", self.duckstation_dir().join("roms").display()));
            return;
        };
        let name = if self.create_name.trim().is_empty() {
            format!("{} 的怀旧房间", self.user.as_ref().map(|u| u.username.as_str()).unwrap_or("Player"))
        } else {
            self.create_name.trim().to_string()
        };
        let game_name = self.user.as_ref().map(|u| u.username.clone()).unwrap_or_default();
        self.cfg.game_nickname = game_name.clone();
        self.create_game_serial = rom.serial.clone();
        save_config(&self.cfg);
        self.lobby_action(
            "POST",
            "/api/v1/rooms",
            json!({
                "name": name,
                "game_serial": rom.serial.clone(),
                "rom_file": rom.file.clone(),
                "rom_title": rom.title.clone(),
                "max_players": self.create_max_players,
                "input_delay": self.create_delay,
                "mode": self.create_mode,
                "password": self.cfg.room_password,
                "game_name": game_name,
            }),
        );
    }

    fn join_room(&mut self, spectate: bool) {
        let Some(code) = self.selected_room.clone() else {
            self.error = Some("请先在房间列表里选择一个房间".into());
            return;
        };
        let game_name = self.user.as_ref().map(|u| u.username.clone()).unwrap_or_default();
        if self.cfg.room_password.chars().count() > 32 {
            self.join_error = Some("房间密码最长 32 个字符".into());
            return;
        }
        self.cfg.game_nickname = game_name.clone();
        save_config(&self.cfg);
        self.join_open = false;
        self.join_error = None;
        self.lobby_action(
            "POST",
            &format!("/api/v1/rooms/{code}/join"),
            json!({"password": self.cfg.room_password, "game_name": game_name, "spectate": spectate}),
        );
    }

    fn render_auth(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG))
            .show(ctx, |_ui| {});
        egui::Area::new(egui::Id::new("auth_card"))
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(PANEL)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(egui::CornerRadius::same(22))
                    .inner_margin(egui::Margin::same(28))
                    .show(ui, |ui| {
                        ui.set_width(480.0);
                        ui.vertical_centered(|ui| {
                            ui.label(RichText::new("PS游戏联机大厅").size(30.0).strong().color(GOLD));
                            ui.add_space(4.0);
                            ui.label(RichText::new("DuckStation 局域网风格对战平台").size(14.0).color(MUTED));
                            ui.label(RichText::new("和朋友一起回到当年的机房").size(12.0).color(MUTED));
                        });
                        ui.add_space(18.0);
                        if self.restoring {
                            ui.vertical_centered(|ui| {
                                ui.spinner();
                                ui.add_space(8.0);
                                ui.label(RichText::new("正在恢复登录…").color(TEXT));
                            });
                        } else {
                            ui.horizontal(|ui| {
                                if ui.selectable_label(!self.auth_register && !self.auth_game_settings, RichText::new("  登入  ").size(16.0).strong()).clicked() {
                                    self.auth_register = false;
                                    self.auth_game_settings = false;
                                    self.error = self.config_save_error.clone();
                                    self.notice = None;
                                }
                                if ui.selectable_label(self.auth_register && !self.auth_game_settings, RichText::new("  注册新账号  ").size(16.0).strong()).clicked() {
                                    self.auth_register = true;
                                    self.auth_game_settings = false;
                                    self.error = self.config_save_error.clone();
                                    self.notice = None;
                                }
                                if ui.selectable_label(self.auth_game_settings, RichText::new("  游戏设置  ").size(16.0).strong()).clicked() {
                                    self.auth_game_settings = true;
                                    self.error = self.config_save_error.clone();
                                    self.notice = None;
                                }
                            });
                            ui.add_space(12.0);
                            if self.auth_game_settings {
                                ui.label(RichText::new("游戏设置 · DuckStation 位置").size(18.0).strong().color(TEXT));
                                ui.add_space(8.0);
                                ui.label(RichText::new("duckstation.exe 完整路径").color(MUTED).size(13.0));
                                let changed = ui
                                    .add(
                                        TextEdit::singleline(&mut self.cfg.duckstation_exe)
                                            .hint_text(r"例如 D:\Games\DuckStation\duckstation.exe")
                                            .desired_width(f32::INFINITY)
                                            .font(TextStyle::Monospace),
                                    )
                                    .changed();
                                if changed {
                                    self.error = None;
                                    self.notice = None;
                                }
                                ui.add_space(6.0);
                                ui.horizontal(|ui| {
                                    let browse = egui::Button::new(RichText::new("浏览选择 duckstation.exe…").size(14.0).strong().color(Color32::WHITE))
                                        .fill(VIOLET)
                                        .min_size(egui::vec2(214.0, 34.0));
                                    if ui.add(browse).clicked() {
                                        let initial = self.cfg.duckstation_exe.clone();
                                        if let Some(p) = pick_duckstation_exe(&initial) {
                                            self.cfg.duckstation_exe = encode_duckstation_exe(&p);
                                            self.error = None;
                                            self.notice = None;
                                        }
                                    }
                                    let detect = egui::Button::new(RichText::new("自动探测旁边目录").size(13.0).color(TEXT))
                                        .fill(Color32::from_rgb(34, 43, 112))
                                        .stroke(Stroke::new(1.0, BORDER))
                                        .min_size(egui::vec2(154.0, 34.0));
                                    if ui.add(detect).clicked() {
                                        if let Some(p) = auto_detect_duckstation() {
                                            self.cfg.duckstation_exe = encode_duckstation_exe(&p);
                                            self.error = None;
                                            self.notice = Some("已找到 duckstation.exe".into());
                                        } else {
                                            self.error = Some("未探测到 duckstation.exe，请手动选择".into());
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                                if let Some(exe) = resolve_duckstation_exe(&self.cfg.duckstation_exe) {
                                    let dir = exe.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                                    let roms_dir = dir.join("roms");
                                    let rom_count = roms::scan_roms(&dir).len();
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(15, 54, 66))
                                        .stroke(Stroke::new(1.2, Color32::from_rgb(38, 165, 160)))
                                        .corner_radius(egui::CornerRadius::same(12))
                                        .inner_margin(egui::Margin::same(12))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.label(RichText::new("● 已找到 duckstation.exe").size(14.0).strong().color(GREEN));
                                            ui.label(RichText::new(format!("主程序  {}", exe.display())).size(11.0).color(TEXT));
                                            ui.label(RichText::new(format!("ROM 目录  {}", roms_dir.display())).size(11.0).color(TEXT));
                                            if rom_count > 0 {
                                                ui.label(RichText::new(format!("已扫描到 {rom_count} 个可用游戏镜像（.chd / .iso / .img / .pbp）")).size(11.5).color(GREEN));
                                            } else {
                                                ui.label(RichText::new("roms 目录暂未发现可用镜像").size(11.5).color(ORANGE));
                                            }
                                        });
                                    ui.add_space(10.0);
                                    let confirm = egui::Button::new(RichText::new("确认游戏位置并返回登入").size(15.0).strong().color(Color32::from_rgb(20, 22, 36)))
                                        .fill(GOLD)
                                        .min_size(egui::vec2(ui.available_width(), 38.0));
                                    if ui.add(confirm).clicked() {
                                        self.cfg.duckstation_exe = encode_duckstation_exe(&exe);
                                        self.auth_game_settings = false;
                                        self.error = self.config_save_error.clone();
                                        self.notice = Some("游戏位置已确认".into());
                                    }
                                } else {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(47, 30, 22))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(180, 116, 48)))
                                        .corner_radius(egui::CornerRadius::same(12))
                                        .inner_margin(egui::Margin::same(12))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.label(RichText::new("● 尚未找到有效的 duckstation.exe").size(14.0).strong().color(ORANGE));
                                        });
                                }
                            } else {
                                ui.label(RichText::new("服务器地址").color(MUTED).size(13.0));
                                ui.add(
                                    TextEdit::singleline(&mut self.server_input)
                                        .hint_text("域名或 IP，例如 lianji.icloud325.cn")
                                        .desired_width(f32::INFINITY)
                                        .font(TextStyle::Monospace),
                                );
                                ui.label(RichText::new("可填域名或 IP；不写端口时默认 18443，本地调试可填 http://127.0.0.1:18080").size(11.0).color(MUTED));
                                ui.add_space(12.0);
                                ui.label(RichText::new("英文ID（登录名，也是大厅/游戏昵称）").color(MUTED).size(13.0));
                                ui.add(
                                    TextEdit::singleline(&mut self.cfg.username)
                                        .hint_text("仅限 3–20 位英文字母、数字或下划线")
                                        .desired_width(f32::INFINITY),
                                );
                                ui.add_space(8.0);
                                ui.label(RichText::new("密码").color(MUTED).size(13.0));
                                ui.add(
                                    TextEdit::singleline(&mut self.auth_password)
                                        .password(!self.show_password)
                                        .hint_text(if self.auth_register { "至少 8 个字符" } else { "输入密码" })
                                        .desired_width(f32::INFINITY),
                                );
                                if self.auth_register {
                                    ui.add_space(8.0);
                                    ui.label(RichText::new("确认密码").color(MUTED).size(13.0));
                                    ui.add(
                                        TextEdit::singleline(&mut self.auth_confirm)
                                            .password(!self.show_password)
                                            .hint_text("再输入一次密码")
                                            .desired_width(f32::INFINITY),
                                    );
                                }
                                ui.checkbox(&mut self.show_password, RichText::new("显示密码").size(12.0).color(MUTED));
                                ui.add_space(6.0);
                                if resolve_duckstation_exe(&self.cfg.duckstation_exe).is_some() {
                                    ui.label(RichText::new("● 游戏位置已设置").size(11.5).color(GREEN));
                                } else {
                                    ui.label(RichText::new("● 游戏位置未设置").size(11.5).color(ORANGE));
                                }
                                ui.add_space(6.0);
                                let label = if self.busy {
                                    "正在连接服务器…"
                                } else if self.auth_register {
                                    "注册并进入大厅"
                                } else {
                                    "登入大厅"
                                };
                                let btn = egui::Button::new(RichText::new(label).size(16.0).strong().color(Color32::from_rgb(20, 22, 28)))
                                    .fill(GOLD)
                                    .min_size(egui::vec2(ui.available_width(), 38.0));
                                if ui.add_enabled(!self.busy, btn).clicked() {
                                    let reg = self.auth_register;
                                    self.submit_auth(reg);
                                }
                            }
                            if !self.restoring {
                                if let Some(err) = &self.error {
                                    ui.add_space(6.0);
                                    ui.colored_label(RED, format!("✖ {err}"));
                                }
                                if let Some(msg) = &self.notice {
                                    ui.add_space(4.0);
                                    ui.colored_label(GREEN, msg);
                                }
                            }
                        }
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn render_top_bar(&mut self, ctx: &egui::Context) {
        let mut do_logout = false;
        egui::TopBottomPanel::top("top_bar")
            .frame(egui::Frame::none().fill(SURFACE_DARK))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, BORDER));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.add_space(18.0);
                    egui::Frame::none()
                        .fill(VIOLET)
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::symmetric(11, 5))
                        .show(ui, |ui| {
                            ui.label(RichText::new("PS").size(19.0).strong().color(Color32::WHITE));
                        });
                    ui.add_space(8.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("游戏联机大厅").size(19.0).strong().color(TEXT));
                        ui.label(RichText::new("PLAY TOGETHER  ·  RETRO NETPLAY").size(9.0).strong().color(TEAL));
                    });
                    ui.add_space(26.0);
                    let (dot, label) = if self.connected { (GREEN, "已连接") } else { (ORANGE, "重连中") };
                    egui::Frame::none()
                        .fill(Color32::from_rgb(19, 26, 70))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(50, 64, 150)))
                        .corner_radius(egui::CornerRadius::same(17))
                        .inner_margin(egui::Margin::symmetric(14, 7))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("服务器状态").size(12.5).color(MUTED));
                                ui.label(RichText::new("●").size(11.0).color(dot));
                                ui.label(RichText::new(label).size(13.0).strong().color(dot));
                                ui.label(RichText::new("│").size(11.0).color(BORDER));
                                let latency = if self.connected {
                                    match self.ping_ms {
                                        Some(ms) => format!("延迟 {ms} ms"),
                                        None => "延迟 -- ms".into(),
                                    }
                                } else {
                                    "延迟 -- ms".into()
                                };
                                ui.label(RichText::new(latency).size(12.5).color(if self.connected { TEAL } else { MUTED }));
                            });
                        });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(16.0);
                        let logout = egui::Button::new(RichText::new("退出登入").size(13.0).color(MUTED))
                            .fill(Color32::from_rgb(28, 32, 82))
                            .stroke(Stroke::new(1.0, BORDER))
                            .min_size(egui::vec2(86.0, 32.0));
                        if ui.add(logout).clicked() {
                            do_logout = true;
                        }
                        if let Some(st) = &self.lobby {
                            ui.add_space(8.0);
                            egui::Frame::none()
                                .fill(Color32::from_rgb(37, 24, 76))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(118, 72, 191)))
                                .corner_radius(egui::CornerRadius::same(16))
                                .inner_margin(egui::Margin::symmetric(12, 6))
                                .show(ui, |ui| {
                                    ui.label(RichText::new(format!("● {} 人在线", st.online)).size(12.5).strong().color(GOLD));
                                });
                        }
                        if let Some(u) = &self.user {
                            ui.add_space(8.0);
                            egui::Frame::none()
                                .fill(Color32::from_rgb(22, 30, 82))
                                .stroke(Stroke::new(1.0, Color32::from_rgb(48, 64, 154)))
                                .corner_radius(egui::CornerRadius::same(16))
                                .inner_margin(egui::Margin::symmetric(12, 6))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new("当前玩家").size(11.0).color(MUTED));
                                        ui.label(RichText::new(&u.username).size(13.0).strong().color(TEXT));
                                    });
                                });
                        }
                    });
                });
                ui.add_space(10.0);
            });
        if do_logout {
            self.logout(None);
        }
    }

    fn render_lobby(&mut self, ctx: &egui::Context, st: &LobbyState) {
        let mut do_refresh = false;
        let mut apply_update = false;

        // ───────────────────────── Bottom 1/3 · public hall chat ─────────────────────────
        let avail_h = ctx.available_rect().height();
        let chat_h = (avail_h * 0.33).clamp(190.0, 380.0);
        egui::TopBottomPanel::bottom("hall_chat_bottom")
            .exact_height(chat_h)
            .resizable(false)
            .frame(egui::Frame::none().fill(SURFACE_DARK))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().line_segment([rect.left_top(), rect.right_top()], Stroke::new(1.0, Color32::from_rgb(76, 64, 190)));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.label(RichText::new("●").size(10.0).color(GOLD));
                    ui.label(RichText::new("大厅公共聊天").size(15.0).strong().color(TEXT));
                    if let Some(msg) = &self.notice {
                        if msg.contains("欢迎") {
                            ui.label(RichText::new(msg).color(GREEN).size(12.0));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(22.0);
                        ui.label(RichText::new("轻松聊天 · 友好开黑").size(11.0).color(MUTED));
                    });
                });
                ui.add_space(4.0);
                let log_h = (ui.available_height() - 50.0).max(56.0);
                let panel_w = ui.available_width();
                let log_w = (panel_w - 44.0).max(320.0);
                let inner_w = (log_w - 24.0).max(280.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    ui.allocate_ui_with_layout(egui::vec2(log_w, log_h), Layout::top_down(Align::LEFT), |ui| {
                        egui::Frame::none()
                            .fill(INPUT_BG)
                            .stroke(Stroke::new(1.0, Color32::from_rgb(50, 58, 140)))
                            .corner_radius(egui::CornerRadius::same(14))
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_min_width(inner_w);
                                ui.set_max_width(inner_w);
                                ScrollArea::vertical()
                                    .id_salt("hall_chat_scroll")
                                    .auto_shrink([false, true])
                                    .max_height((log_h - 24.0).max(32.0))
                                    .min_scrolled_height((log_h - 24.0).max(32.0))
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        ui.set_min_height((log_h - 26.0).max(30.0));
                                        ui.set_min_width((inner_w - 4.0).max(260.0));
                                        if st.hall_chat.is_empty() {
                                            ui.label(RichText::new("还没有人说话，来打个招呼吧。").color(MUTED).size(13.0));
                                        }
                                        for m in &st.hall_chat {
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(RichText::new(format!("[{}]", format_chat_time(&m.created_at))).size(11.5).color(MUTED));
                                                ui.label(RichText::new(&m.sender).color(TEAL).strong());
                                                ui.label(RichText::new("·").color(BORDER));
                                                ui.label(RichText::new(&m.text).color(TEXT));
                                            });
                                        }
                                    });
                            });
                    });
                });
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    ui.add_space(22.0);
                    let w = (ui.available_width() - 112.0).max(200.0);
                    let resp = ui.add(
                        TextEdit::singleline(&mut self.hall_input)
                            .hint_text("对大厅所有人说点什么…（回车发送）")
                            .desired_width(w),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let send_clicked = ui
                        .add_enabled(
                            !self.busy,
                            egui::Button::new(RichText::new("发送").size(13.0).strong().color(Color32::from_rgb(36, 10, 28)))
                                .fill(GOLD)
                                .min_size(egui::vec2(64.0, 32.0)),
                        )
                        .clicked();
                    if send_clicked || enter {
                        self.send_hall_chat();
                        resp.request_focus();
                    }
                });
                ui.add_space(4.0);
            });

        // ───────────────────────── Upper 2/3 · neon arcade control deck ─────────────────────────
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG))
            .show(ctx, |ui| {
                let rect = ui.max_rect();
                ui.painter().circle_filled(rect.right_top() + egui::vec2(-90.0, 40.0), 230.0, Color32::from_rgba_unmultiplied(124, 58, 237, 26));
                ui.painter().circle_filled(rect.left_top() + egui::vec2(80.0, 260.0), 210.0, Color32::from_rgba_unmultiplied(34, 211, 238, 14));
                ui.painter().circle_filled(rect.right_bottom() + egui::vec2(-160.0, -20.0), 180.0, Color32::from_rgba_unmultiplied(255, 92, 147, 14));
                ui.add_space(16.0);
                ui.horizontal_top(|ui| {
                    ui.add_space(20.0);
                    let total_w = (ui.available_width() - 20.0).max(880.0);
                    // Leave a clear breathing gap above the bottom chat panel on
                    // every aspect ratio / DPI. Never force a floor taller than
                    // the space actually available (that caused overlap on short windows).
                    let col_h = (ui.available_height() - 34.0).max(260.0);
                    // Force both bento cards to exactly the same width and height.
                    // Usable width = total_w - symmetric side gutters, split 50/50.
                    let equal_w = ((total_w - 20.0 - 24.0) / 2.0).max(400.0);
                    let left_w = equal_w;
                    let right_w = equal_w;

                    // ── Create-room card ──
                    let mut left_card_h = col_h;
                    ui.allocate_ui_with_layout(egui::vec2(left_w, col_h), Layout::top_down(Align::LEFT), |ui| {
                        let left_frame = egui::Frame::none()
                            .fill(SURFACE_GLOW)
                            .stroke(Stroke::new(1.3, Color32::from_rgb(116, 83, 232)))
                            .corner_radius(egui::CornerRadius::same(18))
                            .inner_margin(egui::Margin::same(18))
                            .show(ui, |ui| {
                                ui.set_width((left_w - 36.0).max(400.0));
                                ui.set_min_height((col_h - 36.0).max(216.0));
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new("创建房间").size(24.0).strong().color(TEXT));
                                        ui.label(RichText::new("选择游戏与规则，拉上朋友一起开黑").size(11.5).color(MUTED));
                                    });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let (fill, stroke, text, ink) = if self.roms.is_empty() {
                                            (Color32::from_rgb(70, 42, 20), Color32::from_rgb(190, 120, 40), "● 本机未找到 ROM".to_string(), ORANGE)
                                        } else {
                                            (Color32::from_rgb(15, 54, 66), Color32::from_rgb(38, 165, 160), format!("● 本机已扫描 {} 个 ROM", self.roms.len()), GREEN)
                                        };
                                        egui::Frame::none()
                                            .fill(fill)
                                            .stroke(Stroke::new(1.0, stroke))
                                            .corner_radius(egui::CornerRadius::same(13))
                                            .inner_margin(egui::Margin::symmetric(10, 5))
                                            .show(ui, |ui| {
                                                ui.label(RichText::new(text).size(12.0).strong().color(ink));
                                            });
                                    });
                                });

                                // Update controls only materialize when actionable.
                                let update_needed = self
                                    .downloads
                                    .as_ref()
                                    .map(|m| downloads::is_newer(&m.client.version, APP_VERSION))
                                    .unwrap_or(false);
                                if self.update_ready.is_some() || update_needed || self.manifest_error.is_some() {
                                    ui.add_space(8.0);
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(46, 28, 84))
                                        .stroke(Stroke::new(1.0, GOLD))
                                        .corner_radius(egui::CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(10, 7))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                if self.update_ready.is_some() {
                                                    ui.label(RichText::new("新版启动大厅已就绪").size(12.0).strong().color(GREEN));
                                                    if ui.add_enabled(self.game_child.is_none(), egui::Button::new("重启并应用更新")).clicked() {
                                                        apply_update = true;
                                                    }
                                                } else if let Some(m) = self.downloads.clone() {
                                                    let client = m.client;
                                                    ui.label(RichText::new(format!("发现新版本 v{}", client.version)).size(12.0).strong().color(TEXT));
                                                    let label = format!("下载新版（{}）", downloads::format_size(client.size));
                                                    let dl = egui::Button::new(RichText::new(label).size(12.0).strong().color(Color32::from_rgb(36, 10, 28)))
                                                        .fill(GOLD)
                                                        .min_size(egui::vec2(108.0, 28.0));
                                                    if ui.add_enabled(self.download.is_none(), dl).clicked() {
                                                        self.start_client_update(&client);
                                                    }
                                                } else {
                                                    ui.label(RichText::new("更新检查失败").size(12.0).color(ORANGE));
                                                    if ui.button("重试").clicked() {
                                                        self.manifest_requested = false;
                                                        self.request_downloads();
                                                    }
                                                }
                                            });
                                        });
                                }

                                ui.add_space(14.0);
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("选择游戏").size(12.0).strong().color(TEAL));
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let rescan = egui::Button::new(RichText::new("重新扫描 roms").size(11.0).color(MUTED))
                                            .fill(Color32::from_rgb(30, 37, 96))
                                            .stroke(Stroke::new(1.0, Color32::from_rgb(66, 76, 164)))
                                            .min_size(egui::vec2(104.0, 24.0));
                                        if ui.add(rescan).clicked() {
                                            self.rescan_roms();
                                        }
                                        ui.label(RichText::new("启动时自动扫描 · 游戏镜像由玩家自行准备").size(10.5).color(MUTED));
                                    });
                                });
                                ui.add_space(3.0);
                                if self.roms.is_empty() {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(47, 30, 22))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(180, 116, 48)))
                                        .corner_radius(egui::CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(12, 9))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.label(RichText::new("roms 文件夹里没有可用的 .chd / .iso / .img / .pbp 镜像").size(12.5).strong().color(ORANGE));
                                            ui.label(RichText::new(format!("请把游戏文件放到 {} 后点“重新扫描”。", self.duckstation_dir().join("roms").display())).size(11.0).color(MUTED));
                                        });
                                } else {
                                    let selected_label = self
                                        .selected_rom()
                                        .map(|r| format!("{}  ·  {}", r.serial, roms::format_mb(r.size)))
                                        .unwrap_or_else(|| "从本机 roms 里选择游戏…".into());
                                    let combo_w = (ui.available_width() - 2.0).max(260.0);
                                    ui.scope(|ui| {
                                        let widgets = &mut ui.style_mut().visuals.widgets;
                                        widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 37, 96);
                                        widgets.inactive.bg_fill = Color32::from_rgb(30, 37, 96);
                                        widgets.hovered.weak_bg_fill = Color32::from_rgb(52, 47, 142);
                                        widgets.hovered.bg_fill = Color32::from_rgb(52, 47, 142);
                                        widgets.active.weak_bg_fill = Color32::from_rgb(91, 72, 190);
                                        widgets.active.bg_fill = Color32::from_rgb(91, 72, 190);
                                        widgets.inactive.fg_stroke = Stroke::new(1.2, Color32::from_rgb(112, 132, 230));
                                        egui::ComboBox::from_id_salt("create_rom_dropdown")
                                            .width(combo_w)
                                            .height(280.0)
                                            .selected_text(RichText::new(selected_label).size(15.0).strong().color(TEXT))
                                            .show_ui(ui, |ui| {
                                                ui.set_min_width(combo_w - 16.0);
                                                let list = self.roms.clone();
                                                for r in list {
                                                    let sel = self.create_game_serial == r.serial;
                                                    let label = format!("{}    ·    {}    ·    {}", r.serial, r.file, roms::format_mb(r.size));
                                                    if ui.selectable_label(sel, RichText::new(label).size(14.0).color(if sel { Color32::WHITE } else { TEXT })).clicked() {
                                                        self.create_game_serial = r.serial.clone();
                                                        ui.close_menu();
                                                    }
                                                }
                                            });
                                    });
                                }
                                ui.add_space(14.0);
                                let field_w = ((ui.available_width() - 14.0) / 2.0).max(160.0);
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_width(field_w);
                                        ui.label(RichText::new("房间名称").size(12.0).color(MUTED));
                                        ui.add(TextEdit::singleline(&mut self.create_name).hint_text("例如：周末怀旧局").desired_width(field_w));
                                    });
                                    ui.add_space(14.0);
                                    ui.vertical(|ui| {
                                        ui.set_width(field_w);
                                        ui.label(RichText::new("房间密码").size(12.0).color(MUTED));
                                        if ui.add(TextEdit::singleline(&mut self.cfg.room_password).hint_text("默认 wasd，最长 32 字符").desired_width(field_w)).changed() {
                                            save_config(&self.cfg);
                                        }
                                    });
                                });
                                ui.add_space(14.0);
                                ui.horizontal_top(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new("最大玩家数").size(12.0).color(MUTED));
                                        ui.horizontal(|ui| {
                                            if ui.selectable_label(self.create_max_players == 2, "2 人").clicked() {
                                                self.create_max_players = 2;
                                            }
                                            if ui.selectable_label(self.create_max_players == 4, "4 人").clicked() {
                                                self.create_max_players = 4;
                                            }
                                        });
                                    });
                                    ui.add_space(18.0);
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new("输入延迟").size(12.0).color(MUTED));
                                        ui.horizontal(|ui| {
                                            if ui.button("−").clicked() && self.create_delay > 0 {
                                                self.create_delay -= 1;
                                            }
                                            ui.label(RichText::new(format!("{} 帧", self.create_delay)).size(17.0).strong().color(TEXT));
                                            if ui.button("＋").clicked() && self.create_delay < 20 {
                                                self.create_delay += 1;
                                            }
                                        });
                                    })
                                    .response
                                    .on_hover_ui(|ui| {
                                        ui.set_max_width(760.0);
                                        egui::Grid::new("input_delay_help_grid")
                                            .num_columns(3)
                                            .spacing([18.0, 9.0])
                                            .show(ui, |ui| {
                                                for (frames, effect, usage) in [
                                                    ("0 帧", "不主动增加输入延迟", "同局域网、有线直连、网络非常稳；想追求最直接手感时用。网络稍差会更容易回滚"),
                                                    ("1 帧", "输入晚约 16.7 ms（NTSC）", "默认首选。正常有线 P2P 直连、延迟不高且稳定；足球、格斗、动作游戏都合适，手感还算跟手"),
                                                    ("2 帧", "输入晚约 33.3 ms（NTSC）", "直连但偶有抖动、WiFi、EasyTier 走中转，或者 1 帧仍有明显回滚卡顿。4-4-2 这类体育游戏通常能接受"),
                                                    ("3～4 帧", "约 50～66.7 ms", "网络延迟高且不稳定时的折中；手感明显变慢，格斗/动作类要谨慎"),
                                                ] {
                                                    ui.label(RichText::new(frames).size(13.0).strong().color(GOLD));
                                                    ui.label(RichText::new(effect).size(13.0).strong().color(TEXT));
                                                    ui.add(egui::Label::new(RichText::new(usage).size(12.5).color(MUTED)).wrap());
                                                    ui.end_row();
                                                }
                                            });
                                    });
                                    ui.add_space(18.0);
                                    ui.vertical(|ui| {
                                        ui.label(RichText::new("网络模式").size(12.0).color(MUTED));
                                        ui.horizontal(|ui| {
                                            if ui.selectable_label(self.create_mode == "p2p", "直连 P2P").clicked() {
                                                self.create_mode = "p2p".into();
                                            }
                                            if ui.selectable_label(self.create_mode == "relay", "服务器中转").clicked() {
                                                self.create_mode = "relay".into();
                                            }
                                        });
                                    });
                                });

                                if self.download.is_some() || self.download_notice.is_some() || self.download_error.is_some() {
                                    ui.add_space(10.0);
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(18, 24, 68))
                                        .stroke(Stroke::new(1.0, BORDER))
                                        .corner_radius(egui::CornerRadius::same(12))
                                        .inner_margin(egui::Margin::same(10))
                                        .show(ui, |ui| {
                                            if let Some(p) = self.download.clone() {
                                                let frac = if p.total > 0 { p.downloaded as f32 / p.total as f32 } else { 0.0 };
                                                ui.horizontal(|ui| {
                                                    ui.label(RichText::new(format!("正在下载  {}", p.label)).size(12.0).strong().color(TEAL));
                                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                        ui.label(RichText::new(format!("{:.1}%", frac * 100.0)).size(12.0).strong().color(TEXT));
                                                    });
                                                });
                                                ui.add(egui::ProgressBar::new(frac).desired_width(ui.available_width()).fill(TEAL));
                                                let speed = if p.speed_bps > 0.0 { format!("{:.2} MB/s", p.speed_bps / (1024.0 * 1024.0)) } else { "连接中…".into() };
                                                let mut line = format!("{} / {}  ·  {}", downloads::format_size(p.downloaded), downloads::format_size(p.total), speed);
                                                if p.speed_bps > 1024.0 && p.downloaded < p.total {
                                                    let secs = ((p.total - p.downloaded) as f64 / p.speed_bps).ceil() as u64;
                                                    line.push_str(&format!("  ·  剩余约 {} 分 {:02} 秒", secs / 60, secs % 60));
                                                }
                                                ui.label(RichText::new(line).size(11.0).color(MUTED));
                                            }
                                            if let Some(msg) = &self.download_notice {
                                                ui.label(RichText::new(msg).size(11.5).color(GREEN));
                                            }
                                            if let Some(err) = &self.download_error {
                                                ui.label(RichText::new(err).size(11.0).color(ORANGE));
                                            }
                                        });
                                }

                                // Pin the primary call-to-action to the bottom of the hero card.
                                let reserve = 72.0;
                                let leftover = ui.available_height() - reserve;
                                if leftover > 0.0 {
                                    ui.add_space(leftover);
                                }
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("TIP").size(10.0).strong().color(GOLD));
                                    ui.label(RichText::new("一个人也能先开局，朋友随时可中途加入").size(11.5).color(MUTED));
                                });
                                ui.add_space(8.0);
                                let cta = egui::Button::new(RichText::new("创建房间  →").size(17.0).strong().color(Color32::from_rgb(38, 12, 30)))
                                    .fill(GOLD)
                                    .stroke(Stroke::new(1.0, Color32::from_rgb(255, 150, 185)))
                                    .min_size(egui::vec2(ui.available_width(), 44.0));
                                if ui.add_enabled(!self.busy && !self.roms.is_empty(), cta).clicked() {
                                    self.create_room();
                                }
                            });
                        left_card_h = left_frame.response.rect.height();
                    });

                    ui.add_space(20.0);

                    // ── Room list card ──
                    ui.allocate_ui_with_layout(egui::vec2(right_w, col_h), Layout::top_down(Align::LEFT), |ui| {
                        egui::Frame::none()
                            .fill(Color32::from_rgb(17, 22, 60))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(58, 70, 158)))
                            .corner_radius(egui::CornerRadius::same(18))
                            .inner_margin(egui::Margin::same(20))
                            .show(ui, |ui| {
                                // Compensate egui Frame shrink-to-content so the painted
                                // right card outer width equals the left card's outer width.
                                ui.set_width((right_w - 40.0 + 10.0).max(370.0));
                                // Dynamically mirror the actual painted height of the left card.
                                // When short-window content makes the left card taller than the
                                // nominal col_h, the right card grows by the same amount so their
                                // outer rectangles stay equal (same top, same bottom, same width).
                                ui.set_min_height((left_card_h - 40.0).max(220.0));
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new("●").size(11.0).color(TEAL));
                                    ui.label(RichText::new("大厅房间").size(23.0).strong().color(TEXT));
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(43, 31, 94))
                                        .corner_radius(egui::CornerRadius::same(12))
                                        .inner_margin(egui::Margin::symmetric(10, 4))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(format!("{} 间", st.rooms.len())).size(12.0).strong().color(GOLD));
                                        });
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let refresh = egui::Button::new(RichText::new("刷新列表").size(12.5).color(TEXT))
                                            .fill(Color32::from_rgb(34, 43, 112))
                                            .stroke(Stroke::new(1.0, BORDER))
                                            .min_size(egui::vec2(88.0, 30.0));
                                        if ui.add_enabled(!self.busy, refresh).clicked() {
                                            do_refresh = true;
                                        }
                                    });
                                });
                                if let Some(err) = &self.error {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(format!("✖ {err}")).size(12.0).color(RED));
                                }
                                if let Some(msg) = &self.notice {
                                    if !msg.contains("欢迎") {
                                        ui.add_space(4.0);
                                        ui.label(RichText::new(msg).size(12.0).color(GREEN));
                                    }
                                }
                                ui.add_space(12.0);
                                let list_h = (ui.available_height() - 2.0).max(100.0);
                                if st.rooms.is_empty() {
                                    ui.add_space(((list_h - 250.0) / 2.0).max(14.0));
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(15, 20, 56))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(56, 66, 148)))
                                        .corner_radius(egui::CornerRadius::same(16))
                                        .inner_margin(egui::Margin::symmetric(24, 30))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.vertical_centered(|ui| {
                                                ui.label(RichText::new("＋").size(32.0).strong().color(GOLD));
                                                ui.add_space(4.0);
                                                ui.label(RichText::new("还没有房间").size(18.0).strong().color(TEXT));
                                                ui.label(RichText::new("选好游戏和规则，创建今晚的第一间房吧").size(12.5).color(MUTED));
                                            });
                                        });
                                } else {
                                    ScrollArea::vertical().id_salt("rooms_scroll").auto_shrink([false, false]).max_height(list_h).show(ui, |ui| {
                                        for room in &st.rooms {
                                            let selected = self.selected_room.as_deref() == Some(room.code.as_str());
                                            let playing = room.state == "playing";
                                            let row_fill = if selected { Color32::from_rgb(47, 38, 122) } else { Color32::from_rgb(22, 28, 74) };
                                            let row_stroke = if selected { Stroke::new(1.5, GOLD) } else { Stroke::new(1.0, Color32::from_rgb(52, 62, 148)) };
                                            egui::Frame::none()
                                                .fill(row_fill)
                                                .stroke(row_stroke)
                                                .corner_radius(egui::CornerRadius::same(14))
                                                .inner_margin(egui::Margin::symmetric(13, 10))
                                                .show(ui, |ui| {
                                                    let right_w = 170.0;
                                                    let left_w = (ui.available_width() - right_w - 6.0).max(220.0);
                                                    ui.horizontal(|ui| {
                                                        ui.allocate_ui_with_layout(egui::vec2(left_w, 42.0), Layout::left_to_right(Align::Center), |ui| {
                                                            egui::Frame::none()
                                                                .fill(VIOLET)
                                                                .corner_radius(egui::CornerRadius::same(9))
                                                                .inner_margin(egui::Margin::symmetric(9, 5))
                                                                .show(ui, |ui| {
                                                                    ui.label(RichText::new(&room.code).size(12.5).strong().color(Color32::WHITE));
                                                                });
                                                            ui.add_space(4.0);
                                                            ui.vertical(|ui| {
                                                                ui.set_max_width((left_w - 86.0).max(120.0));
                                                                let title = ui.add(
                                                                    egui::Label::new(RichText::new(&room.name).size(15.0).strong().color(TEXT))
                                                                        .sense(egui::Sense::click())
                                                                        .truncate(),
                                                                );
                                                                if title.clicked() {
                                                                    self.selected_room = Some(room.code.clone());
                                                                }
                                                            let mode = if room.mode == "relay" { "服务器中转" } else { "直连 P2P" };
                                                                let extra = if room.spectators > 0 { format!("  ·  观战 {}", room.spectators) } else { String::new() };
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(format!(
                                                                            "房主 {}  ·  {}  ·  {}  ·  {}/{} 人  ·  延迟 {} 帧{}",
                                                                            room.host_name, room.game_serial, mode, room.players, room.max_players, room.input_delay, extra
                                                                        ))
                                                                        .size(11.0)
                                                                        .color(MUTED),
                                                                    )
                                                                    .truncate(),
                                                                );
                                                            });
                                                        });
                                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                            let joinable = !playing || room.players < room.max_players || room.spectators < 8;
                                                            let join_label = if playing { "中途加入" } else { "加入" };
                                                            let (fill, ink) = if playing {
                                                                (TEAL, Color32::from_rgb(5, 28, 40))
                                                            } else {
                                                                (GOLD, Color32::from_rgb(38, 12, 30))
                                                            };
                                                            let join = egui::Button::new(RichText::new(join_label).size(13.0).strong().color(ink))
                                                                .fill(fill)
                                                                .min_size(egui::vec2(86.0, 32.0));
                                                            if ui.add_enabled(joinable && !self.busy, join).clicked() {
                                                                self.selected_room = Some(room.code.clone());
                                                                self.join_open = true;
                                                                self.join_error = None;
                                                                self.notice = None;
                                                            }
                                                            ui.add_space(8.0);
                                                            let (state_txt, color) = if playing { ("游戏中", ORANGE) } else { ("等待中", GREEN) };
                                                            ui.label(RichText::new(format!("● {}", state_txt)).size(12.0).strong().color(color));
                                                        });
                                                    });

                                                });
                                            ui.add_space(8.0);
                                        }
                                    });
                                }
                            });
                    });
                });
            });

        if do_refresh {
            self.lobby_action("GET", "/api/v1/lobby", Value::Null);
        }
        if self.join_open {
            self.render_join_window(ctx, st);
        }
        if apply_update {
            self.apply_update_and_restart(ctx);
        }
    }
    fn render_join_window(&mut self, ctx: &egui::Context, st: &LobbyState) {
        let mut open = self.join_open;
        let mut join_as_player = false;
        let mut join_as_spectator = false;
        let mut cancel_clicked = false;
        let room = self.selected_room.as_ref().and_then(|c| st.rooms.iter().find(|r| &r.code == c)).cloned();
        egui::Window::new("加入房间")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_width(390.0);
                if let Some(r) = &room {
                    ui.label(RichText::new(format!("{}  {}", r.code, r.name)).size(19.0).strong().color(GOLD));
                                        ui.label(RichText::new(format!("{}  ·  {}  ·  {}/{} 玩家  ·  延迟 {} 帧", r.game_serial, if r.mode == "relay" { "服务器中转" } else { "直连" }, r.players, r.max_players, r.input_delay)).size(12.0).color(MUTED));
                    ui.add_space(10.0);
                    ui.add(TextEdit::singleline(&mut self.cfg.room_password).desired_width(f32::INFINITY).hint_text("主/副/观战共用的密码"));
                    ui.add_space(6.0);
                    if let Some(err) = &self.join_error {
                        ui.colored_label(RED, format!("✖ {err}"));
                    }
                    let playing = r.state == "playing";
                    if playing {
                        ui.colored_label(ORANGE, "游戏已开始：仍可中途加入，无需准备，加入后直接点启动游戏进入当前对局。");
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        let state_joinable = r.state == "waiting" || playing;
                        let players_full = r.players >= r.max_players || !state_joinable;
                        let join_label = if playing { "中途加入" } else { "以玩家身份加入" };
                        if ui.add_enabled(!self.busy && !players_full, egui::Button::new(RichText::new(join_label).strong().color(Color32::from_rgb(20, 22, 28))).fill(GOLD)).clicked() {
                            join_as_player = true;
                        }
                        if ui.add_enabled(!self.busy && state_joinable && r.spectators < 8, egui::Button::new("观战进入")).clicked() {
                            join_as_spectator = true;
                        }
                        if ui.button("取消").clicked() {
                            cancel_clicked = true;
                        }
                    });
                    if playing {
                        ui.label(RichText::new("中途加入会直接拿到你的启动单；房间满员时只能观战。").size(11.0).color(MUTED));
                    } else {
                        ui.label(RichText::new("房间密码会写入本地设置，下次自动带出。").size(11.0).color(MUTED));
                    }
                } else {
                    ui.colored_label(ORANGE, "房间已不存在，请刷新列表。");
                }
            });
        self.join_open = open && !join_as_player && !join_as_spectator && !cancel_clicked;
        if join_as_player {
            self.join_room(false);
        } else if join_as_spectator {
            self.join_room(true);
        }
    }

    fn render_room(&mut self, ctx: &egui::Context, room: &RoomView) {
        let me = self.user.as_ref().map(|u| u.id).unwrap_or(-1);
        let self_member = room.members.iter().find(|m| m.user_id == me);
        let is_host = self_member.map(|m| m.role == "host").unwrap_or(false);
        let is_player = self_member.map(|m| m.role == "player").unwrap_or(false);
        let my_ready = self_member.map(|m| m.ready).unwrap_or(false);
        let local_ready = self.local_rom_ready(room);
        let required_rom = Self::required_rom_file(room);
        let mut manual_leave = false;
        egui::TopBottomPanel::top("room_header")
            .frame(egui::Frame::none().fill(PANEL_HI))
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    if ui.button("← 返回大厅").clicked() {
                        manual_leave = true;
                    }
                    ui.add_space(8.0);
                    ui.label(RichText::new(format!("房间 {}  ·  {}", room.summary.code, room.summary.name)).size(21.0).strong().color(GOLD));
                    let (st, color) = if room.summary.state == "playing" { ("游戏中", ORANGE) } else { ("等待玩家准备", GREEN) };
                    ui.label(RichText::new(st).color(color).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(12.0);
                    ui.label(RichText::new(format!("{}/{} 玩家 · {} 观战 · {} · 延迟 {} 帧", room.summary.players, room.summary.max_players, room.summary.spectators, if room.summary.mode == "relay" { "服务器中转" } else { "直连 P2P" }, room.summary.input_delay)).size(13.0).color(MUTED));
                    });
                });
                ui.add_space(4.0);
            });
        ctx.request_repaint_after(Duration::from_millis(200));
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG))
            .show(ctx, |ui| {
                egui::Frame::none().inner_margin(egui::Margin::symmetric(14, 0)).show(ui, |ui| {
                if let Some(err) = &self.error {
                    ui.add_space(6.0);
                    ui.colored_label(RED, format!("✖ {err}"));
                }
                if !is_host && !local_ready {
                    ui.add_space(8.0);
                    let endpoint = Self::host_endpoint_for_guest(room);
                    let transferring = self.rom_transfer.is_some() || self.rom_transfer_file_active.is_some();
                    let own_vpn_ok = matches!(self.vpn_status.phase, vpn::VpnPhase::Ready);
                    egui::Frame::none()
                        .fill(Color32::from_rgb(47, 31, 35))
                        .stroke(Stroke::new(1.3, ORANGE))
                        .corner_radius(egui::CornerRadius::same(14))
                        .inner_margin(egui::Margin::same(14))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(format!("缺少本房 ROM：{required_rom}")).size(17.0).strong().color(ORANGE));
                                    ui.label(RichText::new("大厅不再提供在线 ROM 下载。房主已经在房间里，可直接经虚拟局域网把本房 ROM 传给你；文件不经过大厅服务器存储。").size(12.5).color(TEXT));
                                    let (addr_text, addr_color) = if let Some((h, p)) = endpoint.clone() {
                                        (format!("房主直传地址 {h}:{p} · 同局域网/可打洞时走真实 P2P，不经阿里云中继"), GREEN)
                                    } else {
                                        ("等待房主开启直传服务并发布地址（房主需先进入本房且虚拟局域网就绪）…".to_string(), MUTED)
                                    };
                                    ui.label(RichText::new(addr_text).size(11.5).color(addr_color));
                                    if let Some(p) = self.rom_transfer.clone() {
                                        let frac = if p.total > 0 { p.downloaded as f32 / p.total as f32 } else { 0.0 };
                                        ui.add_space(4.0);
                                        ui.add(egui::ProgressBar::new(frac).desired_width(ui.available_width()).fill(TEAL).show_percentage());
                                        let speed = if p.speed_bps > 1024.0 { format!("{:.2} MB/s", p.speed_bps / (1024.0 * 1024.0)) } else { "连接房主中…".into() };
                                        let line = if p.total > 0 {
                                            format!("已接收 {} / {}  ·  {}  ·  写入 {}（校验前为 .part）", downloads::format_size(p.downloaded), downloads::format_size(p.total), speed, p.file)
                                        } else {
                                            format!("正在等待房主响应并校验源文件…  {}", p.file)
                                        };
                                        ui.label(RichText::new(line).size(11.0).color(MUTED));
                                    }
                                    if let Some(n) = &self.rom_transfer_notice {
                                        ui.label(RichText::new(n).size(11.5).color(GREEN));
                                    }
                                    if let Some(e) = &self.rom_transfer_error {
                                        ui.label(RichText::new(e).size(11.5).color(RED));
                                    }
                                });
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let can_start = endpoint.is_some() && own_vpn_ok && !transferring;
                                    let btn = egui::Button::new(RichText::new(if transferring { "正在从房主直传…" } else { "向房主请求直传 ROM" }).size(14.0).strong().color(Color32::from_rgb(36, 22, 8)))
                                        .fill(ORANGE)
                                        .min_size(egui::vec2(178.0, 38.0));
                                    if ui.add_enabled(can_start, btn).clicked() {
                                        self.start_guest_rom_transfer(room);
                                    }
                                    if !own_vpn_ok && !transferring {
                                        ui.label(RichText::new("等待你的虚拟局域网就绪…").size(11.0).color(MUTED));
                                    }
                                });
                            });
                        });
                    ui.add_space(6.0);
                }
                ui.add_space(10.0);
                ui.columns(2, |cols| {
                    // ---------------- left: slots & controls ----------------
                    let ui = &mut cols[0];
                    ui.add_space(4.0);
                    ui.label(RichText::new("玩家槽位").size(17.0).strong().color(TEXT));
                    ui.add_space(4.0);
                    for slot in 1..=room.summary.max_players {
                        let member = room.members.iter().find(|m| m.slot == slot && m.role != "spectator");
                        let fill = if member.and_then(|m| Some(m.user_id == me)).unwrap_or(false) { PANEL_HI } else { PANEL };
                        egui::Frame::none().fill(fill).stroke(Stroke::new(1.0, BORDER)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(format!("P{slot}")).size(18.0).strong().color(if slot == 1 { GOLD } else { TEAL }));
                                if let Some(m) = member {
                                    ui.label(RichText::new(&m.game_name).size(17.0).strong().color(TEXT));
                                    if m.role == "host" {
                                        ui.label(RichText::new("房主").size(12.0).color(GOLD));
                                    }
                                    if m.user_id == me {
                                        ui.label(RichText::new("(你)").size(12.0).color(MUTED));
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if m.role == "host" {
                                            ui.label(RichText::new("● 已就绪").color(GREEN).size(13.0));
                                        } else if m.ready {
                                            ui.label(RichText::new("● 已准备").color(GREEN).size(13.0).strong());
                                        } else {
                                            ui.label(RichText::new("○ 未准备").color(ORANGE).size(13.0));
                                        }
                                    });
                                } else {
                                    ui.label(RichText::new("空位，等待玩家加入…").color(MUTED).size(14.0));
                                }
                            });
                        });
                        ui.add_space(6.0);
                    }
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("观战席（{}）", room.summary.spectators)).size(15.0).strong().color(GOLD));
                    if room.summary.spectators == 0 {
                        ui.label(RichText::new("暂无观战者").color(MUTED).size(13.0));
                    }
                    for m in room.members.iter().filter(|m| m.role == "spectator") {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("◉").color(TEAL));
                            ui.label(RichText::new(&m.game_name).color(TEXT));
                            if m.user_id == me {
                                ui.label(RichText::new("(你)").color(MUTED).size(12.0));
                            }
                        });
                    }
                    ui.add_space(12.0);
                    if room.summary.state == "waiting" {
                        let (vpn_color, vpn_text) = match self.vpn_status.phase {
                            vpn::VpnPhase::Ready => (GREEN, format!("● 虚拟局域网：已就绪 · 本机虚拟 IP {}", self.vpn_status.ip.clone().unwrap_or_default())),
                            vpn::VpnPhase::Starting => (TEAL, "◌ 虚拟局域网：正在自动连接中继并获取虚拟 IP…".to_string()),
                            vpn::VpnPhase::Error => (ORANGE, self.vpn_status.message.clone()),
                            vpn::VpnPhase::Idle => (MUTED, self.vpn_status.message.clone()),
                        };
                        ui.label(RichText::new(vpn_text).color(vpn_color).size(13.0).strong());
                        ui.add_space(6.0);
                        if is_host {
                            if let Some(handle) = &self.share {
                                let snap = handle.snapshot();
                                egui::Frame::none().fill(PANEL).stroke(Stroke::new(1.0, TEAL)).corner_radius(egui::CornerRadius::same(10)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new(format!("房主 ROM 直传服务 · {} · {}:{}", handle.file, self.host_address, handle.port)).size(13.0).strong().color(TEAL));
                                    if snap.ready {
                                        ui.label(RichText::new(format!("● 已就绪 · 仅分享本房所选 ROM（{}）· SHA-256 {}…", roms::format_mb(handle.size), &snap.sha256[..16.min(snap.sha256.len())])).size(11.5).color(GREEN));
                                    } else if let Some(err) = &snap.fatal_error {
                                        ui.label(RichText::new(format!("✖ {err}")).size(11.5).color(RED));
                                    } else {
                                        ui.label(RichText::new("◌ 正在计算源文件 SHA-256，稍后即可接受朋友直传请求…").size(11.5).color(ORANGE));
                                    }
                                    if snap.active {
                                        ui.label(RichText::new("正在直接发送给朋友…").size(11.5).color(ORANGE));
                                    } else if snap.clients_served > 0 {
                                        ui.label(RichText::new(format!("已向朋友直传完成 {} 次 · 共 {} · 文件没有上传到大厅服务器", snap.clients_served, roms::format_mb(snap.bytes_sent))).size(11.5).color(GREEN));
                                    } else {
                                        ui.label(RichText::new("等待朋友客户端请求；同局域网或可打洞时走真实 P2P，否则由 EasyTier 中继转发。").size(11.0).color(MUTED));
                                    }
                                    if let Some(err) = &snap.last_client_error {
                                        ui.label(RichText::new(format!("最近一次连接中断：{err}（.part 可续传）")).size(11.0).color(MUTED));
                                    }
                                });
                                ui.add_space(6.0);
                            } else if local_ready {
                                ui.label(RichText::new("房主 ROM 直传服务：虚拟局域网就绪后自动开启…").size(12.0).color(MUTED));
                            }
                        }
                        if is_player {
                            let label = if my_ready { "取消准备" } else { "准备完成" };
                            let btn = egui::Button::new(RichText::new(label).size(16.0).strong().color(Color32::from_rgb(20, 22, 28)))
                                .fill(if my_ready { ORANGE } else { GREEN })
                                .min_size(egui::vec2(180.0, 38.0));
                            if ui.add_enabled(!self.busy, btn).clicked() {
                                let code = room.summary.code.clone();
                                self.lobby_action("POST", &format!("/api/v1/rooms/{code}/ready"), json!({"ready": !my_ready}));
                            }
                        } else if is_host {
                            ui.label(RichText::new("作为房主：可以一个人直接开始与电脑玩，开始后朋友仍可随时中途加入；也可以等朋友准备好一起开局。").size(13.0).color(MUTED));
                            ui.add_space(6.0);
                            ui.label(RichText::new("主机虚拟 IP（v0.6 自动探测并填入启动单）").size(12.0).color(MUTED));
                            if let Some(ip) = &self.vpn_status.ip {
                                ui.label(RichText::new(format!("{ip}  ·  已自动填入，无需手输")).size(17.0).strong().color(GREEN));
                            } else {
                                ui.label(RichText::new("等待虚拟局域网就绪后自动填入…").size(14.0).color(ORANGE));
                            }
                            if matches!(self.vpn_status.phase, vpn::VpnPhase::Error) {
                                ui.label(RichText::new(&self.vpn_status.message).size(12.0).color(ORANGE));
                            }
                            ui.add_space(8.0);
                            let vpn_ok = matches!(self.vpn_status.phase, vpn::VpnPhase::Ready) && !self.host_address.trim().is_empty();
                            let btn = egui::Button::new(RichText::new("开始游戏").size(18.0).strong().color(Color32::from_rgb(20, 22, 28)))
                                .fill(GOLD)
                                .min_size(egui::vec2(200.0, 42.0));
                            if ui.add_enabled(!self.busy && vpn_ok, btn).clicked() {
                                let code = room.summary.code.clone();
                                self.lobby_action("POST", &format!("/api/v1/rooms/{code}/start"), json!({"host_address": self.host_address.trim()}));
                            }
                            if !vpn_ok {
                                ui.label(RichText::new("等待虚拟局域网就绪并自动取得主机虚拟 IP…").size(12.0).color(ORANGE));
                            } else if room.members.iter().any(|m| m.role == "player" && !m.ready) {
                                ui.label(RichText::new("提示：仍有朋友未点准备；你仍可先开始，对方启动后点自己的“启动游戏”即可中途加入。").size(12.0).color(TEAL));
                            } else if room.summary.players == 1 {
                                ui.label(RichText::new("当前只有你：可以直接开始与电脑玩，朋友可随后中途加入。").size(12.0).color(GREEN));
                            }
                        } else {
                            ui.label(RichText::new("你在观战席，等待房主开始游戏。").size(13.0).color(MUTED));
                        }
                    } else {
                        ui.label(RichText::new("游戏已开始").size(18.0).strong().color(ORANGE));
                        if let Some(launch) = &room.launch {
                            ui.add_space(4.0);
                            egui::Frame::none().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(RichText::new("你的启动单（Launch Ticket）").size(14.0).strong().color(GOLD));
                                ui.label(RichText::new(format!("角色：{}", role_label(launch.netplay_role))).color(TEXT));
                                ui.label(RichText::new(format!("服务器下发的联机地址：{}", if launch.address.trim().is_empty() { "（房主未填写）" } else { launch.address.as_str() })).color(TEXT));
                                ui.label(RichText::new(format!("游戏文件：{}  ·  延迟 {} 帧  ·  最大 {} 人", launch.game_file, launch.delay, launch.max_players)).color(MUTED).size(12.0));
                                ui.label(RichText::new(format!("dyn 参数预览：-netplay {} -playername \"{}\" -delay {} -maxplayers {}", launch.netplay_role, launch.player_name, launch.delay, launch.max_players)).size(11.0).color(MUTED));
                            });
                            ui.add_space(8.0);
                            let exe = self.duckstation_dir().join("duckstation.exe");
                            let exe_ok = exe.is_file();
                            let vpn_ok = matches!(self.vpn_status.phase, vpn::VpnPhase::Ready);
                            let game_running = self.game_child.is_some();
                            let btn_text = if game_running {
                                "游戏运行中…关闭游戏窗口后自动返回大厅"
                            } else if !local_ready {
                                "缺少本房 ROM · 请先向房主直传"
                            } else {
                                "启动游戏（自动联机）"
                            };
                            let btn = egui::Button::new(RichText::new(btn_text).size(16.0).strong().color(Color32::from_rgb(20, 22, 28))).fill(GOLD).min_size(egui::vec2(260.0, 40.0));
                            if ui.add_enabled(!self.busy && exe_ok && vpn_ok && !game_running && local_ready, btn).clicked() {
                                match self.launch_game(&exe, launch) {
                                    Ok((msg, child)) => { self.started_local = Some(msg); self.game_child = Some(child); self.error = None; }
                                    Err(e) => { self.error = Some(e); }
                                }
                            }
                            if !exe_ok {
                                ui.colored_label(ORANGE, format!("未找到 DuckStation：{}", exe.display()));
                            }
                            if !vpn_ok {
                                ui.colored_label(ORANGE, format!("虚拟局域网尚未就绪：{}", self.vpn_status.message));
                            }
                            if !local_ready {
                                ui.colored_label(ORANGE, format!("本机 roms 缺少 {}，收到房主直传并通过 SHA-256 校验后才能启动。", required_rom));
                            }
                            if let Some(msg) = &self.started_local {
                                ui.colored_label(GREEN, msg);
                            }
                            ui.label(RichText::new("按本房所选 ROM 启动 DuckStation；关闭游戏窗口后自动返回大厅，也可点下方按钮立即返回。").size(11.0).color(MUTED));
                        }
                        ui.add_space(8.0);
                        let leave_text = if is_host { "结束游戏并返回大厅" } else { "退出游戏并离开房间" };
                        if ui.button(leave_text).clicked() {
                            manual_leave = true;
                        }
                    }
                    // ---------------- right: room chat ----------------
                    let ui = &mut cols[1];
                    ui.add_space(4.0);
                    ui.label(RichText::new("房间聊天").size(17.0).strong().color(TEXT));
                    ui.add_space(4.0);
                    egui::Frame::none().fill(PANEL).stroke(Stroke::new(1.0, BORDER)).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ScrollArea::vertical().id_salt("room_chat_scroll").max_height(420.0).min_scrolled_height(220.0).stick_to_bottom(true).show(ui, |ui| {
                            ui.set_min_height(220.0);
                            if room.chat.is_empty() {
                                ui.colored_label(MUTED, "还没有消息，和朋友打个招呼吧。");
                            }
                            for m in &room.chat {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(RichText::new(format!("[{}]", format_chat_time(&m.created_at))).size(11.5).color(MUTED));
                                    ui.label(RichText::new(format!("{}:", m.sender)).color(TEAL).strong());
                                    ui.label(RichText::new(&m.text).color(TEXT));
                                });
                            }
                        });
                    });
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        let resp = ui.add(TextEdit::singleline(&mut self.room_input).hint_text("房内消息…").desired_width((ui.available_width() - 78.0).max(140.0)));
                        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let send_clicked = ui.add_enabled(!self.busy, egui::Button::new("发送")).clicked();
                        if send_clicked || enter {
                            let text = self.room_input.trim().to_string();
                            if !text.is_empty() && !self.busy {
                                self.room_input.clear();
                                let code = room.summary.code.clone();
                                self.lobby_action("POST", &format!("/api/v1/rooms/{code}/chat"), json!({"text": text}));
                            }
                            // Preserve keyboard focus for consecutive messages.
                            resp.request_focus();
                        }
                    });
                });
                ui.add_space(8.0);
                });
            });
        if manual_leave {
            self.return_to_lobby();
            self.host_address.clear();
        }
    }

    fn launch_game(&mut self, exe: &std::path::Path, launch: &LaunchInfo) -> Result<(String, std::process::Child), String> {
        let dir = self.duckstation_dir();
        if dir.as_os_str().is_empty() {
            return Err("请先配置 DuckStation 目录".into());
        }
        let game_path = dir.join("roms").join(&launch.game_file);
        if !game_path.is_file() {
            return Err(format!("未找到游戏镜像：{}", game_path.display()));
        }
        // Phase 0 verified on 2026-12-26: -nogui and -batch each put this mod
        // into an error dialog before netplay starts. -fastboot and -fullscreen
        // are compatible with automatic netplay. Keep only flags actually
        // exercised together with -netplay.
        let mut args: Vec<String> = vec![
            "-fastboot".into(),
            "-fullscreen".into(),
            "-netplay".into(),
            launch.netplay_role.to_string(),
        ];
        if launch.netplay_role == 0 {
            args.push("-gamepath".into());
            args.push(game_path.to_string_lossy().to_string());
        } else {
            if launch.address.trim().is_empty() {
                return Err("房主尚未填写主机虚拟 IP，加入者无法连接".into());
            }
            args.push("-address".into());
            args.push(launch.address.clone());
        }
        args.push("-playername".into());
        args.push(launch.player_name.clone());
        args.push("-password".into());
        args.push(launch.password.clone());
        if launch.netplay_role != 99 {
            args.push("-delay".into());
            args.push(launch.delay.to_string());
            args.push("-maxplayers".into());
            args.push(launch.max_players.to_string());
        }
        let child = std::process::Command::new(exe)
            .current_dir(&dir)
            .args(&args)
            .spawn()
            .map_err(|e| format!("启动 DuckStation 失败：{e}"))?;
        let msg = format!("已拉起 DuckStation，PID {}，参数：-netplay {} -address {} -delay {} -maxplayers {}", child.id(), launch.netplay_role, if launch.address.is_empty() { "(主机)" } else { &launch.address }, launch.delay, launch.max_players);
        Ok((msg, child))
    }
}

fn role_label(role: i64) -> &'static str {
    match role {
        0 => "主机 / 1P（-netplay 0）",
        1 => "副机 / 2P（-netplay 1）",
        3 => "2~4P 加入者（-netplay 3）",
        99 => "观战（-netplay 99）",
        _ => "未知",
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Parses the RFC3339 timestamp emitted by Go into Unix seconds, including a
/// fractional part and explicit numeric timezone offset when present.
fn parse_rfc3339_seconds(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let num = |a: usize, z: usize| -> Option<i64> { s.get(a..z)?.parse::<i64>().ok() };
    let (year, month, day) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (hour, minute, second) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut epoch = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < b.len() {
        match b[i] {
            b'Z' | b'z' => {}
            b'+' | b'-' => {
                let sign = if b[i] == b'+' { 1 } else { -1 };
                let (oh, om) = (num(i + 1, i + 3)?, num(i + 4, i + 6)?);
                if b.get(i + 3) != Some(&b':') || oh > 23 || om > 59 {
                    return None;
                }
                epoch -= sign * (oh * 3600 + om * 60);
            }
            _ => return None,
        }
    }
    Some(epoch)
}

/// Formats a server UTC RFC3339 chat timestamp in the player's Windows local
/// timezone as HH:MM:SS. Falls back to the UTC clock field if parsing fails.
fn format_chat_time(rfc3339: &str) -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
        if let Some(epoch) = parse_rfc3339_seconds(rfc3339) {
            let ticks = ((epoch + 11_644_473_600).max(0) as u64).saturating_mul(10_000_000);
            let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
            let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
            let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
            let ok = unsafe { FileTimeToSystemTime(&file_time, &mut utc) };
            if ok != 0 && unsafe { SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) } != 0 {
                return format!("{:02}:{:02}:{:02}", local.wHour, local.wMinute, local.wSecond);
            }
        }
    }
    rfc3339.get(11..19).unwrap_or("--:--:--").to_string()
}

fn game_menu_label(serial: &str, name: &str) -> String {
    match serial {
        "SLES-00095" => "4-4-2 Soccer（SLES-00095）".into(),
        "SLPS-00310" => "Captain Tsubasa J（SLPS-00310）".into(),
        _ => format!("{name}（{serial}）"),
    }
}

impl eframe::App for LobbyApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        self.maybe_elevate_for_room();
        self.tick_vpn();
        self.tick_rom_share();
        self.tick_game();
        self.flush_pending_leave();
        ctx.request_repaint_after(Duration::from_millis(200));
        match self.screen {
            Screen::Auth => self.render_auth(ctx),
            Screen::Lobby => {
                self.render_top_bar(ctx);
                if self.restoring && self.user.is_none() {
                    egui::CentralPanel::default().frame(egui::Frame::none().fill(BG)).show(ctx, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(180.0);
                            ui.spinner();
                            ui.label(RichText::new("正在验证登录并同步大厅…").color(TEXT));
                        });
                    });
                } else if let Some(st) = self.lobby.clone() {
                    if let Some(room) = st.room.clone() {
                        self.render_room(ctx, &room);
                    } else {
                        self.render_lobby(ctx, &st);
                    }
                } else {
                    egui::CentralPanel::default().frame(egui::Frame::none().fill(BG)).show(ctx, |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(180.0);
                            if !self.connected && self.error.is_none() {
                                ui.spinner();
                                ui.label(RichText::new("正在连接服务器、同步大厅…").color(TEXT));
                            } else if let Some(err) = &self.error {
                                ui.colored_label(RED, err);
                                if ui.button("重新连接").clicked() {
                                    self.error = None;
                                    self.connected = false;
                                    self.start_polling();
                                }
                            }
                        });
                    });
                }
            }
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.share = None;
        self.stop_game_process();
        self.vpn.stop();
        save_config(&self.cfg);
    }
}

fn ensure_rom_firewall_rule() {
    use std::os::windows::process::CommandExt;
    static ATTEMPT: OnceLock<()> = OnceLock::new();
    ATTEMPT.get_or_init(|| {
        let Ok(exe) = std::env::current_exe() else { return };
        let program = format!("program={}", exe.to_string_lossy());
        let mut cmd = std::process::Command::new("netsh");
        cmd.args([
            "advfirewall", "firewall", "add", "rule",
            "name=PS Game Lobby ROM Direct", "dir=in", "action=allow",
            &program, "enable=yes", "profile=any", "protocol=tcp", "localport=any", "remoteip=any",
        ]);
        cmd.creation_flags(0x08000000);
        let _ = cmd.output();
    });
}

fn install_fonts_and_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "noto_sc".to_owned(),
        Arc::new(egui::FontData::from_static(include_bytes!("../assets/NotoSansSC-Regular.otf"))),
    );
    fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "noto_sc".to_owned());
    fonts.families.entry(FontFamily::Monospace).or_default().push("noto_sc".to_owned());
    ctx.set_fonts(fonts);
    let mut style = (*ctx.style()).clone();
    style.text_styles.insert(TextStyle::Body, FontId::new(15.0, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Button, FontId::new(15.0, FontFamily::Proportional));
    style.text_styles.insert(TextStyle::Small, FontId::new(12.0, FontFamily::Proportional));
    style.spacing.item_spacing = egui::vec2(8.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style.spacing.interact_size.y = 32.0;
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = PANEL;
    v.faint_bg_color = Color32::from_rgb(25, 29, 76);
    v.extreme_bg_color = INPUT_BG;
    v.override_text_color = Some(TEXT);
    v.window_stroke = Stroke::new(1.0, BORDER);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(12);
    v.widgets.inactive.bg_fill = Color32::from_rgb(32, 38, 94);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(28, 34, 84);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.inactive.corner_radius = egui::CornerRadius::same(9);
    v.widgets.hovered.bg_fill = Color32::from_rgb(68, 56, 158);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(55, 52, 138);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5, TEXT);
    v.widgets.hovered.corner_radius = egui::CornerRadius::same(9);
    v.widgets.active.bg_fill = VIOLET;
    v.widgets.active.weak_bg_fill = Color32::from_rgb(91, 72, 190);
    v.widgets.active.fg_stroke = Stroke::new(1.5, TEXT);
    v.widgets.active.corner_radius = egui::CornerRadius::same(9);
    v.selection.bg_fill = Color32::from_rgb(91, 62, 181);
    v.selection.stroke = Stroke::new(1.0, GOLD);
    v.hyperlink_color = TEAL;
    style.visuals = v;
    ctx.set_style(style);
}

fn main() -> eframe::Result<()> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config-dir" {
            if let Some(dir) = args.next() {
                if !dir.trim().is_empty() {
                    let _ = CONFIG_DIR_OVERRIDE.set(PathBuf::from(dir));
                }
            }
        }
    }
    let window_title = format!("PS游戏联机大厅 v{APP_VERSION}");
    // Windows DPI virtualisation: winit/egui sizes are logical points. The
    // requested 1700x1300 is a physical screenshot/window pixel size, so after
    // the native window exists set its real outer rectangle in physical pixels.
    spawn_physical_window_sizer(&window_title, 1700, 1300);
    let app_icon = egui::IconData {
        rgba: include_bytes!("../assets/app-icon-256.rgba").to_vec(),
        width: 256,
        height: 256,
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // Default launch size: the native sizer below sets the actual outer
            // window to 1700x1300 physical pixels once, then the user is free
            // to drag-resize/maximize the window like a normal desktop app.
            .with_inner_size([1120.0, 840.0])
            .with_min_inner_size([1000.0, 680.0])
            .with_resizable(true)
            .with_clamp_size_to_monitor_size(false)
            .with_icon(Arc::new(app_icon))
            .with_title(window_title.clone()),
        ..Default::default()
    };
    eframe::run_native(
        &window_title,
        options,
        Box::new(|cc| Ok(Box::new(LobbyApp::new(cc)))),
    )
}

fn spawn_physical_window_sizer(title: &str, width: i32, height: i32) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, GetSystemMetrics, GetWindowThreadProcessId, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};
    let title_w: Vec<u16> = std::ffi::OsStr::new(title).encode_wide().chain(std::iter::once(0)).collect();
    let want_pid = unsafe { GetCurrentProcessId() };
    std::thread::spawn(move || {
        for _ in 0..300 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let hwnd = unsafe { FindWindowW(std::ptr::null(), title_w.as_ptr()) };
            if hwnd.is_null() {
                continue;
            }
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            if pid != want_pid {
                continue;
            }
            let (sw, sh) = unsafe { (GetSystemMetrics(0), GetSystemMetrics(1)) };
            let x = ((sw - width) / 2).max(0);
            let y = ((sh - height) / 2).max(0);
            // Repeat briefly so winit's initial configure/restore cannot win.
            for _ in 0..4 {
                unsafe { SetWindowPos(hwnd, std::ptr::null_mut(), x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE) };
                std::thread::sleep(std::time::Duration::from_millis(60));
            }
            break;
        }
    });
}

#[cfg(test)]
mod launcher_config_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn duckstation_path_roundtrips_portable_relative_and_external_absolute() {
        let root = std::env::temp_dir().join(format!("ducklobby-path-test-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let launcher_a = root.join("portable-a");
        let ds = launcher_a.join("duckstation");
        fs::create_dir_all(&ds).unwrap();
        let exe = ds.join("duckstation.exe");
        fs::write(&exe, b"MZ-placeholder").unwrap();
        let stored = encode_duckstation_exe_at(&exe, &launcher_a);
        assert_eq!(stored, r".\duckstation\duckstation.exe");
        assert_eq!(resolve_duckstation_exe_at(&stored, &launcher_a).unwrap(), canonical_clean(&exe));

        // Moving the whole folder keeps a relative path valid.
        let launcher_b = root.join("portable-b");
        let moved_ds = launcher_b.join("duckstation");
        fs::create_dir_all(&moved_ds).unwrap();
        let moved_exe = moved_ds.join("duckstation.exe");
        fs::write(&moved_exe, b"MZ-placeholder").unwrap();
        assert_eq!(resolve_duckstation_exe_at(&stored, &launcher_b).unwrap(), canonical_clean(&moved_exe));

        // Moving only the launcher + config: relative path now points at a
        // directory without duckstation.exe and must be rejected (forces setup).
        let launcher_c = root.join("exe-only-new-location");
        fs::create_dir_all(&launcher_c).unwrap();
        assert!(resolve_duckstation_exe_at(&stored, &launcher_c).is_none());
        assert!(resolve_duckstation_exe_at("", &launcher_a).is_none());
        assert!(resolve_duckstation_exe_at("MZ-placeholder", &launcher_a).is_none());

        // A user-selected copy anywhere else is preserved as absolute.
        let external = root.join("D-drive-style").join("DuckStation-Custom");
        fs::create_dir_all(&external).unwrap();
        let ext_exe = external.join("duckstation.exe");
        fs::write(&ext_exe, b"MZ-placeholder").unwrap();
        let abs = encode_duckstation_exe_at(&ext_exe, &launcher_a);
        assert!(Path::new(&abs).is_absolute());
        assert_eq!(resolve_duckstation_exe_at(&abs, &launcher_b).unwrap(), canonical_clean(&ext_exe));
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod chat_time_tests {
    use super::*;

    #[test]
    fn parses_utc_and_offset_rfc3339_to_same_instant() {
        assert_eq!(parse_rfc3339_seconds("1970-01-01T00:00:00Z"), Some(0));
        let utc = parse_rfc3339_seconds("2026-12-27T10:30:45.123456789Z").unwrap();
        let plus8 = parse_rfc3339_seconds("2026-12-27T18:30:45+08:00").unwrap();
        assert_eq!(utc, plus8);
        assert_eq!(parse_rfc3339_seconds("not-a-time"), None);
        let label = format_chat_time("2026-12-27T10:30:45.123456789Z");
        assert_eq!(label.len(), 8);
        assert_eq!(&label[2..3], ":");
        assert_eq!(&label[5..6], ":");
        assert!(label.chars().filter(|c| *c != ':').all(|c| c.is_ascii_digit()));
        assert_eq!(format_chat_time("invalid"), "--:--:--");
    }
}
