//! No profile, database, plugin backend or desktop wiring in the packaging CLI.
#[tokio::main]
async fn main() -> Result<(), std::io::Error> {
    // Match the host when Cargo unifies TLS providers across the workspace.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let start = usize::from(args.first().is_some_and(|s| s == "plugin"));
    agistack_plugin_cli::run(&args[start..])
        .await
        .map_err(std::io::Error::other)
}
