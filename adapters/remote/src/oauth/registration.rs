//! RFC 7591 for Gemini. This endpoint never follows metadata URLs, grants
//! project access, or accepts client-provided credentials/profile names.
use super::{App, GRANT_TTL, Instant, State, digest, error, random};
use crate::config::google_callback;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Client {
    pub redirects: Vec<String>,
    pub secret_hash: String,
    pub method: String,
    // Unpaired registrations expire in this process. Only a completed
    // pairing can pin one registration across restarts.
    #[serde(skip, default = "Instant::now")]
    pub expires: Instant,
    pub refresh: bool,
}

#[derive(Deserialize)]
pub struct Registration {
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    scope: Option<String>,
}

pub async fn register(State(app): State<App>, Json(input): Json<Registration>) -> Response {
    if !app.config.dynamic() {
        return StatusCode::NOT_FOUND.into_response();
    }
    let redirects = input.redirect_uris;
    if !(1..=6).contains(&redirects.len())
        || redirects.iter().any(|uri| !google_callback(uri))
        || redirects.iter().collect::<BTreeSet<_>>().len() != redirects.len()
    {
        return error("invalid_redirect_uri");
    }
    let method = input
        .token_endpoint_auth_method
        .unwrap_or_else(|| "client_secret_basic".to_owned());
    let grants = input
        .grant_types
        .unwrap_or_else(|| vec!["authorization_code".to_owned()]);
    if !matches!(
        method.as_str(),
        "client_secret_basic" | "client_secret_post" | "none"
    ) || !grants.iter().any(|v| v == "authorization_code")
        || grants
            .iter()
            .any(|v| !matches!(v.as_str(), "authorization_code" | "refresh_token"))
        || input.response_types.is_some_and(|types| types != ["code"])
        || input.scope.is_some_and(|scope| scope != "mcp")
    {
        return error("invalid_client_metadata");
    }
    crate::diagnostics::step(match method.as_str() {
        "client_secret_basic" => "register-basic",
        "client_secret_post" => "register-post",
        _ => "register-public",
    });
    let mut store = app.store.lock().unwrap();
    store.sweep();
    if store.clients.len() >= 32 {
        // Anyone can register. Keep an abandoned batch from blocking real
        // pairing for eight hours, without disrupting a consent or a grant.
        let oldest_unused = store
            .clients
            .iter()
            .filter(|(id, _)| {
                !store.is_saved(id)
                    && !store
                        .forms
                        .values()
                        .chain(store.codes.values())
                        .any(|p| &p.client == *id)
                    && !store.grants.values().any(|g| &g.client == *id)
            })
            .min_by_key(|(_, client)| client.expires)
            .map(|(id, _)| id.clone());
        let Some(id) = oldest_unused else {
            return StatusCode::TOO_MANY_REQUESTS.into_response();
        };
        store.clients.remove(&id);
    }
    let id = format!("forge-{}", random());
    let issued = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut reply = json!({
        "client_id_issued_at": issued,
        "client_id":id, "redirect_uris":redirects, "token_endpoint_auth_method":method,
        "grant_types":grants,"response_types":["code"],"scope":"mcp",
    });
    let secret = if method == "none" {
        String::new()
    } else {
        random()
    };
    if !secret.is_empty() {
        reply["client_secret"] = json!(secret);
        reply["client_secret_expires_at"] = json!(if store.vault.is_some() {
            0 // Saved registration survives expiry/revocation of the grant.
        } else {
            issued + GRANT_TTL.as_secs()
        });
    }
    let refresh = grants.iter().any(|kind| kind == "refresh_token");
    crate::diagnostics::result(if refresh { "can-refresh" } else { "code-only" });
    store.clients.insert(
        id,
        Client {
            redirects,
            secret_hash: digest(&secret),
            method,
            expires: Instant::now() + GRANT_TTL,
            refresh,
        },
    );
    (StatusCode::CREATED, Json(reply)).into_response()
}
