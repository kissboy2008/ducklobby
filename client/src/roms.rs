use std::fs;
use std::path::Path;

/// Single-file disc images DuckStation can launch directly and the host can
/// stream as one file. Multi-track cue/bin sets stay usable by placing a
/// merged .chd/.iso/.img/.pbp in the roms folder.
pub const ROM_EXTENSIONS: &[&str] = &["chd", "iso", "img", "pbp"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalRom {
    /// Basename inside <duckstation>/roms, also sent in the launch ticket.
    pub file: String,
    /// Display name derived from the filename stem.
    pub title: String,
    /// Game serial (filename stem, e.g. SLPS-01110). No server-side catalogue.
    pub serial: String,
    pub size: u64,
}

pub fn format_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

pub fn is_safe_rom_name(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 120 || name != name.trim() {
        return false;
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') || name.contains("..") {
        return false;
    }
    if name.chars().any(|c| c < '\u{20}' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*')) {
        return false;
    }
    let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    ROM_EXTENSIONS.contains(&ext.as_str())
}

/// Scans only the direct children of <duckstation_dir>/roms. Metadata-only:
/// large images are never hashed during startup.
pub fn scan_roms(duckstation_dir: &Path) -> Vec<LocalRom> {
    let dir = duckstation_dir.join("roms");
    let Ok(read) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let Some(file) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if !is_safe_rom_name(&file) {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or(&file).trim().to_string();
        if stem.is_empty() {
            continue;
        }
        out.push(LocalRom { serial: stem.clone(), title: stem, file, size: meta.len() });
    }
    out.sort_by(|a, b| a.serial.to_ascii_lowercase().cmp(&b.serial.to_ascii_lowercase()).then(a.file.cmp(&b.file)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn scans_supported_single_file_images_and_ignores_sidecars() {
        let root = std::env::temp_dir().join(format!("ducklobby-roms-test-{}", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let roms = root.join("roms");
        fs::create_dir_all(&roms).unwrap();
        fs::write(roms.join("SLPS-01110.chd"), b"disc-image").unwrap();
        fs::write(roms.join("SLUS-00001.ISO"), b"iso-image").unwrap();
        fs::write(roms.join("notes.txt"), b"ignore").unwrap();
        fs::write(roms.join("empty.chd"), b"").unwrap();
        fs::create_dir(roms.join("folder.chd")).unwrap();
        let got = scan_roms(&root);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].file, "SLPS-01110.chd");
        assert_eq!(got[0].serial, "SLPS-01110");
        assert_eq!(got[1].file, "SLUS-00001.ISO");
        assert!(!is_safe_rom_name("../SLPS-01110.chd"));
        assert!(!is_safe_rom_name("bad.cue"));
        let _ = fs::remove_dir_all(&root);
    }
}
