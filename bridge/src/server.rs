//! Answers the client's requests.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use acp_thread::{AcpThread, AgentConnection as _};
use agent::{NativeAgent, NativeAgentConnection, Templates, ThreadStore};
use agent_client_protocol::v2::schema as acp_v2;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow};
use futures::future::{FutureExt as _, Shared};
use gpui::{App, AppContext as _, AsyncApp, Entity, Task};
use language_model::{LanguageModelProviderId, LanguageModelRegistry, ZED_CLOUD_PROVIDER_ID};
use project::Project;
use serde_json::{Map, Value, json};
use settings::Settings as _;
use util::path_list::PathList;

use crate::app::{self, AppState};
use crate::login;
use crate::rpc::{Incoming, Lines, Peer, RpcError};
use crate::session::Session;

/// How long lists of models may take, once every key has been looked for.
const MODEL_WAIT: Duration = Duration::from_secs(10);
/// How long looking for keys may take: macOS may be asking the person whether to allow it.
const SIGN_IN_WAIT: Duration = Duration::from_secs(300);
/// The one way to sign in, to a Zed account.
const SIGN_IN_METHOD: &str = "zed-account";
/// How long it waits for a folder's files to be listed. A huge one goes on without.
const SCAN_WAIT: Duration = Duration::from_secs(5);

struct Server {
    state: Arc<AppState>,
    peer: Peer,
    agent: Rc<NativeAgentConnection>,
    threads: Entity<ThreadStore>,
    sessions: RefCell<HashMap<String, Rc<Session>>>,
    /// MCP servers the client gave, by name, as Zed's settings put them.
    servers: RefCell<Map<String, Value>>,
    asks_forms: Cell<bool>,
    signed_in: Shared<Task<()>>,
    /// One look at the Zed login at a time.
    account: futures::lock::Mutex<()>,
    /// What `auth/status` said last.
    told: RefCell<Value>,
}

pub fn run(
    state: Arc<AppState>,
    lines: std::sync::mpsc::Sender<String>,
    incoming: Lines,
    cx: &mut App,
) {
    let threads = ThreadStore::try_global(cx).unwrap_or_else(|| cx.new(ThreadStore::new));
    let agent = NativeAgent::new(threads.clone(), Templates::new(), state.fs.clone(), cx);
    // Every provider looks for its key: in the environment, then where Zed keeps them.
    let sign_ins: Vec<_> = LanguageModelRegistry::global(cx)
        .read(cx)
        .providers()
        .iter()
        .map(|provider| provider.authenticate(cx))
        .collect();
    let signed_in = cx
        .spawn(async move |_| {
            futures::future::join_all(sign_ins).await;
        })
        .shared();
    let server = Rc::new(Server {
        state,
        peer: Peer::new(lines),
        agent: Rc::new(NativeAgentConnection(agent)),
        threads,
        sessions: RefCell::default(),
        servers: RefCell::default(),
        asks_forms: Cell::new(false),
        signed_in,
        account: Default::default(),
        told: RefCell::default(),
    });

    cx.spawn(async move |cx| {
        while let Ok(message) = incoming.incoming.recv().await {
            match server.peer.read(message) {
                Some(Incoming::Request { id, method, params }) => {
                    let server = server.clone();
                    cx.spawn(async move |cx| {
                        let result = server.answer(&id, &method, params, cx).await;
                        if let Some(result) = result.transpose() {
                            server.peer.respond(id, result);
                        }
                    })
                    .detach();
                }
                Some(Incoming::Notification { method, params }) => {
                    if method == "session/cancel" {
                        server.cancel(&params, cx);
                    }
                }
                None => {}
            }
        }
        server.leave(cx).await;
    })
    .detach();
}

