//! The person's Zed account, for Zed's hosted models. They sign in here themselves, and the login
//! is this program's own: Zed's is never read, changed or deleted.

use std::future::Future;
use std::io::Write as _;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use client::{Client, ClientSettings, UserStore};
use cloud_api_types::Plan;
use credentials_provider::CredentialsProvider;
use futures::channel::oneshot;
use futures::future::FutureExt as _;
use gpui::{App, AsyncApp, Entity};
use serde_json::{Value, json};
use settings::Settings as _;
use tiny_http::{Header, Request, Response};
use zed_credentials_provider::ZedCredentialsProvider;

use crate::app;

/// How long the page may take: someone may have to find their password first.
const PAGE_WAIT: Duration = Duration::from_secs(600);
/// How long Zed may take to say whose account it is.
const ACCOUNT_WAIT: Duration = Duration::from_secs(20);
/// What the login's name in the keychain starts with.
const KEY: &str = "zed-agent-acp ";

// MARK: Where the login is kept

/// The login's name in the keychain, as Zed's `credentials_url` setting: each server has its own,
/// so a login never goes to another.
pub fn key(server: &str) -> String {
    format!("{KEY}{server}")
}

/// Puts the login in the keychain, or in a file only the person can read where there's none, as on
/// a server. Everything else goes to Zed's own store, for the provider keys.
pub fn init(cx: &mut App) {
    let store = Store {
        zed: zed_credentials_provider::global(cx),
        file: app::own_folder().join("login.json"),
        kept: Mutex::default(),
    };
    cx.set_global(ZedCredentialsProvider(Arc::new(store)));
}

type Saved = (String, Vec<u8>);

struct Store {
    zed: Arc<dyn CredentialsProvider>,
    file: PathBuf,
    /// The login, once read: macOS may ask the person each time.
    kept: Mutex<Option<Saved>>,
}

fn skips_keychain() -> bool {
    std::env::var_os("ZED_AGENT_ACP_NO_KEYCHAIN").is_some_and(|value| !value.is_empty())
}

impl Store {
    fn keep(&self, login: Option<Saved>) {
        *self.kept.lock().unwrap_or_else(|error| error.into_inner()) = login;
    }

    fn kept(&self) -> Option<Saved> {
        self.kept
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn read_file(&self, key: &str) -> Option<Saved> {
        let saved: Value = serde_json::from_slice(&std::fs::read(&self.file).ok()?).ok()?;
        let login = &saved[key];
        Some((
            login["user"].as_str()?.to_owned(),
            login["token"].as_str()?.as_bytes().to_vec(),
        ))
    }

    fn write_file(&self, key: &str, user: &str, token: &[u8]) -> Result<()> {
        let token = std::str::from_utf8(token)?;
        let folder = self.file.parent().context("no folder for the login")?;
        std::fs::create_dir_all(folder)?;
        // A new file each time, so it's never readable by others, even for a moment.
        let new = folder.join(format!("login.{}.tmp", std::process::id()));
        std::fs::remove_file(&new).ok();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&new)?;
        let saved = json!({ key: { "user": user, "token": token } });
        file.write_all(saved.to_string().as_bytes())?;
        std::fs::rename(&new, &self.file)?;
        Ok(())
    }

    fn delete_file(&self) -> Result<()> {
        match std::fs::remove_file(&self.file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
}

impl CredentialsProvider for Store {
    fn read_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<Option<Saved>>> + 'a>> {
        if !url.starts_with(KEY) {
            return self.zed.read_credentials(url, cx);
        }
        async move {
            if let Some(login) = self.kept().or_else(|| self.read_file(url)) {
                return Ok(Some(login));
            }
            if skips_keychain() {
                return Ok(None);
            }
            let login = self.zed.read_credentials(url, cx).await?;
            self.keep(login.clone());
            Ok(login)
        }
        .boxed_local()
    }

    fn write_credentials<'a>(
        &'a self,
        url: &'a str,
        username: &'a str,
        password: &'a [u8],
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        if !url.starts_with(KEY) {
            return self.zed.write_credentials(url, username, password, cx);
        }
        async move {
            let in_keychain = !skips_keychain()
                && match self
                    .zed
                    .write_credentials(url, username, password, cx)
                    .await
                {
                    Ok(()) => true,
                    Err(error) => {
                        log::warn!("no keychain, so the login goes in a file: {error:#}");
                        false
                    }
                };
            if in_keychain {
                self.delete_file()?;
            } else {
                self.write_file(url, username, password)?;
            }
            self.keep(Some((username.to_owned(), password.to_vec())));
            Ok(())
        }
        .boxed_local()
    }

