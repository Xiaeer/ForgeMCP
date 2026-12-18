#![forbid(unsafe_code)]

mod config;
mod diagnostics;
mod oauth;
mod session;
mod transport;

use anyhow::Result;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use config::Config;
use serde_json::json;
use std::io::{IsTerminal, Read, Write};
use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

type App = Arc<Runtime>;

// Stages advance for one approval. A new successful exchange starts over
// even when Gemini reconnects without restarting the local service.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Progress {
    Authorized,
    Remembered,
    RegistrationUnsaved,
    Refreshed,
    RequestReceived,
    SessionOpened,
    SessionReady,
    ToolsListed,
    ProjectsListed,
    Revoked,
}

struct Runtime {
    config: Config,
    client_id: String,
    secret: String,
    pairing: String,
    store: Mutex<oauth::Store>,
    slots: Arc<Semaphore>,
    requests: Semaphore,
    mcp_bodies: Semaphore,
    csp: HeaderValue,
    progress: Mutex<Option<(Uuid, Progress)>>,
}

impl Runtime {
    fn new(config: Config) -> App {
        let target = if config.dynamic() {
            config::GOOGLE_ORIGINS.join(" ")
        } else {
            url::Url::parse(&config.redirect_uri)
                .expect("validated redirect")
                .origin()
                .ascii_serialization()
        };
        let csp = HeaderValue::from_str(&format!(
            "default-src 'none'; style-src 'sha256-{}'; frame-ancestors 'none'; base-uri 'none'; form-action 'self' {target}",
            oauth::pages::style_hash()
        )).expect("validated HTTPS origin");
        Arc::new(Self {
            csp,
            config,
            client_id: format!("forge-{}", oauth::random()),
            secret: oauth::random(),
            pairing: uuid::Uuid::new_v4().simple().to_string(),
            store: Mutex::new(oauth::Store::default()),
            slots: Arc::new(Semaphore::new(8)),
            requests: Semaphore::new(48),
            mcp_bodies: Semaphore::new(4 * transport::BODY_LIMIT),
            progress: Mutex::new(None),
        })
    }

    fn notify_panel(&self, grant: Uuid, stage: Progress) {
        if !self.config.panel_events {
            return;
        }
        let mut latest = self.progress.lock().unwrap();
        let new_approval = matches!(
            stage,
            Progress::Authorized | Progress::Remembered | Progress::RegistrationUnsaved
        );
        // Ignore late results from the previous approval. Custom clients
        // retain the process-wide milestones used before Gemini pairing.
        if !new_approval
            && let Some((active, previous)) = *latest
            && (stage <= previous || (self.config.client == "gemini" && active != grant))
        {
            return;
        }
        *latest = Some((grant, stage));
        // Only fixed labels reach the desktop pipe, never a grant ID, a
        // credential or any client-supplied data.
        let label = match stage {
            Progress::Authorized => "gemini-authorized",
            Progress::Remembered => "gemini-remembered",
            Progress::RegistrationUnsaved => "registration-unsaved",
            Progress::Refreshed => "gemini-refreshed",
            Progress::RequestReceived => "mcp-received",
            Progress::SessionOpened => "session-opened",
            Progress::SessionReady => "session-ready",
            Progress::ToolsListed => "tools-listed",
            Progress::ProjectsListed => "projects-listed",
            Progress::Revoked => "gemini-revoked",
        };
        let mut pipe = std::io::stdout().lock();
        let _ = writeln!(pipe, "{label}").and_then(|()| pipe.flush());
    }
}

