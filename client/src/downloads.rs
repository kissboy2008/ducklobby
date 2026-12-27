use crate::{DownloadManifest, NetEvent, APP_VERSION};
use reqwest::blocking::Client;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub kind: String,
    pub label: String,
    pub downloaded: u64,
    pub total: u64,
    pub speed_bps: f64,
}

#[derive(Clone, Debug)]
pub struct DownloadDone {
    pub kind: String,
    pub label: String,
    pub path: PathBuf,
    pub bytes: u64,
}

pub fn version_tuple(v: &str) -> (u64, u64, u64) {
    let mut out = [0u64; 3];
    for (i, part) in v.trim().trim_start_matches('v').split('.').take(3).enumerate() {
        out[i] = part.parse::<u64>().unwrap_or(0);
    }
    (out[0], out[1], out[2])
}

pub fn is_newer(remote: &str, current: &str) -> bool {
    version_tuple(remote) > version_tuple(current)
}

pub fn format_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

pub fn fetch_manifest(base: &str, tx: Sender<NetEvent>) {
    let base = base.to_string();
    std::thread::spawn(move || {
        let result = (|| -> Result<DownloadManifest, String> {
            let client = Client::builder()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(15))
                .user_agent(format!("DuckLobby/{APP_VERSION} (Windows)"))
                .build()
                .map_err(|e| format!("初始化下载客户端失败：{e}"))?;
            let url = format!("{}/downloads/manifest.json", base.trim_end_matches('/'));
            let resp = client.get(&url).send().map_err(|e| format!("读取下载清单失败：{e}"))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(format!("下载清单返回 HTTP {}", status.as_u16()));
            }
            resp.json::<DownloadManifest>().map_err(|e| format!("下载清单解析失败：{e}"))
        })();
        let _ = tx.send(NetEvent::Manifest(result));
    });
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("无法打开已下载文件校验：{e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("校验读取失败：{e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

/// Download a release asset with HTTP Range resume, progress events, exact
/// size check and SHA-256 verification. A partial `.part` survives errors so
/// the next click/app start continues instead of re-downloading at 3 Mbps.
pub fn spawn_download(
    base: String,
    kind: String,
    label: String,
    url_path: String,
    dest: PathBuf,
    expected_size: u64,
    expected_sha256: String,
    tx: Sender<NetEvent>,
) {
    std::thread::spawn(move || {
        let result = download_asset(&base, &kind, &label, &url_path, &dest, expected_size, &expected_sha256, &tx);
        let _ = tx.send(NetEvent::DownloadDone { kind, label, result });
    });
}

#[allow(clippy::too_many_arguments)]
fn download_asset(
    base: &str,
    kind: &str,
    label: &str,
    url_path: &str,
    dest: &Path,
    expected_size: u64,
    expected_sha256: &str,
    tx: &Sender<NetEvent>,
) -> Result<DownloadDone, String> {
    if expected_size == 0 || expected_sha256.len() != 64 {
        return Err("下载清单中的大小或校验值无效".into());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let part = part_path(dest);
    let mut offset = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if offset > expected_size {
        let _ = fs::remove_file(&part);
        offset = 0;
    }
    let url = if url_path.starts_with("http://") || url_path.starts_with("https://") {
        url_path.to_string()
    } else {
        format!("{}{}", base.trim_end_matches('/'), url_path)
    };
    let progress = |downloaded: u64, speed: f64| {
        let _ = tx.send(NetEvent::DownloadProgress(DownloadProgress {
            kind: kind.to_string(),
            label: label.to_string(),
            downloaded,
            total: expected_size,
            speed_bps: speed,
        }));
    };
    progress(offset, 0.0);

    if offset < expected_size {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(None)
            .user_agent(format!("DuckLobby/{APP_VERSION} (Windows)"))
            .build()
            .map_err(|e| format!("初始化下载连接失败：{e}"))?;
        let mut req = client.get(&url);
        if offset > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={offset}-"));
        }
        let mut resp = req.send().map_err(|e| format!("连接下载服务器失败：{e}（已下载 {offset} 字节，重试会续传）"))?;
        let status = resp.status();
        let mut file = if offset > 0 && status.as_u16() == 206 {
            OpenOptions::new().append(true).open(&part).map_err(|e| format!("打开续传分片失败：{e}"))?
        } else if status.is_success() {
            // Server ignored Range or this is a fresh download: start at zero.
            offset = 0;
            File::create(&part).map_err(|e| format!("创建下载分片失败：{e}"))?
        } else {
            return Err(format!("下载服务器返回 HTTP {}（已下载 {offset} 字节，可重试续传）", status.as_u16()));
        };
        let started = Instant::now();
        let mut last_emit = Instant::now();
        let base_offset = offset;
        let mut downloaded = offset;
        let mut buf = vec![0u8; 128 * 1024];
        loop {
            let n = match resp.read(&mut buf) {
                Ok(n) => n,
                Err(e) => return Err(format!("下载中断：{e}（已保存 {downloaded} 字节，重试会续传）")),
            };
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n]).map_err(|e| format!("写入下载分片失败：{e}"))?;
            downloaded += n as u64;
            if downloaded > expected_size {
                let _ = fs::remove_file(&part);
                return Err("下载数据超过清单大小，已丢弃分片".into());
            }
            if last_emit.elapsed() >= Duration::from_millis(250) {
                let secs = started.elapsed().as_secs_f64().max(0.001);
                progress(downloaded, (downloaded - base_offset) as f64 / secs);
                last_emit = Instant::now();
            }
        }
        file.flush().ok();
        let _ = file.sync_all();
        drop(file);
        if downloaded != expected_size {
            return Err(format!(
                "下载不完整：{}/{} 字节（分片已保留，重试会从断点续传）",
                downloaded,
                expected_size
            ));
        }
    }

    progress(expected_size, 0.0);
    let actual = sha256_file(&part)?;
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        let _ = fs::remove_file(&part);
        return Err(format!("SHA-256 校验失败：期望 {expected_sha256}，实际 {actual}；分片已丢弃，请重新下载"));
    }
    if dest.exists() {
        let _ = fs::remove_file(dest);
    }
    fs::rename(&part, dest).map_err(|e| format!("下载已完成但保存到目标路径失败：{e}"))?;
    Ok(DownloadDone { kind: kind.to_string(), label: label.to_string(), path: dest.to_path_buf(), bytes: expected_size })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare_is_numeric() {
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("v0.6.1", "0.6.0"));
        assert!(!is_newer("0.6.0", "0.6.0"));
        assert!(!is_newer("0.5.9", "0.6.0"));
    }

    #[test]
    fn sha256_known_vector() {
        let h = Sha256::digest(b"abc");
        assert_eq!(format!("{:x}", h), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

}
