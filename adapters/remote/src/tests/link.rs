use super::*;
use std::path::Path;
use tempfile::TempDir;

const KEY: [u8; 32] = [37; 32];

fn options(dir: &Path, origin: &str, limit: &str) -> Config {
    let mut cfg = config("gemini", origin, CALLBACK).unwrap();
    cfg.redirect_uri.clear();
    cfg.panel_events = true;
    cfg.max_access = limit.into();
    cfg.data_root = Some(dir.join("projects"));
    cfg.gemini_state = Some(dir.join("gemini.link"));
    cfg
}

fn restart(cfg: Config, key: &[u8; 32]) -> Result<App> {
    let app = Runtime::new(cfg);
    app.store.lock().unwrap().load_link(&app.config, key)?;
    Ok(app)
}

fn start(dir: &Path) -> App {
    restart(options(dir, ORIGIN, "read-only"), &KEY).unwrap()
}

fn status(app: &App) -> &'static str {
    app.store.lock().unwrap().link_status()
}

fn valid(app: &App, token: &Value) -> bool {
    let mut headers = axum::http::HeaderMap::new();
    let value = format!("Bearer {}", token["access_token"].as_str().unwrap());
    headers.insert(header::AUTHORIZATION, value.parse().unwrap());
    app.store.lock().unwrap().authenticate(&headers).is_some()
}

struct Client {
    id: String,
    auth: String,
}

impl Client {
    async fn new(app: &App, method: &str) -> Self {
        let registration = register(
            app,
            json!({
                "redirect_uris":[CALLBACK, "https://oauth-redirect.googleusercontent.com/a/other"],
                "grant_types":["authorization_code","refresh_token"],
                "token_endpoint_auth_method":method
            }),
        )
        .await;
        assert_eq!(registration.status(), 201);
        let data = decoded(registration).await;
        let id = data["client_id"].as_str().unwrap().to_string();
        let mut auth = format!("client_id={id}");
        if let Some(secret) = data["client_secret"].as_str() {
            auth.push_str(&format!("&client_secret={secret}"));
        }
        Self { id, auth }
    }

    async fn page(&self, app: &App, cookie: &str) -> Response {
        let uri = auth_uri(app).replace(&app.client_id, &self.id);
        call(app, Method::GET, &uri, "", &[("cookie", cookie)]).await
    }

    async fn permit(&self, app: &App, cookie: &str, option: &str) -> Response {
        let form = body(self.page(app, cookie).await).await;
        self.submit(app, cookie, page_nonce(&form), option).await
    }

    async fn submit(&self, app: &App, cookie: &str, nonce: &str, option: &str) -> Response {
        let data = format!("nonce={nonce}&decision=allow&{option}");
        call(
            app,
            Method::POST,
            "/authorize",
            &data,
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("origin", ORIGIN),
                ("cookie", cookie),
            ],
        )
        .await
    }

    async fn pair(&self, app: &App) -> (String, String) {
        let response = self
            .permit(app, "", &format!("pairing={}&remember=yes", app.pairing))
            .await;
        let header = response.headers()[header::SET_COOKIE].to_str().unwrap();
        for expected in [
            "__Host-",
            "Secure",
            "HttpOnly",
            "SameSite=Lax",
            "Path=/",
            "Max-Age=2592000",
        ] {
            assert!(header.contains(expected));
        }
        assert!(!header.contains("Domain="));
        (
            header.split(';').next().unwrap().to_owned(),
            self.exchange(&response),
        )
    }

    fn exchange(&self, response: &Response) -> String {
        assert_eq!(response.status(), 303);
        let url = Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let fields: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(fields["state"], "state&test");
        format!("{}&{}", self.auth, exchange(&fields["code"]))
    }

    async fn refresh(&self, app: &App, tokens: &Value) -> Response {
        let req = format!(
            "{}&grant_type=refresh_token&refresh_token={}",
            self.auth,
            tokens["refresh_token"].as_str().unwrap()
        );
        post(app, "/token", &req, false).await
    }

    async fn pair_once(&self, app: &App) -> Value {
        let approval = self
            .permit(app, "", &format!("pairing={}", app.pairing))
            .await;
        assert!(!approval.headers().contains_key(header::SET_COOKIE));
        let response = post(app, "/token", &self.exchange(&approval), false).await;
        assert_eq!(response.status(), 200);
        decoded(response).await
    }

    async fn remember(&self, app: &App) -> (String, Value) {
        let (cookie, request) = self.pair(app).await;
        let tokens = post(app, "/token", &request, false).await;
        assert_eq!(tokens.status(), 200);
        (cookie, decoded(tokens).await)
    }
}

