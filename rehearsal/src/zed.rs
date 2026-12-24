//! A stand-in for Zed's servers: the sign-in page, one account, and hosted models that say what the
//! stand-in for Anthropic does.

use std::sync::atomic::{AtomicBool, Ordering};

use base64::prelude::*;
use rsa::pkcs1::DecodeRsaPublicKey as _;
use serde_json::{Value, json};

/// Whether the account's plan has no hosted models.
pub static IS_FREE: AtomicBool = AtomicBool::new(false);
/// Whether its logins stopped working, as when they're revoked on zed.dev.
pub static IS_REVOKED: AtomicBool = AtomicBool::new(false);

const LOGIN: &str = "7 a-login-for-ada";

pub enum Answer {
    Json(Value),
    Redirect(String),
    Status(&'static str),
    /// A reply from a hosted model.
    Model,
}

/// `None` for what isn't Zed's. `headers` are in lowercase.
pub fn answer(method: &str, target: &str, headers: &str) -> Option<Answer> {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let is_in = headers.contains(&format!("authorization: {LOGIN}\r\n"))
        && !IS_REVOKED.load(Ordering::SeqCst);
    let is_model_token = headers.contains("authorization: bearer a-token-for-models\r\n");
    let refused = Answer::Status("401 Unauthorized");
    // It has to say who it is, and not pass for Zed.
    let is_honest = headers.contains("\r\nuser-agent: zed-agent-acp/");
    Some(match (method, path) {
        ("GET", "/native_app_signin") => sign_in(query),
        ("GET", "/client/users/me") if is_in && is_honest => Answer::Json(account()),
        ("POST", "/client/llm_tokens") if is_in && is_honest => {
            Answer::Json(json!({ "token": "a-token-for-models" }))
        }
        ("GET", "/models") if is_model_token && is_honest => Answer::Json(models()),
        ("POST", "/completions") if is_model_token && is_honest => Answer::Model,
        (_, "/client/users/me" | "/client/llm_tokens" | "/models" | "/completions") => refused,
        (_, path) if path.starts_with("/client/") => Answer::Status("404 Not Found"),
        _ => return None,
    })
}

fn sign_in(query: &str) -> Answer {
    let value = |name: &str| {
        query.split('&').find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| value.replace("%3D", "=").replace("%2D", "-"))
        })
    };
    let port = value("native_app_port").expect("a port");
    let key = BASE64_URL_SAFE
        .decode(value("native_app_public_key").expect("a key"))
        .expect("base64");
    let key = rsa::RsaPublicKey::from_pkcs1_der(&key).expect("an RSA key");
    let token = key
        .encrypt(
            &mut rsa::rand_core::OsRng,
            rsa::Oaep::new::<rsa::sha2::Sha256>(),
            b"a-login-for-ada",
        )
        .unwrap();
    let token = BASE64_URL_SAFE.encode(token).replace('=', "%3D");
    Answer::Redirect(format!(
        "http://127.0.0.1:{port}/?user_id=7&access_token={token}"
    ))
}

fn account() -> Value {
    let plan = if IS_FREE.load(Ordering::SeqCst) {
        "zed_free"
    } else {
        "zed_pro"
    };
    let edits = json!({ "is_enabled": true, "is_feedback_enabled": true });
    json!({
        "user": {
            "id_v2": "user_7", "legacy_user_id": 7, "metrics_id": "m", "username": "ada",
            "avatar_url": "", "github_login": "ada", "name": "Ada", "is_staff": false,
            "accepted_tos_at": null, "has_connected_to_collab_once": false,
        },
        "feature_flags": [],
        "organizations": [{ "id": "org_1", "name": "Ada", "is_personal": true }],
        "default_organization_id": "org_1",
        "plans_by_organization": { "org_1": plan },
        "configuration_by_organization": { "org_1": {
            "is_zed_model_provider_enabled": true, "is_agent_thread_feedback_enabled": true,
            "is_collaboration_enabled": true, "edit_prediction": edits,
        } },
        "plan": {
            "plan_v3": plan, "subscription_period": null, "trial_started_at": null,
            "usage": { "edit_predictions": { "used": 0, "limit": "unlimited" } },
            "is_account_too_young": false, "has_overdue_invoices": false,
        },
    })
}

fn models() -> Value {
    json!({
        "models": [{
            "provider": "anthropic", "id": "claude-hosted", "display_name": "Hosted",
            "max_token_count": 200000, "max_token_count_in_max_mode": null,
            "max_output_tokens": 8000, "supports_tools": true, "supports_images": true,
            "supports_thinking": false, "supported_effort_levels": [],
        }],
        "default_model": "claude-hosted", "default_fast_model": null, "recommended_models": [],
    })
}
