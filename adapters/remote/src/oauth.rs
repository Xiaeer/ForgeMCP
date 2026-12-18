//! Single-profile OAuth for a local operator. Opaque tokens
//! are issued only for the one configured resource. The desktop keeps the
//! paired Gemini registration. Persisting approval requires a separate opt-in.
mod link;
pub(crate) mod pages;
pub mod registration;
use crate::{App, Progress, Runtime, diagnostics, session::Session};
use axum::Json;
use axum::extract::rejection::{FormRejection, QueryRejection};
use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use link::{Browser, Vault};
use pages::Problem;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use url::Url;
use uuid::Uuid;

const ACCESS_TTL: u64 = 900;
// Bound the number of overlapping access tokens per remembered grant.
const MAX_ACCESS_TOKENS: usize = 32;
const GRANT_TTL: Duration = Duration::from_secs(8 * 3600);
const SESSION_IDLE: Duration = Duration::from_secs(30 * 60);
const PAIRING_ATTEMPTS: u8 = 3;
const FORM_TTL: Duration = Duration::from_secs(300);

pub fn random() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn equal(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn digest(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

struct Pending {
    client: String,
    redirect: String,
    challenge: String,
    state: String,
    expires: Instant,
    attempts_left: u8,
    browser: Option<Browser>,
}

#[derive(Clone)]
struct Grant {
    client: String,
    // Only fingerprints of high-entropy credentials are kept.
    access: String,
    refresh: Option<String>,
    access_expires: Instant,
    previous_access: Vec<(String, Instant)>,
    expires: Instant,
    browser: Option<Browser>,
    spent: BTreeSet<String>,
}

impl Grant {
    fn access_deadline(&self, proof: &str) -> Option<Instant> {
        if equal(&self.access, proof) {
            return Some(self.access_expires);
        }
        self.previous_access
            .iter()
            .find_map(|(token, deadline)| equal(token, proof).then_some(*deadline))
    }

    fn issue(&mut self, profile: &str, stable_refresh: Option<&str>) -> Response {
        let now = Instant::now();
        // Google can refresh while another worker is still using a valid
        // access token. Never extend its deadline or carry it to a new grant.
        if stable_refresh.is_some() && self.access_expires > now {
            self.previous_access
                .insert(0, (std::mem::take(&mut self.access), self.access_expires));
            self.previous_access.truncate(MAX_ACCESS_TOKENS - 1);
        }
        let access = random();
        self.access = digest(&access);
        let ttl = self
            .expires
            .saturating_duration_since(now)
            .min(Duration::from_secs(ACCESS_TTL));
        self.access_expires = now + ttl;
        if self.refresh.is_none() && self.browser.is_none() {
            self.expires = self.access_expires;
        }
        // RFC 6749 treats token types as case insensitive. Google's Account
        // Linking response schema explicitly enumerates lowercase "bearer".
        let gemini = profile == "gemini";
        let token_type = if gemini { "bearer" } else { "Bearer" };
        let mut reply = json!({
            "access_token": access, "token_type": token_type,
            "expires_in": ttl.as_secs(), "scope":"mcp",
        });
        if let Some(refresh) = self.refresh.as_mut() {
            let token = stable_refresh.map_or_else(random, str::to_owned);
            *refresh = digest(&token);
            reply["refresh_token"] = json!(token);
        }
        let mut response = Json(reply).into_response();
        if gemini {
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json;charset=UTF-8"),
            );
        }
        response
    }
}

struct Binding {
    grant: Uuid,
    last_used: Instant,
    session: Arc<Session>,
}

#[derive(Default)]
pub struct Store {
    vault: Option<Vault>,
    clients: HashMap<String, registration::Client>,
    forms: HashMap<String, Pending>,
    codes: HashMap<String, Pending>,
    grants: HashMap<Uuid, Grant>,
    sessions: HashMap<String, Binding>,
}

impl Store {
    pub fn sweep(&mut self) {
        let now = Instant::now();
        self.forms.retain(|_, p| p.expires > now);
        self.codes.retain(|_, p| p.expires > now);
        self.grants.retain(|_, g| {
            g.previous_access.retain(|(_, deadline)| *deadline > now);
            g.expires > now && g.browser.as_ref().is_none_or(Browser::live)
        });
        let saved = self.vault.as_ref().and_then(|v| v.client.as_ref());
        self.clients
            .retain(|id, c| c.expires > now || Some(id) == saved);
        self.sessions.retain(|_, binding| {
            let live = self.grants.contains_key(&binding.grant)
                && binding.last_used.elapsed() < SESSION_IDLE
                && binding.session.live();
            if !live {
                binding.session.stop();
            }
            live
        });
    }

    pub fn close_all(&mut self) {
        self.grants.clear();
        self.clients.clear();
        self.codes.clear();
        self.forms.clear();
        self.sweep();
    }

    pub fn authenticate(&mut self, headers: &HeaderMap) -> Option<Uuid> {
        self.sweep();
        let mut auth = headers.get_all(header::AUTHORIZATION).iter();
        let (scheme, token) = auth.next()?.to_str().ok()?.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") || auth.next().is_some() {
            return None;
        }
        let proof = digest(token);
        self.grants
            .iter()
            .find(|(_, g)| {
                g.access_deadline(&proof)
                    .is_some_and(|t| t > Instant::now())
            })
            .map(|(id, _)| *id)
    }

    pub fn attach(&mut self, grant: Uuid, session: Arc<Session>) -> Option<String> {
        self.sweep();
        self.grants.get(&grant)?;
        let id = random();
        self.sessions.insert(
            id.clone(),
            Binding {
                grant,
                session,
                last_used: Instant::now(),
            },
        );
        Some(id)
    }

    pub fn session(
        &mut self,
        grant: Uuid,
        id: &str,
        version: Option<&HeaderValue>,
    ) -> Result<Arc<Session>, StatusCode> {
        self.sweep();
        let binding = self
            .sessions
            .get_mut(id)
            .filter(|b| b.grant == grant)
            .ok_or(StatusCode::NOT_FOUND)?;
        if version.is_some_and(|v| v != binding.session.protocol) {
            return Err(StatusCode::BAD_REQUEST);
        }
        binding.last_used = Instant::now();
        Ok(binding.session.clone())
    }

    pub fn terminate(
        &mut self,
        grant: Uuid,
        id: &str,
        version: Option<&HeaderValue>,
    ) -> StatusCode {
        match self.session(grant, id, version) {
            Ok(session) => {
                self.sessions.remove(id);
                session.stop();
                StatusCode::NO_CONTENT
            }
            Err(status) => status,
        }
    }
}

