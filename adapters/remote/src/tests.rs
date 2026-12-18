use super::*;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request as HttpRequest};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use url::Url;

mod link;
mod pairing;

const ORIGIN: &str = "https://connect.example.test";
const CALLBACK: &str = "https://oauth-redirect.googleusercontent.com/r/fixture";
const VERIFIER: &str = "abcdefghijklmno_pqrstu-vwxyz.0123456789~abcdefg";

fn config(client: &str, origin: &str, redirect: &str) -> Result<Config> {
    let exe = std::env::current_exe().unwrap();
    Config::parse(
        [
            "--core",
            exe.to_str().unwrap(),
            "--client",
            client,
            "--origin",
            origin,
            "--redirect-uri",
            redirect,
        ]
        .into_iter()
        .map(str::to_owned),
    )
}

fn fixture() -> App {
    Runtime::new(config("gemini", ORIGIN, CALLBACK).unwrap())
}

#[test]
fn panel_events_are_local_opt_in_only() {
    assert!(!config("gemini", ORIGIN, CALLBACK).unwrap().panel_events);
    let exe = std::env::current_exe().unwrap();
    let args = [
        "--core",
        exe.to_str().unwrap(),
        "--origin",
        ORIGIN,
        "--client",
        "gemini",
    ];
    let parse = |flags: &[&str]| Config::parse(args.iter().chain(flags).map(|s| (*s).to_owned()));
    assert!(parse(&["--panel-events"]).unwrap().panel_events);
    assert!(parse(&["--panel-events", "--panel-events"]).is_err());
    assert!(parse(&["--panel-events", "yes"]).is_err());
    assert!(!parse(&["--panel-events"]).unwrap().gemini_log);
    assert!(parse(&["--gemini-log"]).is_err());
    assert!(
        parse(&["--panel-events", "--gemini-log"])
            .unwrap()
            .gemini_log
    );
    assert!(parse(&["--panel-events", "--gemini-log", "--gemini-log"]).is_err());
}

#[test]
fn only_local_configuration_selects_a_non_reserved_client_and_specific_https_callback() {
    let good = config("gemini", ORIGIN, CALLBACK).unwrap();
    assert_eq!(good.max_access, "read-only");
    assert_eq!(good.resource(), format!("{ORIGIN}/mcp"));
    for id in ["gateway", "local", "../local", "Gemini", "a b", "-option"] {
        assert!(config(id, ORIGIN, CALLBACK).is_err());
    }
    for origin in [
        "http://bad.test",
        "https://login@origin.test",
        "https://origin.test/path",
        "https://origin.test/?x=1",
        "https://*.example.test",
    ] {
        assert!(config("gemini", origin, CALLBACK).is_err());
    }
    for redirect in [
        "https://oauth-redirect.googleusercontent.com.other.test/r/app",
        "https://oauth-redirect.googleusercontent.com/r/*",
        "https://oauth-redirect.googleusercontent.com/r/",
        "https://oauth-redirect.googleusercontent.com/b/id",
        "http://client.test",
        "https://client.test/callback#fragment",
    ] {
        assert!(config("gemini", ORIGIN, redirect).is_err());
    }
    assert!(config("other", ORIGIN, "https://client.test/callback").is_ok());
}

