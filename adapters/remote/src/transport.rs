use crate::{App, Progress, diagnostics, session::Session};
use axum::body::{Bytes, HttpBody};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Json, Router};
use serde_json::{Value, json};
use uuid::Uuid;

pub const BODY_LIMIT: usize = 12 * 1024 * 1024;
const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";
const CURRENT: &str = "2025-11-25";
const PREVIOUS: &str = "2025-06-18";

pub fn routes(app: App) -> Router<App> {
    Router::new()
        .route("/mcp", post(request).delete(terminate))
        .route_layer(middleware::from_fn_with_state(app, require_bearer))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

fn challenge(app: &App) -> Response {
    let value = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"mcp\"",
        app.config.origin
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, value)],
    )
        .into_response()
}

async fn require_bearer(State(app): State<App>, mut req: Request, next: Next) -> Response {
    let grant = app.store.lock().unwrap().authenticate(req.headers());
    let Some(grant) = grant else {
        diagnostics::result(if req.headers().contains_key(header::AUTHORIZATION) {
            "bearer-rejected"
        } else {
            "no-auth"
        });
        return challenge(&app);
    };
    if app.config.client == "gemini" && req.method() == axum::http::Method::POST {
        app.notify_panel(grant, Progress::RequestReceived);
    }
    if !valid_headers(req.headers()) {
        diagnostics::result("mcp-headers");
        return StatusCode::BAD_REQUEST.into_response();
    }
    // Bound aggregate payloads independently of request count. The body
    // extractor also enforces the limit on streams without a known length.
    let length = req.body().size_hint().upper().unwrap_or(BODY_LIMIT as u64);
    if length > BODY_LIMIT as u64 {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let Ok(_capacity) = app.mcp_bodies.try_acquire_many(length as u32) else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    req.extensions_mut().insert(grant);
    next.run(req).await
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    diagnostics::result(match code {
        -32700 => "rpc-parse",
        -32601 => "rpc-method",
        -32602 => "rpc-params",
        _ => "rpc-request",
    });
    Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})).into_response()
}

fn valid_id(id: &Value) -> bool {
    id.is_i64()
        || id
            .as_str()
            .is_some_and(|s| !s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
}

fn valid_headers(headers: &HeaderMap) -> bool {
    headers.get_all(SESSION).iter().count() <= 1
        && headers.get_all(VERSION).iter().count() <= 1
        && headers
            .get(VERSION)
            .is_none_or(|v| v == CURRENT || v == PREVIOUS)
}

fn session_id(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(SESSION)?
        .to_str()
        .ok()
        .filter(|id| !id.is_empty())
}

async fn terminate(
    State(app): State<App>,
    Extension(grant): Extension<Uuid>,
    headers: HeaderMap,
) -> StatusCode {
    let Some(id) = session_id(&headers) else {
        diagnostics::result("no-session");
        return StatusCode::BAD_REQUEST;
    };
    diagnostics::step("close");
    app.store
        .lock()
        .unwrap()
        .terminate(grant, id, headers.get(VERSION))
}

async fn request(
    State(app): State<App>,
    Extension(grant): Extension<Uuid>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // The body may have taken longer to arrive than the remaining token
    // lifetime. A refresh also changes the bearer but keeps the grant ID.
    if app.store.lock().unwrap().authenticate(&headers) != Some(grant) {
        diagnostics::result("access-ended");
        return challenge(&app);
    }
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    if headers.contains_key(header::ACCEPT)
        && !headers.get_all(header::ACCEPT).iter().any(|v| {
            v.to_str().is_ok_and(|a| {
                a.split(',').any(|item| {
                    matches!(
                        item.split(';').next().unwrap_or("").trim(),
                        "application/json" | "application/*" | "*/*"
                    )
                })
            })
        })
    {
        return StatusCode::NOT_ACCEPTABLE.into_response();
    }
    let Ok(mut input) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(&Value::Null, -32700, "Parse error");
    };
    drop(body);
    let mut params = input
        .get_mut("params")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));
    let id = &input["id"];
    let Some(method) = input["method"].as_str() else {
        return rpc_error(&Value::Null, -32600, "Invalid request");
    };
    diagnostics::step(match method {
        "initialize" => "initialize",
        "notifications/initialized" => "initialized",
        "notifications/cancelled" => "cancel",
        "tools/list" => "tools-list",
        "tools/call" => "tools-call",
        "ping" => "ping",
        _ => "rpc",
    });
    let notification = input.get("id").is_none();
    if input["jsonrpc"] != "2.0"
        || (!notification && !valid_id(id))
        || !params.is_object()
        || input.get("result").is_some()
        || input.get("error").is_some()
    {
        return rpc_error(&Value::Null, -32600, "Invalid request");
    }
    if let Some(object) = params.as_object_mut() {
        object.remove("_meta");
    }
    if method == "initialize" && !notification {
        if headers.contains_key(SESSION) {
            diagnostics::result("session-on-init");
            return StatusCode::BAD_REQUEST.into_response();
        }
        let Some(version) = params["protocolVersion"].as_str() else {
            return rpc_error(id, -32602, "Missing protocol version");
        };
        let protocol = if version == PREVIOUS {
            PREVIOUS
        } else {
            CURRENT
        };
        let Ok(session) = Session::open(&app, protocol) else {
            diagnostics::result("core-unavailable");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        };
        // No capabilities negotiated with a remote client may create an
        // implicit callback, filesystem root or separate user identity.
        let init = json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{
            "protocolVersion": protocol, "capabilities": {},
            "clientInfo": {"name":"forgemcp-remote","version":env!("CARGO_PKG_VERSION")}
        }});
        let Ok(Some(response)) = session.send(&init).await else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        if response["result"]["protocolVersion"] != protocol {
            diagnostics::result("core-version");
            return StatusCode::BAD_GATEWAY.into_response();
        }
        let Some(key) = app.store.lock().unwrap().attach(grant, session) else {
            diagnostics::result("access-ended");
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let mut out = Json(response).into_response();
        out.headers_mut().insert(
            SESSION,
            HeaderValue::from_str(&key).expect("hex session ID"),
        );
        diagnostics::result(if protocol == PREVIOUS {
            "mcp-old"
        } else {
            "mcp-current"
        });
        app.notify_panel(grant, Progress::SessionOpened);
        return out;
    }

    let Some(key) = session_id(&headers) else {
        diagnostics::result("no-session");
        return StatusCode::BAD_REQUEST.into_response();
    };
    let session = match app
        .store
        .lock()
        .unwrap()
        .session(grant, key, headers.get(VERSION))
    {
        Ok(session) => session,
        Err(status) => {
            diagnostics::result(if status == StatusCode::NOT_FOUND {
                "session-ended"
            } else {
                "mcp-headers"
            });
            return status.into_response();
        }
    };
    let mut frame = json!({"jsonrpc":"2.0","method":method});
    frame["params"] = params;
    if notification {
        match method {
            "notifications/initialized" => frame["params"] = json!({}),
            "notifications/cancelled"
                if session.initialized() && valid_id(&frame["params"]["requestId"]) => {}
            _ if method.starts_with("notifications/") => {
                return StatusCode::ACCEPTED.into_response();
            }
            _ => return StatusCode::BAD_REQUEST.into_response(),
        }
    } else {
        if !session.initialized() && method != "ping" {
            return rpc_error(id, -32600, "Session initialization is incomplete");
        }
        if !matches!(method, "ping" | "tools/list" | "tools/call") {
            return rpc_error(id, -32601, "Method not found");
        }
        frame["id"] = id.clone();
    }
    match session.send(&frame).await {
        Ok(Some(mut value)) => {
            if value.get("error").is_some() {
                diagnostics::result("rpc-failed");
            } else if value["result"]["isError"] == true {
                diagnostics::result("tool-failed");
            }
            if method == "tools/list" && value["result"]["tools"].is_array() {
                app.notify_panel(grant, Progress::ToolsListed);
            }
            if method == "tools/call"
                && let Some(result) = value.get_mut("result")
            {
                if app.config.client == "gemini" {
                    include_gemini_text(result);
                }
                if frame["params"]["name"] == "list_projects"
                    && result["isError"] != true
                    && result["structuredContent"]["projects"].is_array()
                {
                    diagnostics::step("projects");
                    app.notify_panel(grant, Progress::ProjectsListed);
                }
            }
            Json(value).into_response()
        }
        Ok(None) => {
            if method == "notifications/initialized" {
                app.notify_panel(grant, Progress::SessionReady);
            }
            StatusCode::ACCEPTED.into_response()
        }
        Err(_) if !session.live() => StatusCode::BAD_GATEWAY.into_response(),
        Err(_) => StatusCode::CONFLICT.into_response(),
    }
}

