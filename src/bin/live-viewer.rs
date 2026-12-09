//! Recipient executable: one adjacent profile, no login and no MediaMTX dependency.
use clap::Parser;
use p2p_file::{net::NetworkFamilies, node::products::live};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Veytrane Live · 观看端，连接后自动打开浏览器")]
struct Args {
    /// Default: live-viewer.json next to this executable.
    #[arg(long)]
    profile: Option<PathBuf>,
    /// For automated tests or machines without a desktop.
    #[arg(long)]
    no_browser: bool,
    #[arg(long)]
    loopback_test: bool,
    /// IP address family for peer connections.
    #[arg(long, value_enum, default_value = "dual-stack")]
    ip_family: NetworkFamilies,
    /// Separate local identity directory for isolated tests.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Create a private, bounded UDP/PUNCH JSONL diagnostic file.
    #[arg(long, value_name = "PATH")]
    diagnostic_log: Option<PathBuf>,
    /// Stop diagnostic writes after this many seconds (default: 90, maximum: 3600).
    #[arg(
        long,
        value_name = "SECONDS",
        requires = "diagnostic_log"
    )]
    diagnostic_seconds: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if let Some(path) = args.diagnostic_log.as_deref() {
        let seconds = args.diagnostic_seconds.unwrap_or(90);
        p2p_file::transport::diagnostic::configure(path, seconds)?;
        p2p_file::transport::diagnostic::startup(seconds);
    }
    let profile = match args.profile {
        Some(path) => path,
        None => std::env::current_exe()?.with_file_name("live-viewer.json"),
    };
    let result = live::run_viewer(
        &profile,
        args.data_dir.map(std::path::absolute).transpose()?,
        !args.no_browser,
        args.loopback_test,
        args.ip_family,
    )
    .await;
    p2p_file::transport::diagnostic::live_exit(result.is_ok());
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_family_accepts_ipv4_only_and_defaults_to_dual_stack() {
        let args = Args::try_parse_from(["live-viewer"]).unwrap();
        assert_eq!(args.ip_family, NetworkFamilies::DualStack);
        let args = Args::try_parse_from(["live-viewer", "--ip-family", "ipv4-only"]).unwrap();
        assert_eq!(args.ip_family, NetworkFamilies::Ipv4Only);
    }
}
