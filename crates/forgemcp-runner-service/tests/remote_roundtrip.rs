#![forbid(unsafe_code)]

use forgemcp_runner::{
    CommandResult, GitStatusResult, IsolatedRunner, RemoteRunner, RemoteRunnerConfiguration,
    RunnerDescription, RunnerError, RunnerFuture, RunnerLimits,
};
use forgemcp_runner_service::{RunnerServiceConfiguration, start_runner_service};
use forgemcp_workspace::SafeFs;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TOKEN: &str = "runner-service-test-token-0123456789abcdef";

struct TestTree(PathBuf);

impl TestTree {
    fn create() -> Self {
        let path = std::env::temp_dir().join(format!(
            "forgemcp-rust-remote-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        fs::create_dir(&path).expect("test root");
        Self(path)
    }

    fn directory(&self, name: &str, private: bool) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir(&path).expect("test directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if private { 0o700 } else { 0o770 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("permissions");
        }
        let _ = private;
        path
    }
}

impl Drop for TestTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct EchoRunner;

fn test_runner_description() -> RunnerDescription {
    RunnerDescription {
        kind: "container".to_owned(),
        engine: "docker".to_owned(),
        available: true,
        control_plane: "controller-local".to_owned(),
        production_separated: false,
        security_level: "development-container".to_owned(),
        warning: "test runner".to_owned(),
        network: "none".to_owned(),
        configured_images: vec!["git".to_owned()],
        limits: RunnerLimits {
            workspace_bytes: 1024 * 1024 * 1024,
        },
        revision_salt: "git=image@sha256:test;protocol=2".to_owned(),
        manifest_revision: None,
        identities: None,
    }
}

impl EchoRunner {
    fn command_result(command: String) -> CommandResult {
        CommandResult {
            command,
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            truncated: false,
            output_limit_exceeded: false,
            termination_requested_by_server: false,
            termination_reason: None,
            duration_ms: 1,
            stdout: "rust-runner-service-ok\n".to_owned(),
            stderr: String::new(),
        }
    }
}

impl IsolatedRunner for EchoRunner {
    fn describe(&self) -> RunnerDescription {
        test_runner_description()
    }