pub async fn resource(State(app): State<App>) -> Json<Value> {
    Json(json!({
        "resource": app.config.resource(),
        "authorization_servers": [app.config.origin],
        "bearer_methods_supported": ["header"], "scopes_supported": ["mcp"],
    }))
}

pub async fn metadata(State(app): State<App>) -> Json<Value> {
    let origin = &app.config.origin;
    let mut doc = json!({
        "issuer": origin, "authorization_endpoint": format!("{origin}/authorize"),
        "token_endpoint": format!("{origin}/token"), "revocation_endpoint": format!("{origin}/revoke"),
        "response_types_supported": ["code"], "grant_types_supported": ["authorization_code","refresh_token"],
        "code_challenge_methods_supported": ["S256"], "scopes_supported": ["mcp"],
        "token_endpoint_auth_methods_supported": ["client_secret_basic","client_secret_post"],
        "revocation_endpoint_auth_methods_supported": ["client_secret_basic","client_secret_post"],
    });
    if app.config.dynamic() {
        doc["registration_endpoint"] = json!(format!("{origin}/register"));
        doc["token_endpoint_auth_methods_supported"] =
            json!(["client_secret_basic", "client_secret_post", "none"]);
        doc["revocation_endpoint_auth_methods_supported"] =
            doc["token_endpoint_auth_methods_supported"].clone();
    }
    Json(doc)
}

