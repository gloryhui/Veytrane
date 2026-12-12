//! Recipient executable: one adjacent profile, no login and no MediaMTX dependency.
use clap::Parser;
use p2p_file::{
    net::NetworkFamilies, node::products::live, transport::diagnostic::options::Options,
};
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
    #[arg(long, value_enum, default_value = "dual-stack")]
    ip_family: NetworkFamilies,
    /// Separate local identity directory for isolated tests.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    #[command(flatten)]
    diagnostic: Options,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let profile = match args.profile {
        Some(path) => path,
        None => std::env::current_exe()?.with_file_name("live-viewer.json"),
    };
    let _capture = args.diagnostic.install()?;
    live::run_viewer(
        &profile,
        args.data_dir.map(std::path::absolute).transpose()?,
        !args.no_browser,
        args.loopback_test,
        args.ip_family,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_family_defaults_to_dual_stack_and_accepts_all_modes() {
        let args = Args::try_parse_from(["live-viewer"]).unwrap();
        assert_eq!(args.ip_family, NetworkFamilies::DualStack);
        for (value, expected) in [
            ("dual-stack", NetworkFamilies::DualStack),
            ("ipv4-only", NetworkFamilies::Ipv4Only),
            ("ipv6-only", NetworkFamilies::Ipv6Only),
        ] {
            let args = Args::try_parse_from(["live-viewer", "--ip-family", value]).unwrap();
            assert_eq!(args.ip_family, expected, "{value}");
        }
    }
}
