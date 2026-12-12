//! Fixed, console-based client: no CLI configuration, Web UI or management IPC.
use p2p_file::transport::diagnostic::options::Options;

#[tokio::main]
async fn main() {
    if std::env::args_os().len() != 1 {
        eprintln!("此专用版不接受配置参数。请直接双击 Start-Sub2API.bat。");
        std::process::exit(2);
    }
    let capture = match Options::from_environment().and_then(|options| options.install()) {
        Ok(capture) => capture,
        Err(error) => {
            eprintln!("诊断配置无效：{error}");
            std::process::exit(1);
        }
    };
    let profile = include_str!(concat!(env!("OUT_DIR"), "/sub2api-profile.json"));
    let result = p2p_file::node::products::sub2api::run_client(profile).await;
    drop(capture);
    if let Err(error) = result {
        eprintln!("连接程序已停止：{error}");
        std::process::exit(1);
    }
}