fn error(code: &'static str) -> Response {
    rejection(code, code)
}

fn rejection(code: &'static str, detail: &'static str) -> Response {
    diagnostics::result(detail);
    (StatusCode::BAD_REQUEST, Json(json!({"error":code}))).into_response()
}

fn valid_target(app: &Runtime, resource: Option<&str>, scope: Option<&str>) -> bool {
    // There is only one audience and one default scope. An explicit target
    // must match byte-for-byte, including path, scheme and authority.
    resource.is_none_or(|r| r == app.config.resource()) && scope.is_none_or(|s| s == "mcp")
}

#[derive(Deserialize)]
pub struct Authorization {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    state: String,
    code_challenge: String,
    code_challenge_method: String,
    resource: Option<String>,
    scope: Option<String>,
    prompt: Option<String>,
}

pub async fn authorize(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<Authorization>, QueryRejection>,
) -> Response {
    diagnostics::step("authorize");
    let invalid = |problem: Problem| {
        if headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/html"))
        {
            problem.into_response()
        } else {
            error("invalid_request")
        }
    };
    let Ok(Query(form)) = query else {
        return invalid(Problem::InvalidRequest);
    };
    if form.response_type != "code"
        || form.state.is_empty()
        || form.state.len() > 2048
        || form.code_challenge_method != "S256"
        || form.code_challenge.len() != 43
        || !URL_SAFE_NO_PAD
            .decode(&form.code_challenge)
            .is_ok_and(|b| b.len() == 32)
        || !valid_target(&app, form.resource.as_deref(), form.scope.as_deref())
    {
        return invalid(Problem::InvalidRequest);
    }
    let mut store = app.store.lock().unwrap();
    store.sweep();
    let registered = if app.config.dynamic() {
        store
            .clients
            .get(&form.client_id)
            .is_some_and(|client| client.redirects.contains(&form.redirect_uri))
    } else {
        form.client_id == app.client_id && form.redirect_uri == app.config.redirect_uri
    };
    if !registered {
        if app.config.dynamic() && !store.clients.contains_key(&form.client_id) {
            return invalid(Problem::Registration);
        }
        return invalid(Problem::InvalidRequest);
    }
    if store.forms.len() >= 64 {
        return Problem::Busy.into_response();
    }
    // A browser cookie does not prove which Google account launched the
    // request. Keep an explicit confirmation for new authorization codes.
    let browser = store
        .trusted_browser(&form.client_id, &form.redirect_uri, &headers)
        .filter(|_| {
            form.prompt
                .as_deref()
                .is_none_or(|p| !p.split_whitespace().any(|v| v == "login"))
        })
        .cloned();
    diagnostics::result(if browser.is_some() {
        "confirm-page"
    } else {
        "pair-page"
    });
    let pending = Pending {
        client: form.client_id,
        redirect: form.redirect_uri,
        challenge: form.code_challenge,
        state: form.state,
        expires: Instant::now() + FORM_TTL,
        attempts_left: PAIRING_ATTEMPTS,
        browser,
    };
    show_form(&app, store, pending, false)
}

// Issue a fresh single-use form, never a new authorization request. On a
// retry the original deadline, client, callback, state and PKCE stay pinned.
fn show_form(
    app: &Runtime,
    mut store: std::sync::MutexGuard<'_, Store>,
    pending: Pending,
    remember: bool,
) -> Response {
    let nonce = random();
    let page = pages::FormPage {
        redirect: pending.redirect.clone(),
        returning: pending.browser.is_some(),
        attempts_left: pending.attempts_left,
        remember: store.vault.as_ref().map(|_| remember),
    };
    store.forms.insert(nonce.clone(), pending);
    drop(store);
    page.render(&app.config, &nonce)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
    nonce: String,
    decision: String,
    pairing: Option<String>,
    remember: Option<String>,
}

