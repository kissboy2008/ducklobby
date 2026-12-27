//! Host-to-guest ROM transfer over the EasyTier virtual LAN.
//! The lobby only publishes (host virtual IP, TCP port). File bytes never touch
//! the Go backend or the Aliyun download directory.

use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use crate::NetEvent;

pub const MAGIC: &[u8; 8] = b"DLROM001";
const MAX_ROM_BYTES: u64 = 128 * 1024 * 1024 * 1024;
const CHUNK: usize = 256 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ShareSnapshot {
    pub ready: bool,
    pub fatal_error: Option<String>,
    pub active: bool,
    pub clients_served: u64,
    pub bytes_sent: u64,
    pub last_client_error: Option<String>,
    pub sha256: String,
}

pub struct ShareHandle {
    pub port: u16,
    pub file: String,
    pub size: u64,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<ShareSnapshot>>,
    join: Option<JoinHandle<()>>,
}

impl ShareHandle {
    pub fn snapshot(&self) -> ShareSnapshot {
        self.state.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl Drop for ShareHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_millis(80));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut f = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

fn write_meta(stream: &mut TcpStream, file: &str, size: u64, sha: &str) -> io::Result<()> {
    let name = file.as_bytes();
    if name.len() > u16::MAX as usize || sha.len() != 64 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "metadata too large"));
    }
    stream.write_all(MAGIC)?;
    stream.write_all(&(name.len() as u16).to_le_bytes())?;
    stream.write_all(name)?;
    stream.write_all(&size.to_le_bytes())?;
    stream.write_all(sha.as_bytes())?;
    stream.flush()
}

fn serve_client(mut stream: TcpStream, path: &Path, file: &str, size: u64, sha: &str) -> io::Result<()> {
    // Accepted sockets inherit non-blocking mode on Windows; switch back to
    // blocking writes for the duration of the stream.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(20))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(60))).ok();
    write_meta(&mut stream, file, size, sha)?;
    let mut off = [0u8; 8];
    stream.read_exact(&mut off)?;
    let offset = u64::from_le_bytes(off);
    if offset > size {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "offset beyond file"));
    }
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; CHUNK];
    let mut left = size - offset;
    while left > 0 {
        let want = left.min(CHUNK as u64) as usize;
        let n = f.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "source ROM changed while serving"));
        }
        stream.write_all(&buf[..n])?;
        left -= n as u64;
    }
    stream.flush()
}

/// Binds to the host's EasyTier address on an OS-assigned port, hashes the
/// selected image, then serves only that file with resumable offset requests.
pub fn start_share(bind_ip: IpAddr, path: PathBuf, file: String, size: u64) -> io::Result<ShareHandle> {
    let listener = TcpListener::bind(SocketAddr::new(bind_ip, 0))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(ShareSnapshot::default()));
    let th_stop = stop.clone();
    let th_state = state.clone();
    let th_file = file.clone();
    let join = thread::spawn(move || {
        let sha = match sha256_file(&path) {
            Ok(v) => v,
            Err(e) => {
                if let Ok(mut s) = th_state.lock() {
                    s.fatal_error = Some(format!("读取待分享 ROM 失败：{e}"));
                }
                return;
            }
        };
        if let Ok(mut s) = th_state.lock() {
            s.ready = true;
            s.sha256 = sha.clone();
        }
        while !th_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _peer)) => {
                    if let Ok(mut s) = th_state.lock() {
                        s.active = true;
                        s.last_client_error = None;
                    }
                    let before = th_state.lock().map(|s| s.bytes_sent).unwrap_or(0);
                    let result = serve_client(stream, &path, &th_file, size, &sha);
                    if let Ok(mut s) = th_state.lock() {
                        s.active = false;
                        if result.is_ok() {
                            s.clients_served += 1;
                            s.bytes_sent = s.bytes_sent.max(before).saturating_add(size);
                        } else if let Err(e) = result {
                            s.last_client_error = Some(e.to_string());
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(25)),
                Err(_) => thread::sleep(Duration::from_millis(60)),
            }
        }
    });
    Ok(ShareHandle { port, file, size, stop, state, join: Some(join) })
}

