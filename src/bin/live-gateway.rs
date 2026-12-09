//! Isolated broadcaster gateway. MediaMTX remains an unmodified external process.
use clap::Parser;
use p2p_file::{net::NetworkFamilies, node::products::live};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Veytrane Live · 主播端网关（配合官方 MediaMTX）")]
struct Args {
    #[arg(long)]
    data_dir: PathBuf,
    /// Create a new identity and viewer profile. Never overwrites existing files.
    #[arg(long)]
    init: bool,
    #[arg(long, required_if_eq("init", "true"))]
    signal_server: Option<String>,
    #[arg(long)]
    relay_server: Option<String>,
    /// Isolated same-machine test only: no STUN, include loopback candidates.
    #[arg(long)]
    loopback_test: bool,
    /// IP address family for peer connections.
    #[arg(long, value_enum, default_value = "dual-stack")]
    ip_family: NetworkFamilies,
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
    let root = std::path::absolute(args.data_dir)?;
    if let Some(path) = args.diagnostic_log.as_deref() {
        let seconds = args.diagnostic_seconds.unwrap_or(90);
        p2p_file::transport::diagnostic::configure(path, seconds)?;
        p2p_file::transport::diagnostic::startup(seconds);
    }
    if args.init {
        live::initialize_gateway(
            &root,
            args.signal_server.ok_or("--signal-server is required")?,
            args.relay_server,
        )?;
        println!(
            "已生成独立直播身份。朋友使用：{}",
            root.join("live-viewer.json").display()
        );
        return Ok(());
    }
    let result = live::run_gateway(&root, args.loopback_test, args.ip_family).await;
    p2p_file::transport::diagnostic::live_exit(result.is_ok());
    result?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_family_accepts_ipv4_only_and_defaults_to_dual_stack() {
        let args = Args::try_parse_from(["live-gateway", "--data-dir", "."]).unwrap();
        assert_eq!(args.ip_family, NetworkFamilies::DualStack);
        let args = Args::try_parse_from([
            "live-gateway",
            "--data-dir",
            ".",
            "--ip-family",
            "ipv4-only",
        ])
        .unwrap();
        assert_eq!(args.ip_family, NetworkFamilies::Ipv4Only);
    }
}
