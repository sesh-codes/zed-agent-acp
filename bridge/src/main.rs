//! Runs Zed's own agent as an ACP agent (https://agentclientprotocol.com) over stdin and stdout,
//! outside Zed. Not made or endorsed by Zed Industries.

mod app;
mod rpc;
mod server;
mod session;

use std::sync::Arc;

fn main() {
    // Zed's sandbox and shell environment run this program again to do their part.
    sandbox::run_sandbox_launcher_if_invoked();
    #[cfg(target_os = "linux")]
    sandbox_linux::run_hidden_entrypoint_if_invoked();

    match std::env::args().nth(1).as_deref() {
        Some("--printenv") => return util::shell_env::print_env(),
        Some("--version") => {
            println!(
                "zed-agent-acp {} (Zed {})",
                env!("CARGO_PKG_VERSION"),
                env!("ZED_PKG_VERSION")
            );
            return;
        }
        Some(argument) => {
            eprintln!("Unknown argument {argument}. This speaks ACP on stdin and stdout.");
            std::process::exit(2);
        }
        None => {}
    }
    #[cfg(unix)]
    util::prevent_root_execution();
    env_logger::init();

    let (lines, incoming) = rpc::connect();
    gpui_platform::headless()
        .with_http_client(Arc::new(reqwest_client::ReqwestClient::new()))
        .run(move |cx| {
            let state = app::init(cx);
            server::run(state, lines, incoming, cx);
        });
}