    fn delete_credentials<'a>(
        &'a self,
        url: &'a str,
        cx: &'a AsyncApp,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        if !url.starts_with(KEY) {
            return self.zed.delete_credentials(url, cx);
        }
        async move {
            self.keep(None);
            self.delete_file()?;
            if !skips_keychain()
                && let Err(error) = self.zed.delete_credentials(url, cx).await
            {
                // There's nothing there to delete, or no keychain.
                log::info!("nothing deleted from the keychain: {error:#}");
            }
            Ok(())
        }
        .boxed_local()
    }
}

// MARK: Signing in

/// The account, as people know it.
pub struct Account {
    pub name: String,
    pub plan: Option<Plan>,
}

impl Account {
    /// Whether Zed offers its models on this plan at all.
    pub fn has_models(&self) -> bool {
        self.plan.is_some_and(|plan| plan != Plan::ZedFree)
    }

    pub fn plan_name(&self) -> &'static str {
        match self.plan {
            Some(Plan::ZedFree) => "Zed Free",
            Some(Plan::ZedPro) => "Zed Pro",
            Some(Plan::ZedProTrial) => "Zed Pro Trial",
            Some(Plan::ZedBusiness) => "Zed Business",
            Some(Plan::ZedStudent) => "Zed Student",
            _ => "Zed",
        }
    }
}

/// Whose account it's signed in to, once Zed has said.
pub fn account(client: &Client, users: &Entity<UserStore>, cx: &App) -> Option<Account> {
    client.user_id()?;
    let users = users.read(cx);
    Some(Account {
        name: users.current_user()?.username.to_string(),
        plan: users.plan(),
    })
}

/// Uses the login saved here, if there is one. Never opens a page. `false` without one.
pub async fn resume(
    client: &Arc<Client>,
    users: &Entity<UserStore>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    if client.user_id().is_some() {
        return Ok(true);
    }
    let (store, key) = store(client, cx)?;
    let Some((user, token)) = store.read_credentials(&key, cx).await? else {
        return Ok(false);
    };
    let (user, token) = (user.parse()?, String::from_utf8(token)?);
    // Asked first: the client itself would open Zed's page for a login that's no good.
    if !client
        .cloud_client()
        .validate_credentials(user, &token)
        .await?
    {
        store.delete_credentials(&key, cx).await?;
        return Ok(false);
    }
    enter(client, users, cx).await?;
    Ok(true)
}