// Google Connected Apps currently consumes TextContent rather than
// structuredContent. Mirror only Core's final, permission-filtered output,
// after project revisions have been scoped. Keep the MCP object and images.
fn include_gemini_text(result: &mut Value) {
    if result["isError"] == true || !result["structuredContent"].is_object() {
        return;
    }
    let text = result["structuredContent"].to_string();
    let Some(blocks) = result.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in blocks.iter_mut().filter(|block| block["type"] == "text") {
        let Some(message) = block["text"].as_str() else {
            continue;
        };
        if message == text {
            return;
        }
        if message == "Structured result returned."
            || message.ends_with(" returned in structuredContent.")
        {
            block["text"] = Value::String(text);
            return;
        }
    }
    blocks.push(json!({"type": "text", "text": text}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_text_uses_only_the_final_structured_object() {
        for placeholder in [
            "Structured result returned.",
            "Text file returned in structuredContent.",
            "Text files returned in structuredContent.",
            "Task result returned in structuredContent.",
            "Command output returned in structuredContent.",
            "Git diff returned in structuredContent.",
        ] {
            let data = json!({"revision":"r1:project:revision","content":"中文 \"quoted\"\n\\path","nextCursor":null});
            let mut result = json!({
                "content":[{"type":"text","text":placeholder}],
                "structuredContent": data, "_meta":{"private":"not for the model"}
            });
            include_gemini_text(&mut result);
            assert_eq!(result["structuredContent"], data);
            assert_eq!(
                result["content"],
                json!([{"type":"text","text":data.to_string()}])
            );
        }
    }

    #[test]
    fn gemini_keeps_images_and_other_content_without_serializing_them_twice() {
        let image = json!({"type":"image","mimeType":"image/png","data":"AQID"});
        let caption = json!({"type":"text","text":"Original caption"});
        let mut result = json!({
            "content":[image,caption], "structuredContent":{"width":1}
        });
        include_gemini_text(&mut result);
        include_gemini_text(&mut result);
        assert_eq!(
            result["content"],
            json!([image,caption,{"type":"text","text":"{\"width\":1}"}])
        );
    }

    #[test]
    fn gemini_leaves_errors_and_unstructured_results_alone() {
        for mut result in [
            json!({"isError":true,"content":[{"type":"text","text":"Denied"}],"structuredContent":{"detail":"internal"}}),
            json!({"content":[{"type":"text","text":"Already readable"}]}),
        ] {
            let original = result.clone();
            include_gemini_text(&mut result);
            assert_eq!(result, original);
        }
    }
}
