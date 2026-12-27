use std::path::PathBuf;
use std::process::Command;

fn main() {
    // GNU targets default to the console subsystem. The launcher is a GUI
    // app: without this, an elevated relaunch allocates a black console window.
    println!("cargo:rustc-link-arg-bins=-mwindows");
    println!("cargo:rerun-if-changed=assets/app-icon.rc");
    println!("cargo:rerun-if-changed=assets/app-icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("manifest dir"));
        let out = PathBuf::from(std::env::var("OUT_DIR").expect("out dir")).join("ducklobby-icon-resource.o");
        let windres = std::env::var("WINDRES").unwrap_or_else(|_| "windres".to_string());
        let status = Command::new(&windres)
            .current_dir(manifest.join("assets"))
            .args(["--input", "app-icon.rc", "--output-format=coff", "--target=pe-x86-64", "--output"])
            .arg(&out)
            .status()
            .unwrap_or_else(|e| panic!("failed to launch {windres}: {e}"));
        assert!(status.success(), "windres failed to compile app-icon.rc");
        println!("cargo:rustc-link-arg-bins={}", out.display());
    }
}