pub async fn consent(
    State(app): State<App>,
    headers: HeaderMap,
    submission: Result<Form<Consent>, FormRejection>,
) -> Response {
    diagnostics::step("consent");
    let Ok(Form(form)) = submission else {
        // Don't reflect user-supplied inputs in parser diagnostics.
        return Problem::InvalidRequest.into_response();
    };
    let mut store = app.store.lock().unwrap();
    store.sweep();
    let Some(mut pending) = store.forms.remove(&form.nonce) else {
        return Problem::Expired.into_response();
    };
    let mut redirect = Url::parse(&pending.redirect).expect("validated redirect");
    redirect
        .query_pairs_mut()
        .append_pair("state", &pending.state);
    match form.decision.as_str() {
        "deny" => {
            diagnostics::result("declined");
            redirect
                .query_pairs_mut()
                .append_pair("error", "access_denied");
            return Redirect::to(redirect.as_str()).into_response();
        }
        "allow" => {}
        _ => return Problem::InvalidConfirmation.into_response(),
    }
    let remember = store.vault.is_some() && form.remember.as_deref() == Some("yes");
    if (remember || pending.browser.is_some()) && !headers.contains_key(header::ORIGIN) {
        return Problem::Origin.into_response();
    }
    if pending.browser.is_some() {
        // The trusted-browser form has no pairing or remember fields.
        // Never silently treat a submitted code as a passwordless approval.
        if form.pairing.is_some() || form.remember.is_some() {
            return Problem::InvalidConfirmation.into_response();
        }
        if store
            .trusted_browser(&pending.client, &pending.redirect, &headers)
            .is_none()
        {
            return Problem::BrowserExpired.into_response();
        }
    } else if !form
        .pairing
        .as_deref()
        .is_some_and(|code| equal(&app.pairing, code))
    {
        if pending.attempts_left <= 1 {
            return Problem::AttemptsExhausted.into_response();
        }
        diagnostics::result("retry");
        pending.attempts_left -= 1;
        return show_form(&app, store, pending, remember);
    }

    // Only a verified submission can reach issuance. Even a remembered
    // browser gets no new grant until the client completes PKCE at /token.
    if store.codes.len() + store.grants.len() >= 32 {
        return Problem::Busy.into_response();
    }
    diagnostics::result(if remember {
        "paired-saved"
    } else if pending.browser.is_some() {
        "confirmed"
    } else {
        "paired-once"
    });
    let mut cookie = None;
    if remember {
        let (browser, value) = Browser::new(&pending.redirect);
        pending.browser = Some(browser);
        cookie = Some(value);
    }
    let code = random();
    pending.expires = Instant::now() + Duration::from_secs(60);
    store.codes.insert(code.clone(), pending);
    redirect.query_pairs_mut().append_pair("code", &code);
    let mut response = Redirect::to(redirect.as_str()).into_response();
    if let Some(value) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

#[derive(Deserialize)]
pub struct TokenRequest {
    grant_type: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
    refresh_token: Option<String>,
    token: Option<String>,
}

impl TokenRequest {
    fn authenticated_client(&self, app: &Runtime, headers: &HeaderMap) -> Option<String> {
        let mut auth = headers.get_all(header::AUTHORIZATION).iter();
        let (id, secret, method) = if let Some(value) = auth.next() {
            if auth.next().is_some() || self.client_secret.is_some() {
                return None;
            }
            let (scheme, encoded) = value.to_str().ok()?.split_once(' ')?;
            if !scheme.eq_ignore_ascii_case("Basic") {
                return None;
            }
            let decoded = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
            let (id, secret) = decoded.split_once(':')?;
            if self.client_id.as_ref().is_some_and(|form_id| form_id != id) {
                return None;
            }
            (id.to_owned(), secret.to_owned(), "client_secret_basic")
        } else {
            let id = self.client_id.clone()?;
            match self.client_secret.as_ref() {
                Some(secret) => (id, secret.clone(), "client_secret_post"),
                None => (id, String::new(), "none"),
            }
        };
        let valid = if app.config.dynamic() {
            let mut store = app.store.lock().unwrap();
            store.sweep();
            store.clients.get(&id).is_some_and(|client| {
                client.method == method && equal(&client.secret_hash, &digest(&secret))
            })
        } else {
            id == app.client_id && equal(&app.secret, &secret)
        };
        valid.then_some(id)
    }
}

fn invalid_client() -> Response {
    diagnostics::result("invalid_client");
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Basic realm=\"ForgeMCP\"")],
        Json(json!({"error":"invalid_client"})),
    )
        .into_response()
}

