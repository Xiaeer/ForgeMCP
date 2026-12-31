use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use forgemcp_server::project_registry::ProjectRegistry;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

struct Fixture {
    root: PathBuf,
    data_root: PathBuf,
}

impl Fixture {
    fn create() -> Self {
        let fixture = Self::empty();
        fixture.add_project("alpha", "alpha-marker");
        fixture.add_project("beta", "beta-marker");
        fixture
    }

    fn empty() -> Self {
        let root =
            std::env::temp_dir().join(format!("forgemcp-multi-project-stdio-{}", Uuid::new_v4()));
        let data_root = root.join("private").join("projects");
        fs::create_dir_all(&root).expect("fixture root");
        Self { root, data_root }
    }

    fn add_project(&self, alias: &str, marker: &str) {
        let project_root = self.root.join("workspaces").join(alias);
        fs::create_dir_all(&project_root).expect("project root");
        fs::write(project_root.join("marker.txt"), marker).expect("project marker");
        let mut registry = ProjectRegistry::open(&self.data_root).expect("project registry");
        registry
            .add(&project_root, Some(alias), false, &BTreeMap::new())
            .expect("register project");
    }

    fn add_git_project(&self, alias: &str, marker: &str) {
        let project_root = self.root.join("workspaces").join(alias);
        fs::create_dir_all(&project_root).expect("project root");
        fs::write(project_root.join("marker.txt"), marker).expect("project marker");
        git(&project_root, &["init", "--quiet"]);
        git(&project_root, &["add", "--", "marker.txt"]);
        git(&project_root, &["commit", "--quiet", "-m", "fixture"]);
        let mut registry = ProjectRegistry::open(&self.data_root).expect("project registry");
        registry
            .add(&project_root, Some(alias), false, &BTreeMap::new())
            .expect("register Git project");
    }

    fn project_root(&self, alias: &str) -> PathBuf {
        self.root.join("workspaces").join(alias)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn diagnostic_levels_keep_mcp_frames_clean_and_record_calls_without_file_contents() {
    for (level, destination) in [
        ("off", "file"),
        ("error", "file"),
        ("warn", "file"),
        ("info", "file"),
        ("debug", "file"),
        ("info", "stderr"),
        ("off", "directory"),
        ("debug", "directory"),
    ] {
        let fixture = Fixture::create();
        let runtime = fixture.root.join("runtime");
        fs::create_dir(&runtime).unwrap();
        let executable = runtime.join(if cfg!(windows) {
            "forgemcp.exe"
        } else {
            "forgemcp"
        });
        fs::copy(env!("CARGO_BIN_EXE_forgemcp"), &executable)
            .expect("source-built runtime snapshot");
        let log_file = fixture.root.join("diagnostics.jsonl");
        let mut options = vec!["--log-level".to_owned(), level.to_owned()];
        if destination == "file" {
            options.extend([
                "--log-file".to_owned(),
                log_file.to_string_lossy().into_owned(),
            ]);
        } else if destination == "stderr" {
            options.push("--log-file=-".to_owned());
        }
        let (mut child, receiver, reader) =
            start_server_with_options(&fixture, "read-only", &executable, &options);
        let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let stdin = child.stdin.as_mut().unwrap();
            let projects = call(stdin, &receiver, 0, "list_projects", json!({}));
            assert!(projects.get("result").is_some(), "{projects}");
            let read = call(
                stdin,
                &receiver,
                0,
                "read_project_text_file",
                json!({"project":"alpha", "path":"marker.txt"}),
            );
            assert_eq!(
                read["result"]["structuredContent"]["content"],
                "alpha-marker"
            );
            let failed = call(
                stdin,
                &receiver,
                0,
                "read_project_text_file",
                json!({"project":"alpha", "path":"missing.txt"}),
            );
            assert_eq!(failed["result"]["isError"], true, "{failed}");
            let recovered = call(stdin, &receiver, 0, "list_projects", json!({}));
            assert!(recovered.get("result").is_some(), "{recovered}");
        }));
        child.stdin.take();
        if scenario.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().unwrap();
        reader.join().unwrap();
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        if let Err(payload) = scenario {
            std::panic::resume_unwind(payload);
        }
        assert!(status.success(), "{status}: {stderr}");
        if destination != "stderr" {
            assert!(stderr.is_empty(), "{stderr}");
        }
        assert!(
            receiver.try_recv().is_err(),
            "unexpected additional MCP frame"
        );
        if level == "off" {
            assert!(!log_file.exists());
            assert!(!fixture.data_root.join("logs").exists());
            continue;
        }
        let log_file = if destination == "directory" {
            let entries: Vec<_> = fs::read_dir(fixture.data_root.join("logs"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 1);
            let file = &entries[0];
            assert!(
                file.file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("core-")
            );
            assert_eq!(file.extension().unwrap(), "jsonl");
            file.clone()
        } else {
            log_file
        };
        let text = if destination == "stderr" {
            stderr
        } else {
            fs::read_to_string(&log_file).unwrap()
        };
        assert!(
            !text.contains("alpha-marker"),
            "file contents leaked into diagnostics"
        );
        let records: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(records.iter().all(|record| record["rpcId"] == 0));
        let ended: Vec<_> = records
            .iter()
            .filter(|record| record["event"] == "tool_end")
            .collect();
        if level == "error" || level == "warn" {
            assert_eq!(records.len(), 1, "{level}: {records:?}");
            assert_eq!(ended[0]["outcome"], "tool_error");
        } else {
            assert_eq!(ended.len(), 4);
            let ids: BTreeSet<_> = ended
                .iter()
                .map(|record| record["callId"].as_u64().unwrap())
                .collect();
            assert_eq!(ids.len(), 4, "reused RPC IDs lost call identity");
            assert_eq!(ended.last().unwrap()["outcome"], "success");
        }
        if level == "debug" {
            assert!(records.iter().any(
                |record| record["event"] == "phase_start" && record["phase"] == "serialization"
            ));
            assert!(
                records.iter().any(|record| record["event"] == "phase_start"
                    && record["phase"] == "project_context")
            );
            assert!(
                records.iter().any(
                    |record| record["event"] == "phase_start" && record["phase"] == "read_work"
                )
            );
            assert!(
                records
                    .iter()
                    .any(|record| record["arguments"]["path"] == "marker.txt")
            );
        } else {
            assert!(
                records.iter().all(
                    |record| record.get("arguments").is_none() && record.get("phase").is_none()
                )
            );
        }
        if destination == "directory" {
            // Restarting with the same configuration must preserve the first log.
            let (mut child, receiver, reader) =
                start_server_with_options(&fixture, "read-only", &executable, &options);
            let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let response = call(
                    child.stdin.as_mut().unwrap(),
                    &receiver,
                    0,
                    "list_projects",
                    json!({}),
                );
                assert!(response.get("result").is_some(), "{response}");
            }));
            child.stdin.take();
            if scenario.is_err() {
                let _ = child.kill();
            }
            let status = child.wait().unwrap();
            reader.join().unwrap();
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            if let Err(payload) = scenario {
                std::panic::resume_unwind(payload);
            }
            assert!(status.success(), "{status}: {stderr}");
            assert!(stderr.is_empty(), "{stderr}");
            assert!(receiver.try_recv().is_err());
            assert_eq!(fs::read_to_string(&log_file).unwrap(), text);
            let entries: Vec<_> = fs::read_dir(fixture.data_root.join("logs"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(entries.len(), 2);
            let new_file = entries.iter().find(|path| **path != log_file).unwrap();
            let records: Vec<Value> = fs::read_to_string(new_file)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert!(records.iter().any(|record| record["event"] == "tool_end"));
        }
    }
}