#[test]
fn link_key_pipe_and_profile_are_strict() {
    let mut input = vec![b'K'];
    input.extend(KEY);
    assert_eq!(read_link_key(input.as_slice()).unwrap(), KEY);
    let bom = [vec![0xef, 0xbb, 0xbf], input.clone()].concat();
    assert_eq!(read_link_key(bom.as_slice()).unwrap(), KEY);
    assert!(read_link_key(&input[..32]).is_err());
    assert!(read_link_key(&input[1..]).is_err());

    let dir = TempDir::new().unwrap();
    let exe = std::env::current_exe().unwrap();
    let data = dir.path().join("projects");
    let file = dir.path().join("saved");
    let args = [
        "--core",
        exe.to_str().unwrap(),
        "--origin",
        ORIGIN,
        "--gemini-state",
        file.to_str().unwrap(),
        "--client",
        "gemini",
    ];
    let parse = |extra: &[&str]| Config::parse(args.iter().chain(extra).map(|a| a.to_string()));
    let root = data.to_str().unwrap();
    assert!(parse(&["--panel-events", "--data-root", root]).is_ok());
    assert!(parse(&["--data-root", root]).is_err());
    assert!(parse(&["--panel-events"]).is_err());
    assert!(
        parse(&[
            "--panel-events",
            "--data-root",
            root,
            "--redirect-uri",
            CALLBACK
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--panel-events",
            "--data-root",
            dir.path().to_str().unwrap()
        ])
        .is_err()
    );
    let mut other = args;
    other[7] = "other";
    assert!(
        Config::parse(
            other
                .into_iter()
                .chain([
                    "--panel-events",
                    "--data-root",
                    root,
                    "--redirect-uri",
                    CALLBACK
                ])
                .map(str::to_owned)
        )
        .is_err()
    );
}

#[tokio::test]
async fn unfinished_pairing_leaves_no_saved_registration() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let page = body(client.page(&app, "").await).await;
    assert!(page.contains("name=\"remember\"") && !page.contains(" checked"));
    let temporary_service = dynamic();
    let ordinary = Client::new(&temporary_service, "none").await;
    assert!(
        !body(ordinary.page(&temporary_service, "").await)
            .await
            .contains("name=\"remember\"")
    );
    // Closing the browser before the client completes linking saves nothing.
    let (cookie, _) = client.pair(&app).await;
    assert_eq!(status(&app), "none");
    assert!(!app.config.gemini_state.as_ref().unwrap().exists());
    drop(app);
    let app = start(dir.path());
    assert_eq!(client.page(&app, &cookie).await.status(), 400);
    let uri = auth_uri(&app).replace(&app.client_id, &client.id);
    let stale = call(&app, Method::GET, &uri, "", &[("accept", "text/html")]).await;
    assert_eq!(stale.status(), 400);
    let message = body(stale).await;
    assert!(message.contains("移除旧应用") && !message.contains(&client.id));
}

#[tokio::test]
async fn temporary_pairing_keeps_the_same_app_but_requires_a_new_code_after_restart() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let first = client.pair_once(&app).await;
    assert!(valid(&app, &first));
    let registration = std::fs::read(app.config.gemini_state.as_ref().unwrap()).unwrap();
    let old_pairing = app.pairing.clone();
    drop(app);

    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    assert_ne!(app.pairing, old_pairing);
    let page = client.page(&app, "").await;
    assert_eq!(page.status(), 200);
    let html = body(page).await;
    assert!(html.contains("name=\"pairing\"") && !html.contains(" checked"));
    let second = client.pair_once(&app).await;
    assert!(valid(&app, &second));
    assert_ne!(first["access_token"], second["access_token"]);
    assert_eq!(
        registration,
        std::fs::read(app.config.gemini_state.as_ref().unwrap()).unwrap()
    );
    drop(app);

    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    let (_, remembered) = client.remember(&app).await;
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "remembered");
    assert!(valid(&app, &remembered));
}

#[tokio::test]
async fn temporary_pairing_can_connect_while_registration_storage_is_unavailable() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().join("connections");
    let app = start(&root);
    let client = Client::new(&app, "client_secret_post").await;
    let tokens = client.pair_once(&app).await;
    assert!(valid(&app, &tokens));
    assert_eq!(status(&app), "none");

    std::fs::create_dir(&root).unwrap();
    let next = client.pair_once(&app).await;
    assert!(valid(&app, &next));
    drop(app);
    let app = start(&root);
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}

#[tokio::test]
async fn remembering_a_connection_still_requires_durable_storage() {
    let dir = TempDir::new().unwrap();
    let app = start(&dir.path().join("connections"));
    let client = Client::new(&app, "client_secret_post").await;
    let (_, request) = client.pair(&app).await;
    assert_eq!(post(&app, "/token", &request, false).await.status(), 503);
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}

#[tokio::test]
async fn temporary_pairing_replaces_a_remembered_approval_with_registration_only() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    client.remember(&app).await;
    assert_eq!(status(&app), "remembered");
    let temporary = client.pair_once(&app).await;
    assert!(valid(&app, &temporary));
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 1, 0));
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}