fn unavailable() -> Response {
    diagnostics::result("storage");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error":"temporarily_unavailable"})),
    )
        .into_response()
}

pub async fn token(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<TokenRequest>,
) -> Response {
    diagnostics::step(match form.grant_type.as_deref() {
        Some("authorization_code") => "code",
        Some("refresh_token") => "refresh",
        _ => "grant",
    });
    let Some(client) = form.authenticated_client(&app, &headers) else {
        return invalid_client();
    };
    if !valid_target(&app, form.resource.as_deref(), form.scope.as_deref()) {
        let target = if form
            .resource
            .as_ref()
            .is_some_and(|r| r != &app.config.resource())
        {
            "resource-mismatch"
        } else {
            "scope-mismatch"
        };
        return rejection("invalid_target", target);
    }
    let mut store = app.store.lock().unwrap();
    store.sweep();
    match form.grant_type.as_deref() {
        Some("authorization_code") => {
            let Some(pending) = form.code.as_ref().and_then(|code| {
                // An unrelated registration cannot spend another client's code.
                if store.codes.get(code)?.client != client {
                    return None;
                }
                store.codes.remove(code)
            }) else {
                return rejection("invalid_grant", "code-invalid");
            };
            let verifier = form.code_verifier.as_deref().unwrap_or("");
            if form.redirect_uri.as_ref() != Some(&pending.redirect)
                || !(43..=128).contains(&verifier.len())
                || !verifier
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._~".contains(&c))
                || !equal(
                    &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier)),
                    &pending.challenge,
                )
            {
                return rejection("invalid_grant", "exchange-mismatch");
            }
            let (refresh, expires) = if app.config.dynamic() {
                let Some(reg) = store.clients.get(&client) else {
                    return invalid_client();
                };
                (
                    reg.refresh,
                    if store.is_saved(&client) {
                        Instant::now() + GRANT_TTL
                    } else {
                        reg.expires
                    },
                )
            } else {
                (true, Instant::now() + GRANT_TTL)
            };
            if pending.browser.as_ref().is_some_and(|b| !b.live()) {
                return rejection("invalid_grant", "browser-expired");
            }
            let mut grant = Grant {
                client: client.clone(),
                access: String::new(),
                refresh: refresh.then(String::new),
                access_expires: Instant::now(),
                previous_access: Vec::new(),
                expires: pending.browser.as_ref().map_or(expires, Browser::expires),
                browser: pending.browser,
                spent: BTreeSet::new(),
            };
            let response = grant.issue(&app.config.client, None);
            let mut registration_unsaved = false;
            if grant.browser.is_some() || store.has_remembered_grant() {
                // Adding or replacing durable consent must commit before the
                // grant becomes available, including a switch to temporary use.
                if store.save_link(&app.config, &client, Some(&grant)).is_err() {
                    return unavailable();
                }
                store.drop_link();
            } else if store.vault.is_some() && !store.is_saved(&client) {
                // A temporary grant works entirely in memory. Keeping the
                // registration for next launch must not invalidate this login.
                registration_unsaved = store.save_link(&app.config, &client, None).is_err();
            }
            let id = Uuid::new_v4();
            let remembered = grant.browser.is_some();
            store.grants.insert(id, grant);
            if app.config.client == "gemini" {
                let stage = if registration_unsaved {
                    Progress::RegistrationUnsaved
                } else if remembered {
                    Progress::Remembered
                } else {
                    Progress::Authorized
                };
                diagnostics::result(match (registration_unsaved, remembered, refresh) {
                    (true, _, _) => "unsaved",
                    (_, true, true) => "saved-refresh",
                    (_, true, false) => "saved-access",
                    (_, false, true) => "once-refresh",
                    (_, false, false) => "once-access",
                });
                app.notify_panel(id, stage);
            }
            response
        }
        Some("refresh_token") => {
            let refresh = form.refresh_token.as_deref().unwrap_or("");
            let proof = digest(refresh);
            let Some((&id, grant)) = store.grants.iter().find(|(_, g)| {
                g.client == client && g.refresh.as_ref().is_some_and(|t| equal(t, &proof))
            }) else {
                // Reuse of an already rotated public-client credential
                // invalidates its family, including any pending consent.
                if store
                    .grants
                    .values()
                    .any(|g| g.client == client && g.spent.contains(&proof))
                    && store.revoke_link(&app.config, &client).is_err()
                {
                    return unavailable();
                }
                return error("invalid_grant");
            };
            if grant.browser.is_none() {
                diagnostics::result("rotated");
                return store
                    .grants
                    .get_mut(&id)
                    .unwrap()
                    .issue(&app.config.client, None);
            }
            // Google's persistent linking expects stable refresh tokens.
            // Only authenticated confidential clients can use that mode.
            let mut updated = grant.clone();
            let stable = store.clients[&client].method != "none";
            if !stable {
                if updated.spent.len() >= link::MAX_ROTATIONS {
                    return error("invalid_grant");
                }
                updated.spent.insert(proof);
            }
            let response = updated.issue(&app.config.client, stable.then_some(refresh));
            if store
                .save_link(&app.config, &client, Some(&updated))
                .is_err()
            {
                return unavailable();
            }
            store.grants.insert(id, updated);
            diagnostics::result(if stable { "renewed" } else { "rotated" });
            app.notify_panel(id, Progress::Refreshed);
            response
        }
        _ => error("unsupported_grant_type"),
    }
}