#[test]
#[cfg(windows)]
fn read_gateway_confines_hard_links_to_each_registered_project() {
    let fixture = Fixture::create();
    let alpha = fixture.project_root("alpha");
    let beta = fixture.project_root("beta");
    fs::hard_link(alpha.join("marker.txt"), alpha.join("alias.txt")).unwrap();
    let runtime = fixture.root.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let executable = runtime.join("forgemcp.exe");
    fs::copy(env!("CARGO_BIN_EXE_forgemcp"), &executable).expect("source-built runtime snapshot");
    let (mut child, receiver, reader) =
        start_server_with_program(&fixture, "read-only", &executable);

    let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");
        let mut id = 1;
        let mut invoke = |name: &str, arguments: Value| {
            let response = call(stdin, &receiver, id, name, arguments);
            id += 1;
            response
        };
        let original = invoke(
            "read_project_text_file",
            json!({"project":"alpha", "path":"marker.txt"}),
        );
        let alias = invoke(
            "read_project_text_file",
            json!({"project":"alpha", "path":"alias.txt"}),
        );
        assert_eq!(
            alias["result"]["structuredContent"]["content"],
            "alpha-marker"
        );
        assert_eq!(revision(&original), revision(&alias));
        assert!(revision(&alias).starts_with("r1:"));

        let listed = invoke("list_project_files", json!({"project":"alpha"}));
        let entries = listed["result"]["structuredContent"]["entries"]
            .as_array()
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry["type"] == "file"));
        let searched = invoke(
            "search_project_text",
            json!({"project":"alpha", "query":"alpha-marker", "outputMode":"files"}),
        );
        assert_eq!(
            searched["result"]["structuredContent"]["paths"],
            json!(["alias.txt", "marker.txt"])
        );

        // Registering both roots must not turn them into a combined authority.
        let external = beta.join("cross-project.txt");
        fs::hard_link(alpha.join("marker.txt"), &external).unwrap();
        for (project, path) in [("alpha", "alias.txt"), ("beta", "cross-project.txt")] {
            let rejected = invoke(
                "read_project_text_file",
                json!({"project":project, "path":path}),
            );
            assert_eq!(rejected["result"]["isError"], true, "{rejected}");
        }
        let inspected = invoke(
            "inspect_project_path",
            json!({"project":"alpha", "path":"marker.txt"}),
        );
        assert_eq!(inspected["result"]["isError"], true, "{inspected}");
        let listed = invoke("list_project_files", json!({"project":"alpha"}));
        assert!(
            listed["result"]["structuredContent"]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["type"] == "blocked-link")
        );
        let searched = invoke(
            "search_project_text",
            json!({"project":"alpha", "query":"alpha-marker", "outputMode":"files"}),
        );
        assert_eq!(searched["result"]["structuredContent"]["paths"], json!([]));
        let unaffected = invoke(
            "read_project_text_file",
            json!({"project":"beta", "path":"marker.txt"}),
        );
        assert_eq!(
            unaffected["result"]["structuredContent"]["content"],
            "beta-marker"
        );
        assert_eq!(fs::read_to_string(&external).unwrap(), "alpha-marker");
        fs::remove_file(external).unwrap();
        let recovered = invoke(
            "read_project_text_file",
            json!({"project":"alpha", "path":"alias.txt"}),
        );
        assert_eq!(revision(&recovered), revision(&original));
    }));

    drop(child.stdin.take());
    stop_child(&mut child);
    let status = child.wait().expect("gateway exit status");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    reader.join().expect("stdio reader finished");
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    assert!(
        status.success(),
        "unexpected gateway exit: {status}: {stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn malformed_search_cursors_are_denied_without_stopping_the_gateway() {
    let fixture = Fixture::create();
    let project = fixture.project_root("alpha");
    fs::write(project.join("a.txt"), "prefix-MATCH\nprefix-MATCH\n").unwrap();
    fs::write(project.join("b.txt"), "prefix-MATCH\n").unwrap();
    let runtime = fixture.root.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let executable = runtime.join(if cfg!(windows) {
        "forgemcp.exe"
    } else {
        "forgemcp"
    });
    fs::copy(env!("CARGO_BIN_EXE_forgemcp"), &executable).expect("source-built runtime snapshot");
    let (mut child, receiver, reader) =
        start_server_with_program(&fixture, "read-only", &executable);

    let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");
        let mut id = 1;
        for mode in ["files", "count", "content"] {
            let arguments = json!({
                "project":"alpha", "query":"(?<=prefix-)MATCH", "caseSensitive":true,
                "matchMode":"regex", "outputMode":mode, "limit":1,
            });
            let first = call(
                stdin,
                &receiver,
                id,
                "search_project_text",
                arguments.clone(),
            );
            id += 1;
            let cursor = first["result"]["structuredContent"]["nextCursor"]
                .as_str()
                .expect("first search page cursor");
            if mode != "content" {
                let mut decoded: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).unwrap()).unwrap();
                for line in [1_u64, 9_007_199_254_740_992] {
                    decoded["line"] = json!(line);
                    let mut malformed = arguments.clone();
                    malformed["cursor"] =
                        json!(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&decoded).unwrap()));
                    let rejected = call(stdin, &receiver, id, "search_project_text", malformed);
                    id += 1;
                    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
                    assert_eq!(
                        rejected["result"]["content"][0]["text"],
                        "Denied or failed: Invalid search cursor.",
                        "{rejected}"
                    );
                    let other_project = call(
                        stdin,
                        &receiver,
                        id,
                        "read_project_text_file",
                        json!({"project":"beta", "path":"marker.txt"}),
                    );
                    id += 1;
                    assert_eq!(
                        other_project["result"]["structuredContent"]["content"],
                        "beta-marker"
                    );
                }
            }
            let mut continuation = arguments;
            continuation["cursor"] = json!(cursor);
            let second = call(stdin, &receiver, id, "search_project_text", continuation);
            id += 1;
            let output = &second["result"]["structuredContent"];
            match mode {
                "files" => assert_eq!(output["paths"], json!(["b.txt"])),
                "count" => assert_eq!(output["files"], json!([{"path":"b.txt","matchingLines":1}])),
                "content" => {
                    assert_eq!(output["files"][0]["path"], "a.txt");
                    assert_eq!(output["files"][0]["matches"][0]["line"], 2);
                }
                _ => unreachable!(),
            }
        }
    }));

    drop(child.stdin.take());
    stop_child(&mut child);
    let status = child.wait().expect("gateway exit status");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    reader.join().expect("stdio reader finished");
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    assert!(
        status.success(),
        "unexpected gateway exit: {status}: {stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn content_search_paginates_beyond_the_candidate_budget_over_stdio() {
    let fixture = Fixture::create();
    let search_root = fixture.project_root("alpha").join("search");
    fs::create_dir(&search_root).unwrap();
    for index in 0..2_100 {
        let content = match index {
            2_050 => "prefix-MATCH\nunmatched\nprefix-MATCH\n",
            2_051 | 2_099 => "prefix-MATCH\n",
            _ => "unmatched\n",
        };
        fs::write(search_root.join(format!("f{index:05}.txt")), content).unwrap();
    }
    let runtime = fixture.root.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let executable = runtime.join(if cfg!(windows) {
        "forgemcp.exe"
    } else {
        "forgemcp"
    });
    fs::copy(env!("CARGO_BIN_EXE_forgemcp"), &executable).expect("source-built runtime snapshot");
    let (mut child, receiver, reader) =
        start_server_with_program(&fixture, "read-only", &executable);

    let scenario = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");
        let mut id = 1;
        for mode in ["files", "count", "content"] {
            let mut arguments = json!({
                "project":"alpha", "path":"search", "query":"(?<=prefix-)MATCH",
                "caseSensitive":true, "matchMode":"regex", "outputMode":mode, "limit":1,
            });
            let mut cursors = BTreeSet::new();
            let mut matches = Vec::new();
            let mut finished = false;
            for page_index in 0..6 {
                let response = call(
                    stdin,
                    &receiver,
                    id,
                    "search_project_text",
                    arguments.clone(),
                );
                id += 1;
                assert_ne!(response["result"]["isError"], true, "{response}");
                let output = &response["result"]["structuredContent"];
                let values = output[if mode == "files" { "paths" } else { "files" }]
                    .as_array()
                    .unwrap_or_else(|| panic!("search results: {response}"));
                if page_index == 0 {
                    assert!(values.is_empty());
                    assert_eq!(output["truncated"], true);
                }
                for value in values {
                    if mode == "content" {
                        for matched_line in value["matches"].as_array().unwrap() {
                            matches
                                .push(json!({"path":value["path"], "line":matched_line["line"]}));
                        }
                    } else {
                        matches.push(value.clone());
                    }
                }
                let Some(cursor) = output["nextCursor"].as_str() else {
                    assert_eq!(output["truncated"], false);
                    finished = true;
                    break;
                };
                assert!(cursors.insert(cursor.to_owned()), "{mode} cursor repeated");
                arguments["cursor"] = json!(cursor);
            }
            assert!(finished, "{mode} pagination must reach the end");
            let expected = match mode {
                "files" => json!([
                    "search/f02050.txt",
                    "search/f02051.txt",
                    "search/f02099.txt"
                ]),
                "count" => json!([
                    {"path":"search/f02050.txt", "matchingLines":2},
                    {"path":"search/f02051.txt", "matchingLines":1},
                    {"path":"search/f02099.txt", "matchingLines":1},
                ]),
                "content" => json!([
                    {"path":"search/f02050.txt", "line":1},
                    {"path":"search/f02050.txt", "line":3},
                    {"path":"search/f02051.txt", "line":1},
                    {"path":"search/f02099.txt", "line":1},
                ]),
                _ => unreachable!(),
            };
            assert_eq!(json!(matches), expected, "{mode} search matches");
        }
    }));

    drop(child.stdin.take());
    stop_child(&mut child);
    let status = child.wait().expect("gateway exit status");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    reader.join().expect("stdio reader finished");
    if let Err(panic) = scenario {
        std::panic::resume_unwind(panic);
    }
    assert!(
        status.success(),
        "unexpected gateway exit: {status}: {stderr}"
    );
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn serving_fifty_projects_does_not_open_any_project_root_at_startup() {
    let fixture = Fixture::empty();
    for index in 0..50 {
        fixture.add_project(&format!("project-{index:02}"), "marker");
    }
    fs::remove_dir_all(fixture.root.join("workspaces")).expect("remove project roots");
    let (mut child, receiver, reader) = start_server(&fixture);
    let response = call(
        child.stdin.as_mut().expect("ForgeMCP stdin"),
        &receiver,
        1,
        "list_projects",
        json!({}),
    );
    assert_eq!(response["result"]["structuredContent"]["generation"], 50);
    assert_eq!(
        response["result"]["structuredContent"]["projects"]
            .as_array()
            .map(Vec::len),
        Some(50)
    );

    drop(child.stdin.take());
    stop_child(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("ForgeMCP stderr")
        .read_to_string(&mut stderr)
        .expect("read ForgeMCP stderr");
    let _ = reader.join();
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn initialized_sessions_list_and_call_tools_without_per_request_metadata() {
    let fixture = Fixture::create();
    for version in ["2025-06-18", "2025-11-25"] {
        let (mut child, receiver, reader) = start_server(&fixture);
        let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");
        let handshake = request(
            stdin,
            &receiver,
            json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize",
                "params":{
                    "protocolVersion":version, "capabilities":{},
                    "clientInfo":{"name":"session-client","version":"1.0.0"}
                }
            }),
        );
        assert_eq!(handshake["result"]["protocolVersion"], version);
        write_message(
            stdin,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .expect("initialize session");
        let catalog = request(
            stdin,
            &receiver,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        );
        let tools = catalog["result"]["tools"].as_array().expect("tool list");
        assert!(tools.iter().any(|tool| tool["name"] == "list_projects"));
        assert!(
            !tools
                .iter()
                .any(|tool| tool["name"] == "execute_project_shell")
        );
        let projects = request(
            stdin,
            &receiver,
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"list_projects","arguments":{}}
            }),
        );
        assert_eq!(projects["result"]["structuredContent"]["generation"], 2);
        assert!(projects["result"]["content"][0]["text"].is_string());
        drop(child.stdin.take());
        stop_child(&mut child);
        reader.join().expect("join stdout reader");
    }
}

