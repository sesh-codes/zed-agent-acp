//! Starts the parts of Zed its agent needs, with no window. After Zed's own `eval_cli`.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use client::{Client, ProxySettings, RefreshLlmTokenListener, UserStore};
use db::AppDatabase;
use extension::ExtensionHostProxy;
use gpui::http_client::read_proxy_from_env;
use gpui::{App, AppContext as _, Entity, UpdateGlobal as _};
use gpui_tokio::Tokio;
use language::LanguageRegistry;
use language_extension::LspAccess;
use managed_resources::ManagedResourceStore;
use prompt_store::PromptBuilder;
use release_channel::{AppVersion, RELEASE_CHANNEL};
use reqwest_client::ReqwestClient;
use serde_json::{Map, Value, json};
use settings::{Settings as _, SettingsStore};

use crate::login;

pub struct AppState {
    pub languages: Arc<LanguageRegistry>,
    pub client: Arc<Client>,
    pub user_store: Entity<UserStore>,
    pub fs: Arc<dyn fs::Fs>,
    pub managed_resources: Entity<ManagedResourceStore>,
}

pub fn init(cx: &mut App) -> Arc<AppState> {
    let version = AppVersion::load(env!("ZED_PKG_VERSION"), None, None);
    release_channel::init(version.clone(), cx);
    gpui_tokio::init(cx);

    let store = SettingsStore::new(cx, &settings::default_settings());
    cx.set_global(store);
    if let Err(error) = load_settings(&Map::new(), cx) {
        log::warn!("couldn't read Zed's settings: {error:#}");
    }
    theme_settings::init(theme::LoadThemes::JustBase, cx);

    let user_agent = format!(
        "zed-agent-acp/{} (Zed {version}; {}; {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let proxy = ProxySettings::get_global(cx)
        .proxy
        .as_ref()
        .and_then(|proxy| proxy.parse().ok())
        .or_else(read_proxy_from_env);
    let http = {
        let _guard = Tokio::handle(cx).enter();
        ReqwestClient::proxy_and_user_agent(proxy, &user_agent).expect("an HTTP client")
    };
    cx.set_http_client(Arc::new(http));

    // For a Zed sign-in, when the person makes one here (`login`).
    login::init(cx);
    let client = Client::production(cx);
    cx.set_http_client(client.http_client());

    // Zed's own database holds its windows and layout. This has another, as running a different
    // version's migrations on that one could break the app.
    let database = gpui::block_on(db::open_db::<db::AppMigrator>(
        &own_folder(),
        *RELEASE_CHANNEL,
    ));
    cx.set_global(AppDatabase(database));

    let fs = fs::RealFs::new(None, cx.background_executor().clone());
    <dyn fs::Fs>::set_global(fs.clone(), cx);

    let mut languages = LanguageRegistry::new(cx.background_executor().clone());
    languages.set_language_server_download_dir(paths::languages_dir().clone());
    let languages = Arc::new(languages);
    let user_store = cx.new(|cx| UserStore::new(client.clone(), cx));

    extension::init(cx);
    // Language servers and such are never downloaded from here.
    let managed_resources = cx.new(|cx| {
        ManagedResourceStore::new(
            cx.global::<SettingsStore>()
                .raw_default_settings()
                .experimental
                .permissions
                .clone()
                .unwrap_or_default()
                .into(),
            |_, _| gpui::Task::ready(managed_resources::ResourcePermission::Denied),
        )
    });
    language_extension::init(
        LspAccess::Noop,
        ExtensionHostProxy::global(cx),
        languages.clone(),
    );
    language_model::init(cx);
    RefreshLlmTokenListener::register(client.clone(), user_store.clone(), cx);
    language_models::init(user_store.clone(), client.clone(), cx);
    languages::init(languages.clone(), fs.clone(), managed_resources.clone(), cx);
    terminal_view::init(cx);
    // No terminal to give commands here.
    cx.set_global(acp_thread::HeadlessTerminal(true));

    let prompt_builder = PromptBuilder::load(fs.clone(), false, cx);
    agent_ui::init(
        fs.clone(),
        prompt_builder,
        languages.clone(),
        true,
        false,
        cx,
    );
    // Zed's own tells its windows.
    cx.set_global(agent_skills::SkillsUpdatedHook(std::rc::Rc::new(|_| {})));

    Arc::new(AppState {
        languages,
        client,
        user_store,
        fs,
        managed_resources,
    })
}

/// The person's Zed settings, read and never written, with this program's changes in memory: no
/// telemetry, a login apart from Zed's, and the MCP servers the client gave its sessions.
pub fn load_settings(servers: &Map<String, Value>, cx: &mut App) -> Result<()> {
    let text = std::fs::read_to_string(paths::settings_file()).unwrap_or_default();
    let mut settings = if text.trim().is_empty() {
        json!({})
    } else {
        settings_json::parse_json_with_comments::<Value>(&text)?
    };
    let Some(root) = settings.as_object_mut() else {
        anyhow::bail!("settings.json isn't an object");
    };
    // The rest of it stays: whether Anthropic may keep what's sent is the person's choice.
    let telemetry = root.entry("telemetry").or_insert_with(|| json!({}));
    if !telemetry.is_object() {
        *telemetry = json!({});
    }
    telemetry["diagnostics"] = false.into();
    telemetry["metrics"] = false.into();
    let server = std::env::var("ZED_SERVER_URL").ok().unwrap_or_else(|| {
        let server = root.get("server_url").and_then(Value::as_str);
        server.unwrap_or("https://zed.dev").to_owned()
    });
    root.insert("credentials_url".into(), login::key(&server).into());
    if !servers.is_empty() {
        let own = root.entry("context_servers").or_insert_with(|| json!({}));
        if let Some(own) = own.as_object_mut() {
            own.extend(servers.clone());
        }
    }
    let text = serde_json::to_string(&settings)?;
    SettingsStore::update_global(cx, |store, cx| store.set_user_settings(&text, cx).result())?;
    Ok(())
}

/// Where this program keeps its own files.
pub fn own_folder() -> PathBuf {
    let home = paths::home_dir();
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/zed-agent-acp")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|folder| folder.is_absolute())
            .unwrap_or_else(|| home.join(".local/share"))
            .join("zed-agent-acp")
    }
}
