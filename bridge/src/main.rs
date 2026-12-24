//! Runs Zed's own agent as an ACP agent (https://agentclientprotocol.com) over stdin and stdout,
//! outside Zed. Not made or endorsed by Zed Industries.

mod app;
mod login;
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
        Some("--sign-in" | "--sign-out") | None => {}
        Some(argument) => {
            eprintln!(
                "Unknown argument {argument}. This speaks ACP on stdin and stdout. It also takes \
                 --sign-in and --sign-out, for your Zed account, and --version."
            );
            std::process::exit(2);
        }
    }
    #[cfg(unix)]
    util::prevent_root_execution();
    env_logger::init();

    let headless =
        gpui_platform::headless().with_http_client(Arc::new(reqwest_client::ReqwestClient::new()));
    match std::env::args().nth(1).as_deref() {
        Some("--sign-in") => headless.run(|cx| in_terminal(cx, true)),
        Some("--sign-out") => headless.run(|cx| in_terminal(cx, false)),
        _ => {
            let (lines, incoming) = rpc::connect();
            headless.run(move |cx| {
                let state = app::init(cx);
                server::run(state, lines, incoming, cx);
            });
        }
    }
}

/// `--sign-in` and `--sign-out`, for a person at a terminal or a client that runs one for them.
fn in_terminal(cx: &mut gpui::App, signs_in: bool) {
    let state = app::init(cx);
    cx.spawn(async move |cx| {
        let result = if signs_in {
            sign_in(&state, cx).await
        } else {
            let result = login::sign_out(&state.client, cx).await;
            result.map(|()| println!("Signed out of Zed here. Zed itself is as it was."))
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    })
    .detach();
}

async fn sign_in(state: &app::AppState, cx: &mut gpui::AsyncApp) -> anyhow::Result<()> {
    let (client, users) = (&state.client, &state.user_store);
    let already = login::resume(client, users, cx).await?;
    if !already {
        let show = |page: &str| {
            println!("To use Zed's hosted models, sign in to Zed on this page:\n\n  {page}\n");
            println!("Waiting for you to finish there...");
            // Over SSH the browser would open where nobody is.
            if std::env::var_os("SSH_CONNECTION").is_none() {
                login::open_in_browser(page);
            }
        };
        login::sign_in(client, users, show, cx).await?;
    }
    let account = cx
        .update(|cx| login::account(client, users, cx))
        .ok_or_else(|| anyhow::anyhow!("Zed didn't say whose account it is. Try again."))?;
    let (name, plan) = (&account.name, account.plan_name());
    if already {
        println!(
            "Already signed in to Zed as {name} ({plan}). To change that, use --sign-out first."
        );
    } else {
        println!("Signed in to Zed as {name} ({plan}).");
    }
    if !account.has_models() {
        println!("This plan doesn't include Zed's hosted models.");
    }
    Ok(())
}