#[tokio::test]
async fn retry_preserves_the_choice_but_only_the_successful_submission_can_opt_in() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "none").await;
    let retry = client.permit(&app, "", "pairing=typo&remember=yes").await;
    assert_eq!(retry.status(), 403);
    let page = body(retry).await;
    assert!(page.contains(r#"name="remember" value="yes" checked"#));
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    let temporary = client
        .submit(
            &app,
            "",
            page_nonce(&page),
            &format!("pairing={}", app.pairing),
        )
        .await;
    assert!(!temporary.headers().contains_key(header::SET_COOKIE));
    let tokens = post(&app, "/token", &client.exchange(&temporary), false).await;
    assert_eq!(tokens.status(), 200);
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
}

#[tokio::test]
async fn remembered_link_refreshes_after_restart_and_requires_bound_browser_confirmation() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (cookie, tokens) = client.remember(&app).await;
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "remembered");
    assert!(valid(&app, &tokens));
    let fresh_browser = body(client.page(&app, "").await).await;
    assert!(fresh_browser.contains("name=\"pairing\""));
    let uri = auth_uri(&app).replace(&app.client_id, &client.id);
    for target in [
        uri.replace("/r/fixture", "/a/other"),
        format!("{uri}&prompt=login"),
    ] {
        let page = call(&app, Method::GET, &target, "", &[("cookie", &cookie)]).await;
        assert!(body(page).await.contains("name=\"pairing\""));
    }
    let page = body(client.page(&app, &cookie).await).await;
    assert!(page.contains("继续连接") && !page.contains("name=\"pairing\""));
    assert!(!page.contains("name=\"remember\""));
    app.store.lock().unwrap().expire_access();
    assert!(!valid(&app, &tokens));
    let renewed = decoded(client.refresh(&app, &tokens).await).await;
    assert_eq!(renewed["refresh_token"], tokens["refresh_token"]);
    assert_ne!(renewed["access_token"], tokens["access_token"]);
    assert!(valid(&app, &renewed));
    let approval = client.permit(&app, &cookie, "").await;
    let exchange = client.exchange(&approval);
    let linked = decoded(post(&app, "/token", &exchange, false).await).await;
    assert!(valid(&app, &linked) && !valid(&app, &renewed));
    assert_eq!(client.refresh(&app, &renewed).await.status(), 400);
}

#[tokio::test]
async fn google_account_linking_format_for_token_exchange_refresh_and_reconnection() {
    async fn check(response: Response) -> Value {
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/json;charset=UTF-8"
        );
        let value = decoded(response).await;
        assert_eq!(value["token_type"], "bearer");
        assert!(
            value["expires_in"]
                .as_u64()
                .is_some_and(|s| (1..=900).contains(&s))
        );
        for key in ["access_token", "refresh_token"] {
            assert!(value[key].as_str().is_some_and(|v| !v.is_empty()));
        }
        value
    }

    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (cookie, request) = client.pair(&app).await;
    let tokens = check(post(&app, "/token", &request, false).await).await;
    let updated = check(client.refresh(&app, &tokens).await).await;
    assert_eq!(tokens["refresh_token"], updated["refresh_token"]);
    drop(app);

    let app = start(dir.path());
    let confirmation = client.permit(&app, &cookie, "").await;
    let request = client.exchange(&confirmation);
    let reconnected = check(post(&app, "/token", &request, false).await).await;
    assert!(valid(&app, &reconnected));
}

#[tokio::test]
async fn early_gemini_refresh_keeps_in_flight_requests_on_the_same_approval() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (_, initial) = client.remember(&app).await;
    // Separate Google workers may refresh before the other has finished setup.
    let first = decoded(client.refresh(&app, &initial).await).await;
    let second = decoded(client.refresh(&app, &initial).await).await;
    assert_ne!(first["access_token"], second["access_token"]);
    for tokens in [&initial, &first, &second] {
        assert_eq!(tokens["refresh_token"], initial["refresh_token"]);
        assert!(valid(&app, tokens));
    }
    assert_eq!(app.store.lock().unwrap().issued(), (0, 1, 0));
    drop(app);

    let app = start(dir.path());
    for tokens in [&initial, &first, &second] {
        assert!(valid(&app, tokens));
    }
    let revoke = format!(
        "{}&token={}",
        client.auth,
        first["access_token"].as_str().unwrap()
    );
    assert_eq!(post(&app, "/revoke", &revoke, false).await.status(), 200);
    assert_eq!(status(&app), "registered");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    drop(app);
    assert_eq!(status(&start(dir.path())), "registered");
}

