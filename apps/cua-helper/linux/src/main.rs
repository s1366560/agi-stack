//! Linux helper process. Other platforms have their own native entry points.
#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    agistack_cua_helper::run()
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Build the Linux helper for a Linux target.");
    std::process::exit(2);
}