    fn verify_available(&self, _cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn git_status(
        &self,
        _workspace: Arc<SafeFs>,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitStatusResult> {
        Box::pin(async { Err(RunnerError::denied("not used")) })
    }

    fn git_diff(
        &self,
        _workspace: Arc<SafeFs>,
        _relative_path: Option<&str>,
        _staged: bool,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, CommandResult> {
        Box::pin(async { Ok(Self::command_result("git diff".to_owned())) })
    }
}

struct CancelRunner {
    started: Arc<Notify>,
}

impl IsolatedRunner for CancelRunner {
    fn describe(&self) -> RunnerDescription {
        test_runner_description()
    }

    fn verify_available(&self, _cancellation: CancellationToken) -> RunnerFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn git_status(
        &self,
        _workspace: Arc<SafeFs>,
        _cancellation: CancellationToken,
    ) -> RunnerFuture<'_, GitStatusResult> {
        Box::pin(async { Err(RunnerError::denied("not used")) })
    }

    fn git_diff(
        &self,
        _workspace: Arc<SafeFs>,
        _relative_path: Option<&str>,
        _staged: bool,
        cancellation: CancellationToken,
    ) -> RunnerFuture<'_, CommandResult> {
        Box::pin(async move {
            self.started.notify_waiters();
            cancellation.cancelled().await;
            Err(RunnerError::cancelled())
        })
    }
}

fn write_fixture(project: &Path) {
    fs::write(
        project.join("package.json"),
        r#"{"packageManager":"npm@11.0.0","scripts":{"test":"node --test"}}"#,
    )
    .expect("fixture manifest");
    fs::write(project.join("package-lock.json"), "{}").expect("fixture lockfile");
    fs::write(project.join("source.ts"), "export const answer = 42;\n").expect("fixture source");
}

async fn raw_http(origin: &str, request: &str) -> String {
    let address = origin.strip_prefix("http://").expect("HTTP origin");
    let mut stream = TcpStream::connect(address).await.expect("service socket");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("HTTP request");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("HTTP response");
    String::from_utf8(response).expect("UTF-8 HTTP response")
}

#[tokio::test]
async fn rust_controller_and_service_round_trip_git_diff_over_protocol_v2() {
    let tree = TestTree::create();
    let project = tree.directory("project", false);
    let exchange = tree.directory("exchange", false);
    let private = tree.directory("private", true);
    write_fixture(&project);

    let service = start_runner_service(RunnerServiceConfiguration {
        exchange_root: exchange.clone(),
        service_private_root: private.clone(),
        token: TOKEN.to_owned(),
        runner: Arc::new(EchoRunner),
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 0,
    })
    .await
    .expect("runner service");
    let remote = RemoteRunner::connect(RemoteRunnerConfiguration {
        endpoint: service.origin.clone(),
        exchange_root: exchange.clone(),
        token: TOKEN.to_owned(),
    })
    .await
    .expect("remote runner");
    remote
        .verify_available(CancellationToken::new())
        .await
        .expect("stable service description");

    let workspace = Arc::new(SafeFs::open(&project).expect("workspace"));
    let result = remote
        .git_diff(workspace, None, false, CancellationToken::new())
        .await
        .expect("remote Git diff");

    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.stdout, "rust-runner-service-ok\n");
    assert!(
        exchange
            .read_dir()
            .expect("exchange listing")
            .next()
            .is_none()
    );
    assert!(
        private
            .read_dir()
            .expect("private listing")
            .next()
            .is_none()
    );
    service.close().await.expect("service shutdown");
}

#[tokio::test]
async fn remote_cancellation_waits_for_service_cleanup_and_removes_exchange_artifacts() {
    let tree = TestTree::create();
    let project = tree.directory("project", false);
    let exchange = tree.directory("exchange", false);
    let private = tree.directory("private", true);
    write_fixture(&project);
    let started = Arc::new(Notify::new());
    let started_wait = started.notified();
    let service = start_runner_service(RunnerServiceConfiguration {
        exchange_root: exchange.clone(),
        service_private_root: private.clone(),
        token: TOKEN.to_owned(),
        runner: Arc::new(CancelRunner {
            started: started.clone(),
        }),
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 0,
    })
    .await
    .expect("runner service");
    let remote = Arc::new(
        RemoteRunner::connect(RemoteRunnerConfiguration {
            endpoint: service.origin.clone(),
            exchange_root: exchange.clone(),
            token: TOKEN.to_owned(),
        })
        .await
        .expect("remote runner"),
    );
    let workspace = Arc::new(SafeFs::open(&project).expect("workspace"));
    let cancellation = CancellationToken::new();
    let task_remote = remote.clone();
    let task_cancellation = cancellation.clone();
    let task = tokio::spawn(async move {
        task_remote
            .git_diff(workspace, None, false, task_cancellation)
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), started_wait)
        .await
        .expect("runner started");
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancellation completed")
        .expect("task joined")
        .expect_err("Git diff must be cancelled");

    assert!(error.is_cancelled());
    assert!(
        exchange
            .read_dir()
            .expect("exchange listing")
            .next()
            .is_none()
    );
    assert!(
        private
            .read_dir()
            .expect("private listing")
            .next()
            .is_none()
    );
    service.close().await.expect("service shutdown");
}

#[tokio::test]
async fn service_rejects_origins_queries_wrong_tokens_and_non_json_posts() {
    let tree = TestTree::create();
    let exchange = tree.directory("exchange", false);
    let private = tree.directory("private", true);
    let service = start_runner_service(RunnerServiceConfiguration {
        exchange_root: exchange,
        service_private_root: private,
        token: TOKEN.to_owned(),
        runner: Arc::new(EchoRunner),
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 0,
    })
    .await
    .expect("runner service");
    let host = service.origin.strip_prefix("http://").expect("origin");

    let health = raw_http(
        &service.origin,
        &format!("GET /health HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"),
    )
    .await;
    assert!(health.starts_with("HTTP/1.1 200"));
    assert!(health.ends_with("{\"ok\":true}"));

    let queried = raw_http(
        &service.origin,
        &format!(
            "GET /v2/describe?leak=true HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(queried.starts_with("HTTP/1.1 404"));

    let origin = raw_http(
        &service.origin,
        &format!(
            "GET /v2/describe HTTP/1.1\r\nHost: {host}\r\nOrigin: https://attacker.invalid\r\nAuthorization: Bearer {TOKEN}\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(origin.starts_with("HTTP/1.1 403"));

    let wrong_token = raw_http(
        &service.origin,
        &format!(
            "GET /v2/describe HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer wrong-token-with-at-least-32-bytes\r\nConnection: close\r\n\r\n"
        ),
    )
    .await;
    assert!(wrong_token.starts_with("HTTP/1.1 401"));

    let non_json = raw_http(
        &service.origin,
        &format!(
            "POST /v2/execute HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    )
    .await;
    assert!(non_json.starts_with("HTTP/1.1 415"));
    assert!(!non_json.contains(&tree.0.to_string_lossy().into_owned()));
    service.close().await.expect("service shutdown");
}

#[tokio::test]
async fn service_rejects_v1_routes_without_creating_an_exchange() {
    let tree = TestTree::create();
    let exchange = tree.directory("exchange", false);
    let private = tree.directory("private", true);
    let service = start_runner_service(RunnerServiceConfiguration {
        exchange_root: exchange.clone(),
        service_private_root: private.clone(),
        token: TOKEN.to_owned(),
        runner: Arc::new(EchoRunner),
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 0,
    })
    .await
    .expect("runner service");
    let host = service.origin.strip_prefix("http://").expect("origin");
    for route in ["GET /v1/describe", "POST /v1/execute", "POST /v1/cancel"] {
        let request = format!(
            "{route} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let response = raw_http(&service.origin, &request).await;
        assert!(response.starts_with("HTTP/1.1 404"), "{route}");
    }
    assert!(
        exchange
            .read_dir()
            .expect("exchange listing")
            .next()
            .is_none()
    );
    assert!(
        private
            .read_dir()
            .expect("private listing")
            .next()
            .is_none()
    );
    service.close().await.expect("service shutdown");
}

#[tokio::test]
async fn controller_rejects_a_different_protocol_on_the_current_route() {
    let tree = TestTree::create();
    let exchange = tree.directory("exchange", false);

    // The control response differs only in protocolVersion. A malformed
    // response or connection failure must not count as version rejection.
    for version in ["2", "1"] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("loopback");
        let endpoint = format!("http://{}", listener.local_addr().expect("local address"));
        let fixture = async {
            let (stream, _) = listener.accept().await.expect("controller connection");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("request");
            assert_eq!(line, "GET /v2/describe HTTP/1.1\r\n");
            loop {
                line.clear();
                let n = reader.read_line(&mut line).await.expect("header");
                assert_ne!(n, 0, "incomplete request");
                if line == "\r\n" {
                    break;
                }
            }
            let body = serde_json::json!({
                "protocolVersion": version,
                "available": true,
                "engine": "docker",
                "network": "none",
                "configuredImages": ["git"],
                "limits": {"workspaceBytes": 1024 * 1024},
                "revisionSalt": "test"
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            reader
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .expect("reply");
        };
        let connect = RemoteRunner::connect(RemoteRunnerConfiguration {
            endpoint,
            exchange_root: exchange.clone(),
            token: TOKEN.to_owned(),
        });
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(connect, fixture)
        })
        .await
        .expect("protocol handshake");
        match result {
            Ok(_) => assert_eq!(version, "2"),
            Err(error) => {
                assert_eq!(version, "1");
                assert_eq!(error.message(), "Invalid remote runner description.");
            }
        }
        assert!(
            exchange
                .read_dir()
                .expect("exchange listing")
                .next()
                .is_none()
        );
    }
}