#[derive(Clone, Debug)]
pub struct TransferProgress {
    pub file: String,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: f64,
}

#[derive(Debug)]
pub enum TransferEvent {
    Progress(TransferProgress),
    Done { file: String, result: Result<String, String> },
}

pub fn spawn_download(host: String, port: u16, expected_file: String, roms_dir: PathBuf, tx: Sender<NetEvent>) {
    thread::spawn(move || {
        let file_for_done = expected_file.clone();
        let res = download_inner(&host, port, &expected_file, &roms_dir, &tx).map(|p| p.to_string_lossy().to_string());
        if let Err(e) = &res {
            let _ = fs::remove_file(roms_dir.join(format!("{expected_file}.part")).with_extension("part.tmp"));
            let _ = e;
        }
        let _ = tx.send(NetEvent::RomTransfer(TransferEvent::Done { file: file_for_done, result: res }));
    });
}

fn download_inner(host: &str, port: u16, expected_file: &str, roms_dir: &Path, tx: &Sender<NetEvent>) -> Result<PathBuf, String> {
    if !crate::roms::is_safe_rom_name(expected_file) {
        return Err("房间 ROM 文件名不合法".into());
    }
    let ip: IpAddr = host.parse().map_err(|_| format!("房主虚拟地址无效：{host}"))?;
    let addr = SocketAddr::new(ip, port);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(8))
        .map_err(|e| format!("连接房主 {addr} 失败：{e}"))?;
    stream.set_nodelay(true).ok();
    stream.set_read_timeout(Some(Duration::from_secs(35))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(20))).ok();

    let mut magic = [0u8; 8];
    stream.read_exact(&mut magic).map_err(|e| format!("读取直传握手失败：{e}"))?;
    if &magic != MAGIC {
        return Err("对方不是新版大厅的 ROM 直传服务".into());
    }
    let mut nl = [0u8; 2];
    stream.read_exact(&mut nl).map_err(|e| format!("读取文件名长度失败：{e}"))?;
    let mut nb = vec![0u8; u16::from_le_bytes(nl) as usize];
    stream.read_exact(&mut nb).map_err(|e| format!("读取文件名失败：{e}"))?;
    let remote_name = String::from_utf8(nb).map_err(|_| "房主文件名不是 UTF-8".to_string())?;
    if remote_name != expected_file {
        return Err(format!("房主分享的是 {remote_name}，不是本房需要的 {expected_file}"));
    }
    let mut sz = [0u8; 8];
    stream.read_exact(&mut sz).map_err(|e| format!("读取 ROM 大小失败：{e}"))?;
    let size = u64::from_le_bytes(sz);
    if size == 0 || size > MAX_ROM_BYTES {
        return Err(format!("房主 ROM 大小异常：{size} 字节"));
    }
    let mut sha_buf = [0u8; 64];
    stream.read_exact(&mut sha_buf).map_err(|e| format!("读取 SHA-256 失败：{e}"))?;
    let expected_sha = std::str::from_utf8(&sha_buf).map_err(|_| "房主 SHA-256 不是 ASCII".to_string())?.to_ascii_lowercase();
    if expected_sha.len() != 64 || !expected_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("房主返回的 SHA-256 格式无效".into());
    }
    fs::create_dir_all(roms_dir).map_err(|e| format!("创建 roms 目录失败：{e}"))?;
    let final_path = roms_dir.join(expected_file);
    if let Ok(m) = fs::metadata(&final_path) {
        if m.len() == size {
            return Ok(final_path);
        }
    }
    let part_path = roms_dir.join(format!("{expected_file}.part"));
    let mut hasher = Sha256::new();
    let mut existing = 0u64;
    if let Ok(m) = fs::metadata(&part_path) {
        if m.len() <= size {
            existing = m.len();
            if existing > 0 {
                let mut old = File::open(&part_path).map_err(|e| format!("读取未完成文件失败：{e}"))?;
                let mut b = vec![0u8; CHUNK];
                let mut left = existing;
                while left > 0 {
                    let want = left.min(CHUNK as u64) as usize;
                    let n = old.read(&mut b[..want]).map_err(|e| format!("校验未完成文件失败：{e}"))?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&b[..n]);
                    left -= n as u64;
                }
                existing -= left;
            }
        } else {
            let _ = fs::remove_file(&part_path);
        }
    }
    stream.write_all(&existing.to_le_bytes()).map_err(|e| format!("发送续传偏移失败：{e}"))?;
    stream.flush().ok();
    let mut out = OpenOptions::new().create(true).read(true).write(true).open(&part_path).map_err(|e| format!("打开 {} 失败：{e}", part_path.display()))?;
    out.set_len(existing).map_err(|e| format!("截断续传文件失败：{e}"))?;
    out.seek(SeekFrom::Start(existing)).map_err(|e| format!("定位续传文件失败：{e}"))?;

    let mut buf = vec![0u8; CHUNK];
    let mut downloaded = existing;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let _ = tx.send(NetEvent::RomTransfer(TransferEvent::Progress(TransferProgress { file: expected_file.to_string(), downloaded, total: size, speed_bps: 0.0 })));
    while downloaded < size {
        let want = (size - downloaded).min(CHUNK as u64) as usize;
        let n = stream.read(&mut buf[..want]).map_err(|e| format!("传输中断，已保留 .part 可续传：{e}"))?;
        if n == 0 {
            return Err("房主提前断开连接，已保留 .part 可续传".into());
        }
        out.write_all(&buf[..n]).map_err(|e| format!("写入 {} 失败：{e}", part_path.display()))?;
        hasher.update(&buf[..n]);
        downloaded += n as u64;
        if last_emit.elapsed() >= Duration::from_millis(120) || downloaded == size {
            let speed = if started.elapsed().as_secs_f64() > 0.001 { (downloaded - existing).max(0) as f64 / started.elapsed().as_secs_f64() } else { 0.0 };
            let _ = tx.send(NetEvent::RomTransfer(TransferEvent::Progress(TransferProgress { file: expected_file.to_string(), downloaded, total: size, speed_bps: speed })));
            last_emit = Instant::now();
        }
    }
    out.flush().map_err(|e| format!("刷新下载文件失败：{e}"))?;
    out.sync_all().ok();
    drop(out);
    let actual_sha = to_hex(&hasher.finalize());
    if actual_sha != expected_sha {
        let _ = fs::remove_file(&part_path);
        return Err(format!("SHA-256 校验失败：期望 {expected_sha}，实际 {actual_sha}；已删除损坏文件"));
    }
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| format!("校验通过但落盘改名失败：{e}"))?;
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn direct_transfer_resumes_and_verifies_sha256() {
        let root = std::env::temp_dir().join(format!("ducklobby-xfer-test-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let src_dir = root.join("host");
        let dst_dir = root.join("guest");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let src = src_dir.join("SLPS-01110.chd");
        let data: Vec<u8> = (0..(2 * 1024 * 1024 + 12345)).map(|i| ((i * 31 + i / 251) % 251) as u8).collect();
        fs::write(&src, &data).unwrap();
        let expected = sha256_file(&src).unwrap();
        // Simulate an interrupted earlier attempt: guest already has first 700000 bytes.
        fs::write(dst_dir.join("SLPS-01110.chd.part"), &data[..700000]).unwrap();
        let share = start_share(IpAddr::V4(Ipv4Addr::LOCALHOST), src.clone(), "SLPS-01110.chd".into(), data.len() as u64).unwrap();
        let (tx, rx) = mpsc::channel();
        spawn_download("127.0.0.1".into(), share.port, "SLPS-01110.chd".into(), dst_dir.clone(), tx);
        let mut done = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(NetEvent::RomTransfer(TransferEvent::Progress(p))) => assert!(p.downloaded <= p.total),
                Ok(NetEvent::RomTransfer(TransferEvent::Done { result, .. })) => { done = Some(result); break; }
                Err(_) => break,
                _ => {}
            }
        }
        let path = done.expect("download event").expect("transfer should verify and finish");
        assert_eq!(fs::read(path).unwrap(), data);
        assert_eq!(sha256_file(&dst_dir.join("SLPS-01110.chd")).unwrap(), expected);
        assert!(!dst_dir.join("SLPS-01110.chd.part").exists());
        drop(share);
        let _ = fs::remove_dir_all(&root);
    }
}