async fn boundary(State(app): State<App>, req: Request, next: Next) -> Response {
    let permit = app.requests.try_acquire();
    let mut origins = req.headers().get_all(header::ORIGIN).iter();
    let valid = origins
        .next()
        .is_none_or(|origin| origin.as_bytes() == app.config.origin.as_bytes())
        && origins.next().is_none();
    let mut response = if permit.is_err() {
        diagnostics::result("busy");
        if req.uri().path() == "/authorize" {
            oauth::pages::Problem::Busy.into_response()
        } else {
            StatusCode::TOO_MANY_REQUESTS.into_response()
        }
    } else if valid {
        match tokio::time::timeout(Duration::from_secs(125), next.run(req)).await {
            Ok(response) => response,
            Err(_) => {
                diagnostics::result("timeout");
                StatusCode::GATEWAY_TIMEOUT.into_response()
            }
        }
    } else {
        diagnostics::result("origin");
        if req.uri().path() == "/authorize" {
            oauth::pages::Problem::Origin.into_response()
        } else {
            StatusCode::FORBIDDEN.into_response()
        }
    };
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers
        .entry(header::REFERRER_POLICY)
        .or_insert(HeaderValue::from_static("no-referrer"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, app.csp.clone());
    response
}

fn router(app: App) -> Router {
    let enabled = app.config.gemini_log;
    let routes = Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth::resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(oauth::resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth::metadata),
        )
        .route("/authorize", get(oauth::authorize).post(oauth::consent))
        .route("/register", post(oauth::registration::register))
        .route("/token", post(oauth::token))
        .route("/revoke", post(oauth::revoke))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .merge(transport::routes(app.clone()))
        .layer(middleware::from_fn_with_state(app.clone(), boundary))
        .with_state(app);
    if enabled {
        diagnostics::attach(routes)
    } else {
        routes
    }
}

async fn shutdown() {
    // The panel owns the pipe. Wait for EOF, including after a parent
    // crash. A Windows StreamWriter may emit a BOM when opening stdin.
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = sender.send(());
    });
    tokio::select! {
        _ = receiver => (),
        Ok(()) = tokio::signal::ctrl_c() => (),
    }
}

fn read_link_key(mut input: impl Read) -> Result<[u8; 32]> {
    // .NET Framework may initialize the redirected stream with a UTF-8 BOM.
    let mut start = [0; 1];
    input.read_exact(&mut start)?;
    if start == [0xef] {
        let mut rest = [0; 3];
        input.read_exact(&mut rest)?;
        anyhow::ensure!(rest == [0xbb, 0xbf, b'K'], "Invalid local control frame.");
    } else {
        anyhow::ensure!(start[0] == b'K', "Invalid local control frame.");
    }
    let mut key = [0; 32];
    input.read_exact(&mut key)?;
    Ok(key)
}

#[tokio::main]
async fn main() -> Result<()> {
    let app = Runtime::new(Config::parse(std::env::args().skip(1))?);
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, app.config.port)).await?;
    if app.config.gemini_state.is_some() {
        // Never put a local protection key in argv, environment or stdout.
        anyhow::ensure!(
            !std::io::stdin().is_terminal(),
            "Private input pipe required."
        );
        let mut key = read_link_key(std::io::stdin().lock())?;
        let restored = app.store.lock().unwrap().load_link(&app.config, &key);
        key.fill(0);
        restored.map_err(|_| anyhow::anyhow!("Cannot restore the saved Gemini link."))?;
    }
    // A single local control frame. Never send these values over HTTP,
    // through process arguments, to child stderr, or to the MCP transport.
    let control = json!({
        "port": listener.local_addr()?.port(),
        "endpoint": app.config.resource(),
        "dynamic": app.config.dynamic(),
        "link": app.store.lock().unwrap().link_status(),
        "clientId": if app.config.dynamic() { "" } else { app.client_id.as_str() },
        "clientSecret": if app.config.dynamic() { "" } else { app.secret.as_str() },
        "pairing": app.pairing,
    });
    writeln!(std::io::stdout().lock(), "{control}")?;
    std::io::stdout().flush()?;
    let mut sweep = tokio::time::interval(Duration::from_secs(15));
    let server = axum::serve(listener, router(app.clone())).into_future();
    tokio::pin!(server);
    let stop = shutdown();
    tokio::pin!(stop);
    loop {
        tokio::select! {
            result = &mut server => return Ok(result?),
            _ = &mut stop => break,
            _ = sweep.tick() => app.store.lock().unwrap().sweep(),
        }
    }
    app.slots.close();
    app.store.lock().unwrap().close_all();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while app.slots.available_permits() < 8 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod tests;