#[tokio::test]
async fn access_expiry_allows_refresh_but_pairing_expiry_requires_a_new_code() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (cookie, tokens) = client.remember(&app).await;
    app.store.lock().unwrap().expire_saved(false);
    drop(app);
    let app = start(dir.path());
    assert!(!valid(&app, &tokens));
    let renewed = decoded(client.refresh(&app, &tokens).await).await;
    assert!(valid(&app, &renewed));
    app.store.lock().unwrap().expire_saved(true);
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert!(!valid(&app, &renewed));
    assert_eq!(client.refresh(&app, &renewed).await.status(), 400);
    assert!(
        body(client.page(&app, &cookie).await)
            .await
            .contains("name=\"pairing\"")
    );
    let (_, fresh) = client.remember(&app).await;
    assert!(valid(&app, &fresh));
}

#[tokio::test]
async fn changing_ceiling_drops_trust_without_losing_the_registration() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (cookie, tokens) = client.remember(&app).await;
    let other = Client::new(&app, "none").await;
    drop(app);

    let another_site = restart(
        options(dir.path(), "https://different.test", "read-only"),
        &KEY,
    )
    .unwrap();
    assert_eq!(status(&another_site), "none");
    assert!(!valid(&another_site, &tokens));
    let mut cfg = options(dir.path(), ORIGIN, "read-only");
    cfg.data_root = Some(dir.path().join("other"));
    assert_eq!(status(&restart(cfg, &KEY).unwrap()), "none");

    let app = restart(options(dir.path(), ORIGIN, "edit"), &KEY).unwrap();
    assert_eq!(status(&app), "registered");
    assert_eq!(other.page(&app, &cookie).await.status(), 400);
    assert!(!valid(&app, &tokens));
    assert_eq!(client.refresh(&app, &tokens).await.status(), 400);
    assert!(
        body(client.page(&app, &cookie).await)
            .await
            .contains("name=\"pairing\"")
    );
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert!(!valid(&app, &tokens));
    let (_, tokens) = client.remember(&app).await;
    assert!(valid(&app, &tokens));
}

#[tokio::test]
async fn saved_link_protects_credentials_and_retains_registration_after_logout() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "client_secret_post").await;
    let (cookie, tokens) = client.remember(&app).await;
    let path = app.config.gemini_state.clone().unwrap();
    let mut stored = std::fs::read(&path).unwrap();
    let text = String::from_utf8_lossy(&stored);
    for value in [
        &client.id,
        &app.pairing,
        client.auth.split_once("client_secret=").unwrap().1,
        cookie.split_once('=').unwrap().1,
        tokens["access_token"].as_str().unwrap(),
        tokens["refresh_token"].as_str().unwrap(),
    ] {
        assert!(!text.contains(value));
    }
    let cfg = || options(dir.path(), ORIGIN, "read-only");
    assert!(restart(cfg(), &[1; 32]).is_err());
    for _ in 0..36 {
        Client::new(&app, "none").await;
    }
    let revoke = format!(
        "{}&token={}",
        client.auth,
        tokens["access_token"].as_str().unwrap()
    );
    assert_eq!(post(&app, "/revoke", &revoke, false).await.status(), 200);
    drop(app);
    let app = start(dir.path());
    assert_eq!(status(&app), "registered");
    assert!(!valid(&app, &tokens));
    assert!(
        body(client.page(&app, &cookie).await)
            .await
            .contains("name=\"pairing\"")
    );
    drop(app);
    stored[12] ^= 1;
    std::fs::write(&path, stored).unwrap();
    assert!(restart(cfg(), &KEY).is_err());
}

#[tokio::test]
async fn public_client_can_renew_a_saved_connection_after_restart() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let client = Client::new(&app, "none").await;
    let (_, tokens) = client.remember(&app).await;
    let updated = decoded(client.refresh(&app, &tokens).await).await;
    assert_ne!(updated["refresh_token"], tokens["refresh_token"]);
    drop(app);

    let app = start(dir.path());
    let fresh = decoded(client.refresh(&app, &updated).await).await;
    assert!(valid(&app, &fresh));
    assert_ne!(fresh["refresh_token"], updated["refresh_token"]);
    assert_eq!(status(&app), "remembered");
}

#[tokio::test]
async fn a_new_saved_pairing_supersedes_only_the_saved_grant() {
    let dir = TempDir::new().unwrap();
    let app = start(dir.path());
    let original = Client::new(&app, "client_secret_post").await;
    let (_, first) = original.remember(&app).await;
    let second = Client::new(&app, "none").await;
    let (_, last) = second.remember(&app).await;
    assert!(!valid(&app, &first));
    assert!(valid(&app, &last));
    assert_eq!(original.refresh(&app, &first).await.status(), 400);
    drop(app);
    let app = start(dir.path());
    assert_eq!(original.page(&app, "").await.status(), 400);
    assert!(valid(&app, &last));
}