async fn call(
    app: &App,
    method: Method,
    route: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Response {
    let mut builder = HttpRequest::builder().method(method).uri(route);
    for &(k, v) in headers {
        builder = builder.header(k, v);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = router(app.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    response
}

async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn decoded(response: Response) -> Value {
    serde_json::from_str(&body(response).await).unwrap()
}

fn auth_uri(app: &App) -> String {
    let hash = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER));
    format!(
        "/authorize?client_id={}&redirect_uri={CALLBACK}&state=state%26test&resource={ORIGIN}/mcp&response_type=code&code_challenge={hash}&code_challenge_method=S256&scope=mcp",
        app.client_id
    )
}

async fn nonce(app: &App) -> String {
    client_nonce(app, &app.client_id).await
}

async fn client_nonce(app: &App, id: &str) -> String {
    let url = auth_uri(app).replace(&app.client_id, id);
    let form = call(app, Method::GET, &url, "", &[]).await;
    assert_eq!(form.status(), 200);
    assert_eq!(form.headers()[header::REFERRER_POLICY], "strict-origin");
    assert!(
        form.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("frame-ancestors 'none'")
    );
    let policy = form.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let text = body(form).await;
    let css = text
        .split_once("<style>")
        .unwrap()
        .1
        .split_once("</style>")
        .unwrap()
        .0;
    let digest = STANDARD.encode(Sha256::digest(css));
    assert!(policy.contains(&format!("style-src 'sha256-{digest}'")));
    assert!(!policy.contains("unsafe-inline"));
    assert!(text.contains("只读") && text.contains("oauth-redirect.googleusercontent.com"));
    assert!(text.contains(if app.config.dynamic() {
        "显示配对码"
    } else {
        "显示凭据"
    }));
    assert!(
        !text.contains(&app.pairing) && !text.contains(&app.secret) && !text.contains(VERIFIER)
    );
    page_nonce(&text).to_owned()
}

fn page_nonce(text: &str) -> &str {
    text.split_once("name=\"nonce\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
}

async fn post(app: &App, url: &str, fields: &str, basic: bool) -> Response {
    let auth = format!(
        "Basic {}",
        STANDARD.encode(format!("{}:{}", app.client_id, app.secret))
    );
    let mut headers = vec![("content-type", "application/x-www-form-urlencoded")];
    if basic {
        headers.push(("authorization", &auth));
    }
    call(app, Method::POST, url, fields, &headers).await
}

async fn code(app: &App) -> String {
    let form = format!(
        "nonce={}&decision=allow&pairing={}",
        nonce(app).await,
        app.pairing
    );
    let result = post(app, "/authorize", &form, false).await;
    assert_eq!(result.status(), 303);
    assert_eq!(post(app, "/authorize", &form, false).await.status(), 400);
    let url = Url::parse(result.headers()["location"].to_str().unwrap()).unwrap();
    assert_eq!(url.as_str().split('?').next(), Some(CALLBACK));
    assert!(
        url.query_pairs()
            .any(|(k, v)| k == "state" && v == "state&test")
    );
    url.query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned()
}

fn exchange(code: &str) -> String {
    format!(
        "grant_type=authorization_code&redirect_uri={CALLBACK}&code_verifier={VERIFIER}&code={code}&resource={ORIGIN}/mcp"
    )
}

#[tokio::test]
async fn discovery_identifies_the_configured_resource_and_issuer() {
    let app = fixture();
    let denied = call(&app, Method::POST, "/mcp", "", &[]).await;
    assert_eq!(denied.status(), 401);
    assert!(
        denied.headers()["www-authenticate"]
            .to_str()
            .unwrap()
            .contains(&format!(
                "{ORIGIN}/.well-known/oauth-protected-resource/mcp"
            ))
    );
    for path in [
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-protected-resource/mcp",
    ] {
        let value = decoded(call(&app, Method::GET, path, "", &[]).await).await;
        assert_eq!(value["resource"], format!("{ORIGIN}/mcp"));
        assert_eq!(value["authorization_servers"], json!([ORIGIN]));
    }
    let meta = decoded(
        call(
            &app,
            Method::GET,
            "/.well-known/oauth-authorization-server",
            "",
            &[],
        )
        .await,
    )
    .await;
    assert_eq!(meta["issuer"], ORIGIN);
    assert_eq!(meta["code_challenge_methods_supported"], json!(["S256"]));
    assert!(meta.get("registration_endpoint").is_none());
}

#[tokio::test]
async fn consent_form_preserves_its_origin_but_redirect_drops_the_referrer() {
    let app = dynamic();
    let client = decoded(register(&app, json!({"redirect_uris":[CALLBACK]})).await).await;
    let nonce = client_nonce(&app, client["client_id"].as_str().unwrap()).await;
    let form = format!("nonce={nonce}&decision=allow&pairing={}", app.pairing);
    let headers = [
        ("content-type", "application/x-www-form-urlencoded"),
        ("origin", ORIGIN),
        ("referer", "https://connect.example.test/"),
    ];
    let redirect = call(&app, Method::POST, "/authorize", &form, &headers).await;
    assert_eq!(redirect.status(), StatusCode::SEE_OTHER);
    assert_eq!(redirect.headers()[header::REFERRER_POLICY], "no-referrer");
    let location = redirect.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(location.split_once('?').unwrap().0, CALLBACK);
}

#[tokio::test]
async fn authorization_requires_valid_metadata_and_a_current_code() {
    let app = fixture();
    let uri = auth_uri(&app);
    for invalid in [
        uri.replace("S256", "plain"),
        uri.replace(CALLBACK, "https://other.test"),
        uri.replace(ORIGIN, "https://other.test"),
        uri.replace("scope=mcp", "scope=admin"),
        uri.replace(&app.client_id, "other"),
        format!("{uri}&resource={ORIGIN}/mcp"),
    ] {
        assert_eq!(
            call(&app, Method::GET, &invalid, "", &[]).await.status(),
            400
        );
    }
    let expired = exchange(&code(&app).await);
    app.store.lock().unwrap().expire_codes();
    assert_eq!(post(&app, "/token", &expired, true).await.status(), 400);
}

#[tokio::test]
async fn temporary_connection_supports_expiry_renewal_and_logout() {
    let app = fixture();
    let req = format!(
        "{}&client_id={}&client_secret={}",
        exchange(&code(&app).await),
        app.client_id,
        app.secret
    );
    let tokens = decoded(post(&app, "/token", &req, false).await).await;
    assert_eq!(tokens["token_type"], "bearer");
    assert_eq!(app.store.lock().unwrap().issued(), (0, 1, 0));
    let auth = format!("Bearer {}", tokens["access_token"].as_str().unwrap());
    let headers = [
        ("authorization", auth.as_str()),
        ("content-type", "application/json"),
    ];
    let check = || call(&app, Method::POST, "/mcp", "{}", &headers);
    assert_eq!(check().await.status(), 200);
    assert_eq!(
        call(&app, Method::GET, "/mcp", "", &headers).await.status(),
        405
    );
    app.store.lock().unwrap().expire_access();
    assert_eq!(check().await.status(), 401);
    let refresh = |value: &Value| {
        format!(
            "grant_type=refresh_token&refresh_token={}",
            value["refresh_token"].as_str().unwrap()
        )
    };
    let rotated = decoded(post(&app, "/token", &refresh(&tokens), true).await).await;
    assert_ne!(rotated["access_token"], tokens["access_token"]);
    assert_ne!(rotated["refresh_token"], tokens["refresh_token"]);
    let revoke = format!("token={}", rotated["access_token"].as_str().unwrap());
    assert_eq!(post(&app, "/revoke", &revoke, true).await.status(), 200);
    assert_eq!(app.store.lock().unwrap().issued(), (0, 0, 0));
    let fresh = decoded(post(&app, "/token", &exchange(&code(&app).await), true).await).await;
    app.store.lock().unwrap().expire_grants();
    assert_eq!(
        post(&app, "/token", &refresh(&fresh), true).await.status(),
        400
    );
}

fn dynamic() -> App {
    let exe = std::env::current_exe().unwrap();
    let args = [
        "--core",
        exe.to_str().unwrap(),
        "--client",
        "gemini",
        "--origin",
        ORIGIN,
    ];
    Runtime::new(Config::parse(args.into_iter().map(str::to_owned)).unwrap())
}

async fn register(app: &App, input: Value) -> Response {
    call(
        app,
        Method::POST,
        "/register",
        &input.to_string(),
        &[("content-type", "application/json")],
    )
    .await
}

#[tokio::test]
async fn gemini_dynamic_registration_pins_only_specific_google_callbacks() {
    let app = dynamic();
    let doc = decoded(
        call(
            &app,
            Method::GET,
            "/.well-known/oauth-authorization-server",
            "",
            &[],
        )
        .await,
    )
    .await;
    assert_eq!(doc["registration_endpoint"], format!("{ORIGIN}/register"));
    let redirects: Vec<_> = config::GOOGLE_ORIGINS
        .iter()
        .flat_map(|origin| [format!("{origin}/r/fixture"), format!("{origin}/a/fixture")])
        .collect();
    let payload = json!({"redirect_uris":redirects, "token_endpoint_auth_method":"client_secret_post",
        "grant_types":["authorization_code","refresh_token"],"response_types":["code"]});
    assert_eq!(register(&fixture(), payload.clone()).await.status(), 404);
    for bad in [
        "https://oauth-redirect.googleusercontent.com.evil.test/r/id",
        "https://oauth-redirect.googleusercontent.com/r/..",
        "https://oauth-redirect.googleusercontent.com/a/*",
        "https://oauth-redirect.googleusercontent.com/r/id?next=example.test",
        "https://oauth-redirect.googleusercontent.com/r/%2e%2e%2f",
        "http://oauth-redirect.googleusercontent.com/a/id",
    ] {
        let reply = register(&app, json!({"redirect_uris":[CALLBACK,bad]})).await;
        assert_eq!(reply.status(), 400);
    }
    assert_eq!(
        register(
            &app,
            json!({"redirect_uris":[CALLBACK],"grant_types":["client_credentials"]})
        )
        .await
        .status(),
        400
    );
    let first = register(&app, payload).await;
    assert_eq!(first.status(), 201);
    let creds = decoded(first).await;
    assert_eq!(creds["redirect_uris"], json!(redirects));
    assert!(creds["client_secret"].is_string());
    let url = auth_uri(&app).replace(&app.client_id, creds["client_id"].as_str().unwrap());
    assert_eq!(
        call(
            &app,
            Method::GET,
            &url.replace("/r/fixture", "/r/other"),
            "",
            &[]
        )
        .await
        .status(),
        400
    );
    let html = body(call(&app, Method::GET, &url, "", &[]).await).await;
    let nonce = page_nonce(&html);
    let form = format!("nonce={nonce}&decision=allow&pairing={}", app.pairing);
    let reply = post(&app, "/authorize", &form, false).await;
    let callback = Url::parse(reply.headers()["location"].to_str().unwrap()).unwrap();
    let value = callback
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    let credentials = format!(
        "client_id={}&client_secret={}",
        creds["client_id"].as_str().unwrap(),
        creds["client_secret"].as_str().unwrap()
    );
    let request = format!("{credentials}&{}", exchange(&value));
    let tokens = decoded(post(&app, "/token", &request, false).await).await;
    assert!(tokens["access_token"].is_string());
    let refresh = format!(
        "{credentials}&grant_type=refresh_token&refresh_token={}",
        tokens["refresh_token"].as_str().unwrap()
    );
    assert_eq!(post(&app, "/token", &refresh, false).await.status(), 200);
}

#[tokio::test]
async fn pending_consent_public_pkce_and_active_clients_survive_abandoned_registrations() {
    let app = dynamic();
    let payload = json!({"redirect_uris":[CALLBACK],"token_endpoint_auth_method":"none"});
    let client = decoded(register(&app, payload.clone()).await).await;
    assert!(client.get("client_secret").is_none());
    let id = client["client_id"].as_str().unwrap();
    let nonce = client_nonce(&app, id).await;
    async fn fill(app: &App, payload: &Value) {
        for _ in 0..36 {
            assert_eq!(register(app, payload.clone()).await.status(), 201);
        }
    }
    fill(&app, &payload).await;
    let form = format!("nonce={nonce}&decision=allow&pairing={}", app.pairing);
    let reply = post(&app, "/authorize", &form, false).await;
    assert_eq!(reply.status(), 303);
    let callback = Url::parse(reply.headers()["location"].to_str().unwrap()).unwrap();
    let value = callback
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    fill(&app, &payload).await;
    let request = format!("client_id={id}&{}", exchange(&value));
    let tokens = decoded(post(&app, "/token", &request, false).await).await;
    assert!(tokens.get("refresh_token").is_none());
    let token = tokens["access_token"].as_str().unwrap();
    fill(&app, &payload).await;
    let headers = [
        ("authorization", format!("Bearer {token}")),
        ("content-type", "application/json".to_owned()),
    ];
    let headers = headers.each_ref().map(|(k, v)| (*k, v.as_str()));
    assert_eq!(
        call(&app, Method::POST, "/mcp", "{}", &headers)
            .await
            .status(),
        200
    );
    let revoke = format!("client_id={id}&token={token}");
    assert_eq!(post(&app, "/revoke", &revoke, false).await.status(), 200);
    assert_eq!(
        call(&app, Method::POST, "/mcp", "{}", &headers)
            .await
            .status(),
        401
    );
}

#[tokio::test]
async fn access_is_rechecked_after_receiving_the_body() {
    use tokio::io::AsyncWriteExt;
    use tokio_util::io::ReaderStream;
    let app = fixture();
    let tokens = decoded(post(&app, "/token", &exchange(&code(&app).await), true).await).await;
    let (mut sender, receiver) = tokio::io::duplex(256);
    let request = HttpRequest::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header(
            "authorization",
            format!("Bearer {}", tokens["access_token"].as_str().unwrap()),
        )
        .header("content-type", "application/json")
        .body(Body::from_stream(ReaderStream::new(receiver)))
        .unwrap();
    let response = router(app.clone()).oneshot(request);
    tokio::pin!(response);
    // Accept the headers, but keep the request body open across token expiry.
    tokio::select! {
        biased;
        _ = &mut response => panic!("MCP request completed before body was sent"),
        _ = std::future::ready(()) => (),
    }
    app.store.lock().unwrap().expire_access();
    sender
        .write_all(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
        .await
        .unwrap();
    drop(sender);
    let result = response.await.unwrap();
    assert_eq!(result.status(), StatusCode::UNAUTHORIZED);
    assert!(result.headers().contains_key(header::WWW_AUTHENTICATE));
}

#[tokio::test]
async fn payload_budget_limits_large_requests_without_blocking_small_calls() {
    let app = fixture();
    let tokens = decoded(post(&app, "/token", &exchange(&code(&app).await), true).await).await;
    let auth = format!("Bearer {}", tokens["access_token"].as_str().unwrap());
    let headers = [
        ("authorization", auth.as_str()),
        ("content-type", "application/json"),
    ];
    let budget = app.mcp_bodies.available_permits();
    let reserved = app
        .mcp_bodies
        .try_acquire_many((budget - 2) as u32)
        .unwrap();
    let request = || call(&app, Method::POST, "/mcp", "{ }", &headers);
    assert_eq!(request().await.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        call(&app, Method::POST, "/mcp", "{}", &headers)
            .await
            .status(),
        StatusCode::OK
    );
    drop(reserved);
    assert_eq!(request().await.status(), StatusCode::OK);
    let oversized = " ".repeat(transport::BODY_LIMIT + 1);
    assert_eq!(
        call(&app, Method::POST, "/mcp", &oversized, &headers)
            .await
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(app.mcp_bodies.available_permits(), budget);
}