pub async fn revoke(
    State(app): State<App>,
    headers: HeaderMap,
    Form(form): Form<TokenRequest>,
) -> Response {
    diagnostics::step("revoke");
    let Some(client) = form.authenticated_client(&app, &headers) else {
        return invalid_client();
    };
    let Some(value) = form.token else {
        return error("invalid_request");
    };
    let proof = digest(&value);
    let mut store = app.store.lock().unwrap();
    store.sweep();
    let matches = |g: &Grant| {
        g.client == client
            && (g.refresh.as_ref().is_some_and(|t| equal(t, &proof))
                || g.access_deadline(&proof).is_some())
    };
    if let Some((&id, grant)) = store.grants.iter().find(|(_, g)| matches(g)) {
        if grant.browser.is_some() && store.revoke_link(&app.config, &client).is_err() {
            return unavailable();
        }
        store.grants.remove(&id);
        store.sweep();
        diagnostics::result("revoked");
        if app.config.client == "gemini" {
            app.notify_panel(id, Progress::Revoked);
        }
    } else {
        diagnostics::result("no-match");
    }
    StatusCode::OK.into_response()
}

#[cfg(test)]
impl Store {
    pub fn issued(&self) -> (usize, usize, usize) {
        (self.codes.len(), self.grants.len(), self.sessions.len())
    }
    pub fn form_deadline(&self, nonce: &str) -> Option<Instant> {
        self.forms.get(nonce).map(|pending| pending.expires)
    }
    pub fn expire_forms(&mut self) {
        for pending in self.forms.values_mut() {
            pending.expires = Instant::now();
        }
    }
    pub fn expire_access(&mut self) {
        for grant in self.grants.values_mut() {
            grant.access_expires = Instant::now();
            grant.previous_access.clear();
        }
    }
    pub fn expire_codes(&mut self) {
        for pending in self.codes.values_mut() {
            pending.expires = Instant::now();
        }
    }
    pub fn expire_grants(&mut self) {
        for grant in self.grants.values_mut() {
            grant.expires = Instant::now();
        }
    }
}
