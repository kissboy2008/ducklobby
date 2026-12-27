fn main() {
    // GNU targets default to the console subsystem. The launcher is a GUI
    // app: without this, an elevated relaunch allocates a black console window.
    println!("cargo:rustc-link-arg-bins=-mwindows");
}