#[test]
fn one_stdio_gateway_routes_parallel_projects_and_hot_adds_without_tunnel() {
    let fixture = Fixture::create();
    let (mut child, receiver, reader) = start_server(&fixture);
    let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");

    let discovery = request(
        stdin,
        &receiver,
        json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":current_params(json!({}))}),
    );
    assert_eq!(
        discovery["result"]["supportedVersions"],
        json!(["2026-07-28", "2025-11-25", "2025-06-18"])
    );

    let tools = list_all_tools(stdin, &receiver);
    let names = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(names.len(), 9);
    assert!(names.contains("list_projects"));
    assert!(names.contains("get_project_capabilities"));
    assert!(!names.contains("get_workspace_capabilities"));
    for tool in &tools {
        if tool["name"] == "list_projects" {
            continue;
        }
        assert_eq!(
            tool["inputSchema"]["properties"]["project"]["type"], "string",
            "{}",
            tool["name"]
        );
        assert!(
            tool["inputSchema"]["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|field| field == "project")),
            "{}",
            tool["name"]
        );
    }

    let projects = call(stdin, &receiver, 20, "list_projects", json!({}));
    assert_eq!(projects["result"]["structuredContent"]["generation"], 2);
    assert_eq!(
        projects["result"]["structuredContent"]["projects"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert!(
        projects["result"]["structuredContent"]["projects"]
            .as_array()
            .expect("project list")
            .iter()
            .all(|project| project.get("projectRoot").is_none())
    );

    let capabilities = call(
        stdin,
        &receiver,
        21,
        "get_project_capabilities",
        json!({"project":"alpha"}),
    );
    assert_eq!(
        capabilities["result"]["structuredContent"]["project"],
        "alpha"
    );
    assert_eq!(
        capabilities["result"]["structuredContent"]["maxAccess"],
        "read-only"
    );

    write_call(
        stdin,
        30,
        "read_project_text_file",
        json!({"project":"alpha","path":"marker.txt"}),
    );
    write_call(
        stdin,
        31,
        "read_project_text_file",
        json!({"project":"beta","path":"marker.txt"}),
    );
    let mut parallel = BTreeMap::new();
    for _ in 0..2 {
        let response = receive_message(&receiver).expect("parallel response");
        parallel.insert(response["id"].as_i64().expect("numeric id"), response);
    }
    assert_eq!(
        parallel[&30]["result"]["structuredContent"]["content"],
        "alpha-marker"
    );
    assert_eq!(
        parallel[&31]["result"]["structuredContent"]["content"],
        "beta-marker"
    );

    let missing = call(
        stdin,
        &receiver,
        40,
        "read_project_text_file",
        json!({"project":"missing","path":"marker.txt"}),
    );
    assert_eq!(missing["result"]["isError"], true);
    assert!(
        missing["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("not registered"))
    );
    let absolute = call(
        stdin,
        &receiver,
        41,
        "read_project_text_file",
        json!({"project":"D:/workspace/alpha","path":"marker.txt"}),
    );
    assert_eq!(absolute["error"]["data"]["field"], "project");

    fixture.add_project("charlie", "charlie-marker");
    let projects = call(stdin, &receiver, 50, "list_projects", json!({}));
    assert_eq!(projects["result"]["structuredContent"]["generation"], 3);
    let charlie = call(
        stdin,
        &receiver,
        51,
        "read_project_text_file",
        json!({"project":"charlie","path":"marker.txt"}),
    );
    assert_eq!(
        charlie["result"]["structuredContent"]["content"],
        "charlie-marker"
    );

    drop(child.stdin.take());
    stop_child(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("ForgeMCP stderr")
        .read_to_string(&mut stderr)
        .expect("read ForgeMCP stderr");
    let _ = reader.join();
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn edit_gateway_scopes_revisions_history_and_mutations_per_project() {
    let fixture = Fixture::empty();
    fixture.add_git_project("alpha", "shared-marker");
    fixture.add_git_project("beta", "shared-marker");
    let alpha_root = fixture.project_root("alpha");
    let beta_root = fixture.project_root("beta");
    let alpha_status_before = git_status(&alpha_root);
    let beta_status_before = git_status(&beta_root);
    assert!(alpha_status_before.is_empty());
    assert!(beta_status_before.is_empty());

    let (mut child, receiver, reader) = start_server_with_access(&fixture, "edit");
    let stdin = child.stdin.as_mut().expect("ForgeMCP stdin");
    let tools = list_all_tools(stdin, &receiver);
    assert_eq!(tools.len(), 19);
    assert!(tools.iter().any(|tool| tool["name"] == "list_projects"));
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "write_project_text_file")
    );
    for tool in &tools {
        if tool["name"] == "list_projects" {
            continue;
        }
        assert!(
            tool["inputSchema"]["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|field| field == "project")),
            "{}",
            tool["name"]
        );
    }

    let capabilities = call(
        stdin,
        &receiver,
        100,
        "get_project_capabilities",
        json!({"project":"alpha"}),
    );
    assert_eq!(
        capabilities["result"]["structuredContent"]["edit"], true,
        "{capabilities}"
    );
    assert_eq!(
        capabilities["result"]["structuredContent"]["maxAccess"],
        "edit"
    );

    let alpha_read = call(
        stdin,
        &receiver,
        101,
        "read_project_text_file",
        json!({"project":"alpha","path":"marker.txt"}),
    );
    let beta_read = call(
        stdin,
        &receiver,
        102,
        "read_project_text_file",
        json!({"project":"beta","path":"marker.txt"}),
    );
    let alpha_revision = revision(&alpha_read);
    let beta_revision = revision(&beta_read);
    assert_ne!(alpha_revision, beta_revision);
    assert!(alpha_revision.starts_with("r1:"));
    assert!(beta_revision.starts_with("r1:"));

    let cross_revision = call(
        stdin,
        &receiver,
        103,
        "write_project_text_file",
        json!({
            "project":"beta",
            "path":"marker.txt",
            "content":"must-not-write",
            "expectedRevision":alpha_revision
        }),
    );
    assert_eq!(cross_revision["error"]["data"]["reason"], "projectMismatch");
    assert_eq!(
        fs::read_to_string(beta_root.join("marker.txt")).unwrap(),
        "shared-marker"
    );

    let alpha_write = call(
        stdin,
        &receiver,
        104,
        "write_project_text_file",
        json!({
            "project":"alpha",
            "path":"marker.txt",
            "content":"alpha-v2",
            "expectedRevision":alpha_revision
        }),
    );
    let alpha_change = change_id(&alpha_write);
    let beta_write = call(
        stdin,
        &receiver,
        105,
        "write_project_text_file",
        json!({
            "project":"beta",
            "path":"marker.txt",
            "content":"beta-v2",
            "expectedRevision":beta_revision
        }),
    );
    let beta_change = change_id(&beta_write);

    let cross_change = call(
        stdin,
        &receiver,
        106,
        "rollback_project_change",
        json!({"project":"beta","changeId":alpha_change}),
    );
    assert_eq!(cross_change["result"]["isError"], true);
    assert_eq!(
        fs::read_to_string(beta_root.join("marker.txt")).unwrap(),
        "beta-v2"
    );
    let beta_history = call(
        stdin,
        &receiver,
        107,
        "list_project_changes",
        json!({"project":"beta","limit":100}),
    );
    assert!(
        beta_history["result"]["structuredContent"]["changes"]
            .as_array()
            .expect("beta changes")
            .iter()
            .all(|change| change["id"].as_str() != Some(alpha_change.as_str()))
    );

    for (offset, project) in [(0, "alpha"), (10, "beta")] {
        let path = format!("forgemcp-stage3-{project}.tmp");
        let created = call(
            stdin,
            &receiver,
            120 + offset,
            "write_project_text_file",
            json!({"project":project,"path":path,"content":"v1"}),
        );
        let created_revision = revision(&created);
        let read = call(
            stdin,
            &receiver,
            121 + offset,
            "read_project_text_file",
            json!({"project":project,"path":path}),
        );
        assert_eq!(read["result"]["structuredContent"]["content"], "v1");
        assert_eq!(revision(&read), created_revision);
        let patched = call(
            stdin,
            &receiver,
            122 + offset,
            "patch_project_text_file",
            json!({
                "project":project,
                "path":path,
                "expectedRevision":created_revision,
                "old":"v1",
                "new":"v2",
                "expectedOccurrences":1
            }),
        );
        let patched_revision = revision(&patched);
        let deleted = call(
            stdin,
            &receiver,
            123 + offset,
            "delete_project_path",
            json!({
                "project":project,
                "path":path,
                "expectedRevision":patched_revision,
                "recursive":false
            }),
        );
        assert_ne!(deleted["result"]["isError"], true);
        assert!(!fixture.project_root(project).join(&path).exists());
    }

    let alpha_rollback = call(
        stdin,
        &receiver,
        150,
        "rollback_project_change",
        json!({"project":"alpha","changeId":alpha_change}),
    );
    assert_ne!(alpha_rollback["result"]["isError"], true);
    assert_eq!(
        fs::read_to_string(alpha_root.join("marker.txt")).unwrap(),
        "shared-marker"
    );
    assert_eq!(
        fs::read_to_string(beta_root.join("marker.txt")).unwrap(),
        "beta-v2"
    );
    let beta_rollback = call(
        stdin,
        &receiver,
        151,
        "rollback_project_change",
        json!({"project":"beta","changeId":beta_change}),
    );
    assert_ne!(beta_rollback["result"]["isError"], true);
    assert_eq!(
        fs::read_to_string(beta_root.join("marker.txt")).unwrap(),
        "shared-marker"
    );

    assert_eq!(git_status(&alpha_root), alpha_status_before);
    assert_eq!(git_status(&beta_root), beta_status_before);
    drop(child.stdin.take());
    stop_child(&mut child);
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("ForgeMCP stderr")
        .read_to_string(&mut stderr)
        .expect("read ForgeMCP stderr");
    let _ = reader.join();
    assert!(stderr.is_empty(), "unexpected stderr: {stderr}");
}

#[test]
fn pc5_stdio_shell_network_capabilities_tool_counts_and_invalid_inputs() {
    let fixture = Fixture::create();
    let alpha_id = {
        let registry = ProjectRegistry::open(&fixture.data_root).unwrap();
        registry.find("alpha").unwrap().project_id
    };

    // Confirm 9 / 19 / 28 tool surface counts remain unchanged in independent stdio sessions.
    for (mode, expected_count) in [
        ("read-only", 9usize),
        ("edit", 19usize),
        ("sandboxed-exec", 28usize),
    ] {
        let (mut child, receiver, reader) = start_server_with_access(&fixture, mode);
        let tools = list_all_tools(child.stdin.as_mut().unwrap(), &receiver);
        assert_eq!(tools.len(), expected_count, "mode {mode}");
        if mode == "sandboxed-exec" {
            for shell_tool in ["execute_project_shell", "execute_project_shell_write"] {
                let entry = tools
                    .iter()
                    .find(|item| item["name"] == shell_tool)
                    .expect("shell tool present");
                assert!(entry["inputSchema"]["properties"].get("network").is_some());
                assert!(
                    !entry["inputSchema"]["required"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|field| field == "network")
                );
            }
        }
        drop(child.stdin.take());
        stop_child(&mut child);
        let _ = reader.join();
    }

    // Exercise get_project_capabilities, legacy read calls, and invalid network syntax over stdio.
    let (mut child, receiver, reader) = start_server_with_access(&fixture, "sandboxed-exec");
    let stdin = child.stdin.as_mut().unwrap();
    let caps = call(
        stdin,
        &receiver,
        1,
        "get_project_capabilities",
        json!({"project": "alpha"}),
    );
    assert_ne!(caps["result"]["isError"], true, "{caps}");
    assert!(caps["result"]["structuredContent"]["shellNetwork"]["readOnly"].is_null());
    assert!(caps["result"]["structuredContent"]["shellNetwork"]["workspaceWrite"].is_null());

    // Legacy tool call continues working identically.
    let read = call(
        stdin,
        &receiver,
        2,
        "read_project_text_file",
        json!({"project": "alpha", "path": "marker.txt"}),
    );
    assert_eq!(
        read["result"]["structuredContent"]["content"],
        "alpha-marker"
    );

    // Invalid network inputs return JSON-RPC INVALID_PARAMS without leaking fixture host paths.
    let fixture_root = fixture.root.to_string_lossy().into_owned();
    for (rpc_id, bad_network) in [
        (3, json!("")),
        (4, json!("host-only")),
        (5, json!("001")),
        (6, json!("custom")),
        (7, json!("internet-only")),
        (
            8,
            json!(format!("sn1:{alpha_id}:local:read-only:internet-only:v1")),
        ),
        (
            9,
            json!(format!("sn1:{alpha_id}:local:read-only:host-only:v0")),
        ),
        (10, json!({"mode": "host-only", "grantVersion": 1})),
    ] {
        let reply = call(
            stdin,
            &receiver,
            rpc_id,
            "execute_project_shell",
            json!({
                "project": "alpha",
                "command": "Write-Output ok",
                "network": bad_network
            }),
        );
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
        assert!(!reply.to_string().contains(&fixture_root), "{reply}");
    }

    drop(child.stdin.take());
    stop_child(&mut child);
    let _ = reader.join();
}

fn start_server(
    fixture: &Fixture,
) -> (
    Child,
    mpsc::Receiver<std::io::Result<String>>,
    thread::JoinHandle<()>,
) {
    start_server_with_access(fixture, "read-only")
}

fn start_server_with_access(
    fixture: &Fixture,
    max_access: &str,
) -> (
    Child,
    mpsc::Receiver<std::io::Result<String>>,
    thread::JoinHandle<()>,
) {
    start_server_with_program(
        fixture,
        max_access,
        Path::new(env!("CARGO_BIN_EXE_forgemcp")),
    )
}

fn start_server_with_program(
    fixture: &Fixture,
    max_access: &str,
    executable: &Path,
) -> (
    Child,
    mpsc::Receiver<std::io::Result<String>>,
    thread::JoinHandle<()>,
) {
    start_server_with_options(fixture, max_access, executable, &[])
}

fn start_server_with_options(
    fixture: &Fixture,
    max_access: &str,
    executable: &Path,
    options: &[String],
) -> (
    Child,
    mpsc::Receiver<std::io::Result<String>>,
    thread::JoinHandle<()>,
) {
    let mut child = Command::new(executable)
        .args(["serve", "--data-root"])
        .arg(&fixture.data_root)
        .args(["--max-access", max_access])
        .args(options)
        .env_remove("FORGEMCP_LOG_LEVEL")
        .env_remove("FORGEMCP_LOG_FILE")
        .env_remove("FORGEMCP_PHASE_TIMING")
        .env_remove("FORGEMCP_NATIVE_PHASE_TIMING")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start ForgeMCP gateway");
    let stdout = child.stdout.take().expect("ForgeMCP stdout");
    let (sender, receiver) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    (child, receiver, reader)
}

fn revision(response: &Value) -> String {
    response["result"]["structuredContent"]["revision"]
        .as_str()
        .unwrap_or_else(|| panic!("project-scoped revision: {response}"))
        .to_owned()
}

fn change_id(response: &Value) -> String {
    response["result"]["structuredContent"]["changeId"]
        .as_str()
        .expect("project change id")
        .to_owned()
}

fn git(project_root: &PathBuf, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(["-c", "user.name=ForgeMCP Acceptance"])
        .args(["-c", "user.email=forgemcp-acceptance@example.invalid"])
        .arg("-C")
        .arg(project_root)
        .args(arguments)
        .output()
        .expect("start Git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        arguments,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_status(project_root: &PathBuf) -> Vec<u8> {
    git(project_root, &["status", "--porcelain=v2", "-z"])
}

fn list_all_tools(
    stdin: &mut impl Write,
    receiver: &mpsc::Receiver<std::io::Result<String>>,
) -> Vec<Value> {
    let mut tools = Vec::new();
    let mut cursor = None;
    let mut id = 10;
    loop {
        let response = request(
            stdin,
            receiver,
            json!({
                "jsonrpc":"2.0",
                "id":id,
                "method":"tools/list",
                "params":current_params(match &cursor {
                    Some(cursor) => json!({"cursor":cursor}),
                    None => json!({}),
                })
            }),
        );
        tools.extend(
            response["result"]["tools"]
                .as_array()
                .expect("tool page")
                .iter()
                .cloned(),
        );
        cursor = response["result"]["nextCursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
        id += 1;
    }
    tools
}

fn call(
    stdin: &mut impl Write,
    receiver: &mpsc::Receiver<std::io::Result<String>>,
    id: i64,
    name: &str,
    arguments: Value,
) -> Value {
    request(
        stdin,
        receiver,
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":current_params(json!({"name":name,"arguments":arguments}))
        }),
    )
}

fn write_call(stdin: &mut impl Write, id: i64, name: &str, arguments: Value) {
    write_message(
        stdin,
        &json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":current_params(json!({"name":name,"arguments":arguments}))
        }),
    )
    .expect("write tool call");
}

fn request(
    stdin: &mut impl Write,
    receiver: &mpsc::Receiver<std::io::Result<String>>,
    message: Value,
) -> Value {
    write_message(stdin, &message).expect("write MCP request");
    receive_message(receiver).expect("receive MCP response")
}

fn current_params(mut params: Value) -> Value {
    params
        .as_object_mut()
        .expect("MCP request params")
        .insert(
            "_meta".to_owned(),
            json!({
                "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientCapabilities":{},
                "io.modelcontextprotocol/clientInfo":{"name":"multi-project-stdio-test","version":"1.0.0"}
            }),
        );
    params
}

fn write_message(stdin: &mut impl Write, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *stdin, value).map_err(|_| "request encoding failed".to_owned())?;
    stdin
        .write_all(b"\n")
        .and_then(|()| stdin.flush())
        .map_err(|_| "request write failed".to_owned())
}

fn receive_message(receiver: &mpsc::Receiver<std::io::Result<String>>) -> Result<Value, String> {
    let line = receiver
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| "ForgeMCP response timed out".to_owned())?
        .map_err(|_| "ForgeMCP response read failed".to_owned())?;
    serde_json::from_str(&line).map_err(|_| "ForgeMCP returned invalid JSON".to_owned())
}

fn stop_child(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}
