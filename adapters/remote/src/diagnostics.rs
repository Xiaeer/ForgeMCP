//! A private desktop diagnostic stream, separate from the control frame.
//! Only fixed labels and numbers can cross it. Never format request data,
//! redirects, OAuth fields, session IDs, project data or underlying errors.
use axum::Router;
use axum::extract::{Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use std::cell::Cell;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
struct Fields {
    step: &'static str,
    result: &'static str,
}

tokio::task_local! {
    static FIELDS: Cell<Fields>;
}

pub(super) fn step(step: &'static str) {
    let _ = FIELDS.try_with(|fields| {
        fields.set(Fields {
            step,
            ..fields.get()
        })
    });
}

pub(super) fn result(result: &'static str) {
    let _ = FIELDS.try_with(|fields| {
        fields.set(Fields {
            result,
            ..fields.get()
        })
    });
}

struct Sink {
    sender: mpsc::Sender<String>,
    sequence: AtomicU64,
    skipped: AtomicU64,
}

struct RequestRecord {
    sink: Arc<Sink>,
    number: u64,
    started: Instant,
    timestamp: u128,
    method: &'static str,
    path: &'static str,
    status: u16,
    fields: Fields,
}

impl RequestRecord {
    fn new(sink: Arc<Sink>, req: &Request) -> Self {
        // Never print an arbitrary method, URI, path segment or query.
        let method = match req.method().as_str() {
            "GET" => "GET",
            "POST" => "POST",
            "DELETE" => "DELETE",
            "HEAD" => "HEAD",
            "OPTIONS" => "OPTIONS",
            _ => "OTHER",
        };
        let path = match req.uri().path() {
            "/.well-known/oauth-protected-resource" => "resource",
            "/.well-known/oauth-protected-resource/mcp" => "resource-mcp",
            "/.well-known/oauth-authorization-server" => "issuer",
            "/register" => "register",
            "/authorize" => "authorize",
            "/token" => "token",
            "/revoke" => "revoke",
            "/mcp" => "mcp",
            _ => "other",
        };
        Self {
            number: sink.sequence.fetch_add(1, Ordering::Relaxed),
            sink,
            started: Instant::now(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
            method,
            path,
            status: 0,
            fields: Fields {
                step: "-",
                result: "interrupted",
            },
        }
    }
}

impl Drop for RequestRecord {
    fn drop(&mut self) {
        // A dropped handler has no local response status. The HTTP response
        // being ready never proves receipt by the proxy or by Google.
        let skipped = self.sink.skipped.swap(0, Ordering::Relaxed);
        let line = format!(
            "G1 {} {} {} {} {} {} {} {} {skipped}",
            self.number,
            self.timestamp,
            self.started.elapsed().as_millis(),
            self.method,
            self.path,
            self.status,
            self.fields.step,
            self.fields.result,
        );
        if self.sink.sender.try_send(line).is_err() {
            self.sink.skipped.fetch_add(skipped + 1, Ordering::Relaxed);
        }
    }
}

async fn observe(State(sink): State<Arc<Sink>>, req: Request, next: Next) -> Response {
    let mut record = RequestRecord::new(sink, &req);
    let fields = Fields {
        step: "-",
        result: "-",
    };
    FIELDS
        .scope(Cell::new(fields), async {
            let response = next.run(req).await;
            record.status = response.status().as_u16();
            record.fields = FIELDS.with(Cell::get);
            response
        })
        .await
}

fn layer(router: Router, sender: mpsc::Sender<String>) -> Router {
    let sink = Arc::new(Sink {
        sender,
        sequence: AtomicU64::new(1),
        skipped: AtomicU64::new(0),
    });
    router.layer(middleware::from_fn_with_state(sink, observe))
}

pub(super) fn attach(router: Router) -> Router {
    // A slow or closed desktop pipe must never stall OAuth or MCP traffic.
    let (sender, mut receiver) = mpsc::channel::<String>(256);
    tokio::task::spawn_blocking(move || {
        let stderr = std::io::stderr();
        while let Some(line) = receiver.blocking_recv() {
            if writeln!(stderr.lock(), "{line}").is_err() {
                break;
            }
        }
    });
    layer(router, sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get};
    use tower::ServiceExt;

    #[tokio::test]
    async fn overlapping_requests_only_emit_fixed_fields_with_local_status() {
        let (tx, mut rx) = mpsc::channel(4);
        let service = layer(
            Router::new().route(
                "/authorize",
                get(|| async {
                    step("authorize");
                    tokio::task::yield_now().await;
                    result("confirm-page");
                    "synthetic response body"
                }),
            ),
            tx,
        );
        let request = |path| {
            Request::builder()
                .uri(path)
                .header("cookie", "synthetic-cookie")
                .body(Body::empty())
                .unwrap()
        };
        let (page, other) = tokio::join!(
            service.clone().oneshot(request("/authorize?state=private")),
            service.oneshot(request("/unrecognized/private-path"))
        );
        assert_eq!(page.unwrap().status(), 200);
        assert_eq!(other.unwrap().status(), 404);
        let mut events = Vec::new();
        for _ in 0..2 {
            let line = rx.try_recv().unwrap();
            let fields: Vec<_> = line.split(' ').collect();
            assert_eq!(fields.len(), 10);
            assert_eq!(fields[0], "G1");
            for i in [1, 2, 3, 9] {
                assert!(fields[i].parse::<u64>().is_ok());
            }
            events.push(fields[4..9].join(" "));
        }
        events.sort();
        assert_eq!(
            events,
            [
                "GET authorize 200 authorize confirm-page",
                "GET other 404 - -"
            ]
        );
    }
}