impl Server {
    /// `None` when the answer has gone out already.
    async fn answer(
        self: &Rc<Self>,
        id: &Value,
        method: &str,
        params: Value,
        cx: &mut AsyncApp,
    ) -> Result<Option<Value>, RpcError> {
        match method {
            "initialize" => {
                self.asks_forms
                    .set(params["clientCapabilities"]["elicitation"].is_object());
                let mut sign_in = json!({
                    "id": SIGN_IN_METHOD, "name": "Zed account",
                    "description": "For Zed's hosted models, with a Zed plan that has them",
                });
                // A client that runs it in a terminal can show the page on another machine.
                if params["clientCapabilities"]["auth"]["terminal"] == true {
                    sign_in["type"] = "terminal".into();
                    sign_in["args"] = json!(["--sign-in"]);
                }
                Ok(Some(json!({
                    "protocolVersion": 1,
                    "agentInfo": {
                        "name": "zed-agent-acp", "title": "Zed Agent",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "agentCapabilities": {
                        "loadSession": true,
                        "promptCapabilities": { "image": true, "embeddedContext": true },
                        "mcpCapabilities": { "http": true },
                        "auth": { "status": {}, "logout": {} },
                        "sessionCapabilities": {
                            "list": {}, "resume": {}, "additionalDirectories": {},
                            // Zed saves a thread it has open over what this wrote.
                            "fork": { "_meta": { "codes.sesh/copyImports": true } },
                        },
                    },
                    "authMethods": [sign_in],
                })))
            }
            "authenticate" => {
                let method = text(&params, "methodId")?;
                if method != SIGN_IN_METHOD {
                    return Err(RpcError::new(
                        RpcError::INVALID_PARAMS,
                        format!("there's no sign-in {method}"),
                    ));
                }
                let (client, users) = (&self.state.client, &self.state.user_store);
                {
                    let _one = self.account.lock().await;
                    if !login::resume(client, users, cx).await? {
                        login::sign_in(client, users, login::open_in_browser, cx).await?;
                    }
                }
                self.tell_status(cx);
                Ok(Some(json!({})))
            }
            "logout" => {
                login::sign_out(&self.state.client, cx).await?;
                self.tell_status(cx);
                Ok(Some(json!({})))
            }
            "auth/status" => {
                self.look_for_account(cx).await;
                self.signed_in.clone().await;
                let status = cx.update(|cx| self.status(cx));
                *self.told.borrow_mut() = status.clone();
                Ok(Some(status))
            }
            "session/new" => {
                let (project, folders) = self.project(&params, cx).await?;
                self.wait_for_model(cx).await?;
                let thread = cx
                    .update(|cx| self.agent.clone().new_session(project, folders, cx))
                    .await?;
                self.open(id, thread, &params, false, cx).await
            }
            "session/load" | "session/resume" => {
                let session = acp_v2::SessionId::new(text(&params, "sessionId")?);
                let (project, folders) = self.project(&params, cx).await?;
                self.wait_for_model(cx).await?;
                let thread = cx
                    .update(|cx| {
                        self.agent
                            .clone()
                            .load_session(session, project, folders, None, cx)
                    })
                    .await?;
                self.open(id, thread, &params, method == "session/load", cx)
                    .await
            }
            "session/fork" => self.fork(&params, cx).await.map(Some),
            "session/list" => Ok(Some(self.list(&params, cx).await)),
            "session/prompt" => self.prompt(&params, cx).await.map(Some),
            "session/set_config_option" => {
                let session = self.session(&params)?;
                session
                    .set_option(text(&params, "configId")?, text(&params, "value")?, cx)
                    .await?;
                Ok(Some(json!({ "configOptions": session.options(cx).await })))
            }
            _ => Err(RpcError::new(-32601, format!("{method} isn't supported"))),
        }
    }

    fn session(&self, params: &Value) -> Result<Rc<Session>, RpcError> {
        let id = text(params, "sessionId")?;
        self.sessions.borrow().get(id).cloned().ok_or_else(|| {
            RpcError::new(RpcError::INVALID_PARAMS, format!("there's no session {id}"))
        })
    }

    /// Zed's idea of the folder a session works in.
    async fn project(
        &self,
        params: &Value,
        cx: &mut AsyncApp,
    ) -> Result<(Entity<Project>, PathList), RpcError> {
        let mut folders = vec![PathBuf::from(text(params, "cwd")?)];
        for folder in params["additionalDirectories"]
            .as_array()
            .into_iter()
            .flatten()
        {
            folders.extend(folder.as_str().map(PathBuf::from));
        }
        for server in params["mcpServers"].as_array().into_iter().flatten() {
            if let Some((name, server)) = context_server(server) {
                self.servers.borrow_mut().insert(name, server);
            }
        }
        // Read again each time, for what changed in Zed since.
        let servers = self.servers.borrow().clone();
        cx.update(|cx| app::load_settings(&servers, cx))
            .context("Zed's settings.json has a mistake in it")?;

        let project = cx.update(|cx| {
            Project::local(
                self.state.client.clone(),
                self.state.managed_resources.clone(),
                self.state.user_store.clone(),
                self.state.languages.clone(),
                self.state.fs.clone(),
                None,
                // The person started an agent here: that's their word on the folder.
                project::LocalProjectFlags {
                    init_worktree_trust: false,
                    ..Default::default()
                },
                cx,
            )
        });
        for folder in &folders {
            let worktree = project
                .update(cx, |project, cx| project.create_worktree(folder, true, cx))
                .await
                .with_context(|| format!("couldn't open {}", folder.display()))?;
            let scan = worktree.update(cx, |worktree, _| {
                worktree.as_local().map(|worktree| worktree.scan_complete())
            });
            if let Some(scan) = scan {
                let timeout = cx.background_executor().timer(SCAN_WAIT);
                futures::future::select(Box::pin(scan), Box::pin(timeout)).await;
            }
        }
        Ok((project, PathList::new(&folders)))
    }

    /// Signs in with the Zed login saved here, which may have been made since it was last looked
    /// for. Someone with only their own keys never notices.
    async fn look_for_account(&self, cx: &mut AsyncApp) {
        let _one = self.account.lock().await;
        if let Err(error) = login::resume(&self.state.client, &self.state.user_store, cx).await {
            log::warn!("couldn't sign in to Zed: {error:#}");
        }
    }

    /// Whether it can work, and on what, as ACP's `auth/status` says it.
    fn status(&self, cx: &App) -> Value {
        if let Some(account) = login::account(&self.state.client, &self.state.user_store, cx) {
            return json!({ "state": "authenticated", "accounts": [
                { "label": account.plan_name(), "name": account.name, "active": true },
            ] });
        }
        // A provider's own key does without an account.
        let has_model = LanguageModelRegistry::global(cx)
            .read(cx)
            .authenticated_default_model(cx)
            .is_some();
        json!({ "state": if has_model { "not_required" } else { "unauthenticated" } })
    }

    fn tell_status(&self, cx: &mut AsyncApp) {
        let status = cx.update(|cx| self.status(cx));
        if *self.told.borrow() != status {
            self.peer.notify("auth/status_update", status.clone());
            *self.told.borrow_mut() = status;
        }
    }

    /// Zed's list of its models comes after the sign-in. Going on without it could start a thread
    /// on another provider's model than the one chosen.
    async fn wait_for_hosted_models(&self, cx: &mut AsyncApp) {
        let step = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        while waited < MODEL_WAIT {
            let settled = cx.update(|cx| {
                let account = login::account(&self.state.client, &self.state.user_store, cx);
                if !account.is_some_and(|account| account.has_models()) {
                    return true;
                }
                let registry = LanguageModelRegistry::global(cx).read(cx);
                let Some(provider) = registry.provider(&ZED_CLOUD_PROVIDER_ID) else {
                    return true;
                };
                let models = provider.provided_models(cx);
                // Listed is a moment before chosen.
                let chosen = AgentSettings::get_global(cx).default_model.as_ref();
                let is_coming = chosen.is_some_and(|chosen| {
                    chosen.provider.0 == ZED_CLOUD_PROVIDER_ID.0.as_ref()
                        && models.iter().any(|model| model.id.0 == chosen.model)
                        && registry
                            .default_model()
                            .is_none_or(|model| model.provider_id != ZED_CLOUD_PROVIDER_ID)
                });
                !models.is_empty() && !is_coming
            });
            if settled {
                return;
            }
            cx.background_executor().timer(step).await;
            waited += step;
        }
    }

    /// Zed gives a thread its model as it starts, so there has to be one by then.
    async fn wait_for_model(&self, cx: &mut AsyncApp) -> Result<(), RpcError> {
        self.look_for_account(cx).await;
        self.wait_for_hosted_models(cx).await;
        self.tell_status(cx);
        let has_model = |cx: &mut AsyncApp| {
            // One stays chosen after its provider is signed out of.
            cx.update(|cx| {
                LanguageModelRegistry::global(cx)
                    .read(cx)
                    .authenticated_default_model(cx)
                    .is_some()
            })
        };
        let step = Duration::from_millis(100);
        let mut signing_in = Duration::ZERO;
        let mut listing = Duration::ZERO;
        while !has_model(cx) && signing_in < SIGN_IN_WAIT && listing < MODEL_WAIT {
            // Asked, not peeked at: a shared future only moves when it's polled.
            if self.signed_in.clone().now_or_never().is_some() {
                listing += step;
            } else {
                signing_in += step;
            }
            cx.background_executor().timer(step).await;
        }
        if has_model(cx) {
            return Ok(());
        }
        // The provider is set up, but no longer offers the model Zed's settings name.
        let missing = cx.update(|cx| {
            let chosen = AgentSettings::get_global(cx).default_model.clone()?;
            let id = LanguageModelProviderId::from(chosen.provider.0.clone());
            // Without a plan that has them, it isn't the model that's missing.
            let account = login::account(&self.state.client, &self.state.user_store, cx);
            if id == ZED_CLOUD_PROVIDER_ID && !account.is_some_and(|account| account.has_models()) {
                return None;
            }
            let provider = LanguageModelRegistry::global(cx).read(cx).provider(&id)?;
            provider.is_authenticated(cx).then_some(chosen.model)
        });
        if let Some(model) = missing {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!(
                    "Zed's settings use {model}, which your account doesn't have or is gone. Choose another model in Zed's agent settings."
                ),
            ));
        }
        let account =
            cx.update(|cx| login::account(&self.state.client, &self.state.user_store, cx));
        if let Some(account) = account.filter(|account| !account.has_models()) {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                format!(
                    "You're signed in to Zed as {}, but your plan doesn't include Zed's hosted models. Upgrade it at zed.dev, or add a provider's API key in Zed's settings.",
                    account.name
                ),
            ));
        }
        Err(RpcError::new(
            RpcError::AUTH_REQUIRED,
            "Zed's agent has no model to use. Sign in to Zed for its hosted models, add a \
             provider's API key in Zed's settings, or set one in the environment, such as \
             ANTHROPIC_API_KEY.",
        ))
    }

    /// Answers with the session, then sends what the client should know of it.
    async fn open(
        self: &Rc<Self>,
        request: &Value,
        thread: Entity<AcpThread>,
        params: &Value,
        replay: bool,
        cx: &mut AsyncApp,
    ) -> Result<Option<Value>, RpcError> {
        let id = thread.read_with(cx, |thread, _| thread.session_id().clone());
        let native = cx
            .update(|cx| self.agent.thread(&id, cx))
            .ok_or_else(|| anyhow!("Zed lost the session"))?;
        let models = self
            .agent
            .model_selector(&id)
            .ok_or_else(|| anyhow!("Zed has no models"))?;
        let session = cx.update(|cx| {
            self.agent.ensure_skills_scan_started(cx);
            Session::new(
                thread,
                native,
                models,
                PathBuf::from(params["cwd"].as_str().unwrap_or_default()),
                self.peer.clone(),
                self.asks_forms.get(),
                cx,
            )
        });
        let options = session.options(cx).await;
        self.sessions
            .borrow_mut()
            .insert(session.id.clone(), session.clone());
        let answer = json!({ "sessionId": session.id, "configOptions": options });
        if replay {
            // The conversation comes before the answer.
            cx.update(|cx| session.go_live(true, cx));
            return Ok(Some(answer));
        }
        self.peer.respond(request.clone(), Ok(answer));
        cx.update(|cx| session.go_live(false, cx));
        Ok(None)
    }

    async fn prompt(&self, params: &Value, cx: &mut AsyncApp) -> Result<Value, RpcError> {
        let session = self.session(params)?;
        let content: Vec<acp_v2::ContentBlock> =
            serde_json::from_value(params["prompt"].clone())
                .map_err(|error| RpcError::new(RpcError::INVALID_PARAMS, error.to_string()))?;
        self.check_not_changed(&session, cx).await?;
        let turn = cx.update(|cx| {
            self.agent
                .send_and_wait_for_completion(session.thread.clone(), content, cx)
        });
        let result = turn.await;
        cx.update(|cx| session.flush(false, cx));
        session.send_options(cx).await;
        let reason = match result? {
            acp_v2::StopReason::EndTurn => "end_turn",
            acp_v2::StopReason::MaxTokens => "max_tokens",
            acp_v2::StopReason::MaxTurnRequests => "max_turn_requests",
            acp_v2::StopReason::Refusal => "refusal",
            acp_v2::StopReason::Cancelled => "cancelled",
            acp_v2::StopReason::Error(details) => {
                return Err(details
                    .error
                    .map(|error| anyhow::Error::new(*error))
                    .unwrap_or_else(|| anyhow!("Zed's agent stopped because of an error"))
                    .into());
            }
            _ => "end_turn",
        };
        Ok(json!({ "stopReason": reason }))
    }

    /// Zed and this each keep a thread in memory and save it whole. Going on with one that Zed
    /// has added to since would lose that.
    async fn check_not_changed(
        &self,
        session: &Session,
        cx: &mut AsyncApp,
    ) -> Result<(), RpcError> {
        self.reload(cx).await;
        let id = acp_v2::SessionId::new(session.id.clone());
        let saved = self.threads.read_with(cx, |threads, _| {
            threads
                .thread_from_session_id(&id)
                .map(|thread| thread.updated_at)
        });
        let ours = session
            .native
            .update(cx, |native, cx| native.to_db(cx))
            .await;
        if saved.is_some_and(|saved| saved > ours.updated_at) {
            return Err(anyhow!(
                "This thread went on in Zed since it was opened here. Open it again to pick up \
                 what's new."
            )
            .into());
        }
        Ok(())
    }

    fn cancel(&self, params: &Value, cx: &mut AsyncApp) {
        if let Ok(session) = self.session(params) {
            session
                .thread
                .update(cx, |thread, cx| thread.cancel(cx))
                .detach();
        }
    }

    async fn reload(&self, cx: &mut AsyncApp) {
        let reload = self.threads.update(cx, |threads, cx| {
            threads.reload(cx);
            threads.reload_task()
        });
        reload.await;
    }

    /// Zed's threads, newest first, for one folder when the client asks for one.
    async fn list(&self, params: &Value, cx: &mut AsyncApp) -> Value {
        self.reload(cx).await;
        let folder = params["cwd"].as_str().map(Path::new);
        let sessions: Vec<Value> = self.threads.read_with(cx, |threads, _| {
            threads
                .entries()
                .filter_map(|thread| {
                    let paths = thread.folder_paths.paths();
                    let cwd = match folder {
                        Some(folder) => paths.iter().find(|path| path.as_path() == folder)?,
                        None => paths.first()?,
                    };
                    Some(json!({
                        "sessionId": thread.id.0.to_string(),
                        "cwd": cwd,
                        "title": thread.title.to_string(),
                        "updatedAt": thread.updated_at.to_rfc3339(),
                    }))
                })
                .collect()
        });
        json!({ "sessions": sessions })
    }

    /// A copy of a thread to go on with, leaving Zed's as it was.
    async fn fork(&self, params: &Value, cx: &mut AsyncApp) -> Result<Value, RpcError> {
        let id = acp_v2::SessionId::new(text(params, "sessionId")?);
        let folder = PathBuf::from(text(params, "cwd")?);
        let thread = self
            .threads
            .update(cx, |threads, cx| threads.load_thread(id, cx))
            .await?
            .ok_or_else(|| anyhow!("Zed has no such thread"))?;
        let copy = uuid::Uuid::new_v4().to_string();
        self.threads
            .update(cx, |threads, cx| {
                threads.save_thread(
                    acp_v2::SessionId::new(copy.clone()),
                    thread,
                    PathList::new(&[folder]),
                    cx,
                )
            })
            .await?;
        Ok(json!({ "sessionId": copy }))
    }

    /// The client has gone. Turns are stopped and saved, then this ends at once: Zed's own way
    /// out saves every open thread again, over whatever Zed did with it meanwhile.
    async fn leave(&self, cx: &mut AsyncApp) {
        let sessions: Vec<_> = self.sessions.borrow().values().cloned().collect();
        let stops: Vec<_> = sessions
            .iter()
            .map(|session| session.thread.update(cx, |thread, cx| thread.cancel(cx)))
            .collect();
        let timeout = cx.background_executor().timer(Duration::from_secs(3));
        futures::future::select(
            futures::future::join_all(stops).boxed_local(),
            timeout.boxed(),
        )
        .await;
        // Saves run just after a change.
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
        std::process::exit(0);
    }
}