/// Has the person sign in on Zed's page. `show` gets the address to open.
pub async fn sign_in(
    client: &Arc<Client>,
    users: &Entity<UserStore>,
    show: impl FnOnce(&str),
    cx: &mut AsyncApp,
) -> Result<()> {
    // Zed encrypts the token it sends back, as anything on this machine could be listening.
    let (public, private) = rpc::auth::keypair()?;
    let server = tiny_http::Server::http("127.0.0.1:0")
        .map_err(|error| anyhow!("couldn't listen for the sign-in: {error}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .context("the sign-in has no port")?
        .port();
    let query: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("native_app_port", &port.to_string())
        .append_pair("native_app_public_key", &String::try_from(public)?)
        .finish();
    let page = client
        .http_client()
        .build_url(&format!("/native_app_signin?{query}"));

    let (sender, answer) = oneshot::channel();
    std::thread::spawn(move || {
        let end = Instant::now() + PAGE_WAIT;
        let login = loop {
            if Instant::now() > end {
                break Err(anyhow!("Nobody signed in within 10 minutes."));
            }
            if sender.is_canceled() {
                return;
            }
            match server.recv_timeout(Duration::from_millis(500)) {
                Ok(None) => {}
                Ok(Some(request)) => {
                    if let Some(login) = callback(request, &page, &private) {
                        break Ok(login);
                    }
                }
                Err(error) => break Err(error.into()),
            }
        };
        sender.send(login).ok();
    });
    // The address of this program's own page, which goes on to Zed's. A client on another machine
    // sees from it which port has to reach here.
    show(&format!("http://127.0.0.1:{port}/"));

    let (user, token) = answer.await.context("the sign-in stopped")??;
    if !client
        .cloud_client()
        .validate_credentials(user, &token)
        .await?
    {
        bail!("Zed didn't accept the sign-in. Try again.");
    }
    let (store, key) = store(client, cx)?;
    store
        .write_credentials(&key, &user.to_string(), token.as_bytes(), cx)
        .await
        .context("couldn't save the sign-in")?;
    enter(client, users, cx).await
}

pub async fn sign_out(client: &Arc<Client>, cx: &mut AsyncApp) -> Result<()> {
    let (store, key) = store(client, cx)?;
    store.delete_credentials(&key, cx).await?;
    client.sign_out(cx).await;
    Ok(())
}

/// Opens a page in the browser, by the command rather than the system's call: Sesh and others put
/// theirs before it, to show the page where the person is. Its output would be taken for ACP.
pub fn open_in_browser(page: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opened = Command::new(program)
        .arg(page)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match opened {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait().ok());
        }
        Err(error) => log::warn!("couldn't open {page}: {error}"),
    }
}

/// Where the login is, and its name there.
fn store(
    client: &Arc<Client>,
    cx: &mut AsyncApp,
) -> Result<(Arc<dyn CredentialsProvider>, String)> {
    let key = cx.update(|cx| ClientSettings::get_global(cx).credentials_url.clone());
    let key = key
        .filter(|key| key.starts_with(KEY))
        .context("no name for the login")?;
    Ok((client.credentials_provider(), key))
}

/// Signs the client in with the saved login, and waits to hear whose it is.
async fn enter(client: &Arc<Client>, users: &Entity<UserStore>, cx: &mut AsyncApp) -> Result<()> {
    client.sign_in_with_optional_connect(true, cx).await?;
    let end = Instant::now() + ACCOUNT_WAIT;
    while cx.update(|cx| account(client, users, cx)).is_none() {
        if Instant::now() > end {
            bail!("Zed didn't say whose account it is. Try again.");
        }
        cx.background_executor()
            .timer(Duration::from_millis(50))
            .await;
    }
    Ok(())
}

/// Answers the browser: sends it to Zed's page first, then takes the login it comes back with.
fn callback(
    request: Request,
    page: &str,
    private: &rpc::auth::PrivateKey,
) -> Option<(u32, String)> {
    let (path, query) = request.url().split_once('?').unwrap_or((request.url(), ""));
    if path != "/" {
        request.respond(Response::empty(404)).ok();
        return None;
    }
    let value = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    let (Some(user), Some(token)) = (value("user_id"), value("access_token")) else {
        let mut response = Response::empty(302);
        if let Ok(location) = Header::from_bytes("Location", page) {
            response.add_header(location);
        }
        request.respond(response).ok();
        return None;
    };
    let login = user.parse().ok().zip(private.decrypt_string(&token).ok());
    let (status, text) = match login {
        Some(_) => (200, "You can close this page."),
        None => (400, "That didn't work. Go back and sign in again."),
    };
    let html = format!(
        "<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width\">\
         <title>Zed Agent</title><body style=\"font:17px system-ui;margin:20vh auto;\
         text-align:center;color-scheme:light dark\"><p>{text}</p>"
    );
    let mut response = Response::from_string(html).with_status_code(status);
    if let Ok(kind) = Header::from_bytes("Content-Type", "text/html; charset=utf-8") {
        response.add_header(kind);
    }
    request.respond(response).ok();
    login
}