fn text<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params[key]
        .as_str()
        .ok_or_else(|| RpcError::new(RpcError::INVALID_PARAMS, format!("{key} is missing")))
}

/// An ACP `mcpServers` entry, as one of Zed's `context_servers`.
fn context_server(server: &Value) -> Option<(String, Value)> {
    let name = server["name"].as_str()?.to_owned();
    let pairs = |key: &str| -> Map<String, Value> {
        server[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pair| Some((pair["name"].as_str()?.to_owned(), pair["value"].clone())))
            .collect()
    };
    let entry = if let Some(url) = server["url"].as_str() {
        json!({ "enabled": true, "url": url, "headers": pairs("headers") })
    } else {
        json!({
            "enabled": true, "command": server["command"].as_str()?,
            "args": server["args"].as_array().cloned().unwrap_or_default(),
            "env": pairs("env"),
        })
    };
    Some((name, entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_mcp_servers_into_zeds_own() {
        let stdio = json!({
            "name": "files", "command": "/bin/files", "args": ["--all"],
            "env": [{ "name": "A", "value": "1" }],
        });
        assert_eq!(
            context_server(&stdio),
            Some((
                "files".into(),
                json!({
                    "enabled": true, "command": "/bin/files", "args": ["--all"],
                    "env": { "A": "1" },
                })
            ))
        );
        let http = json!({
            "type": "http", "name": "web", "url": "http://localhost:1/mcp",
            "headers": [{ "name": "Authorization", "value": "x" }],
        });
        assert_eq!(
            context_server(&http).unwrap().1["headers"]["Authorization"],
            "x"
        );
        assert_eq!(context_server(&json!({ "name": "empty" })), None);
    }
}
