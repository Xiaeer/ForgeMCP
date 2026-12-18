#![forbid(unsafe_code)]

use forgemcp_server::{
    config::resolve_gateway_configuration_from,
    mxc,
    project_registry::{handles_project_cli, run_project_cli},
};
use std::collections::BTreeMap;

#[tokio::main]
async fn main() {
    if let Some(exit_code) = forgemcp_workspace::run_regex_worker_if_requested() {
        std::process::exit(exit_code);
    }
    let arguments = std::env::args().skip(1).collect::<Vec<_>>();
    let result = if arguments == ["doctor"] {
        mxc::doctor().await
    } else if arguments == ["--version"] {
        println!("ForgeMCP {}", env!("CARGO_PKG_VERSION"));
        Ok(())
    } else if handles_project_cli(&arguments) {
        run_project_cli(&arguments).await
    } else if arguments.first().map(String::as_str) == Some("serve") {
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let configuration = std::env::current_dir()
            .map_err(anyhow::Error::from)
            .and_then(|cwd| {
                resolve_gateway_configuration_from(
                    &arguments[1..],
                    &environment,
                    &cwd,
                    cfg!(windows),
                )
            });
        match configuration {
            Ok(configuration) => forgemcp_server::run_gateway(configuration).await,
            Err(error) => Err(error),
        }
    } else {
        Err(anyhow::anyhow!(
            "Usage: forgemcp doctor | project ... | serve [--client <id>] [--data-root <path>] [--max-access <mode>] [--log-level <off|error|warn|info|debug>] [--log-file <new-path|->]"
        ))
    };
    if let Err(error) = result {
        // Preserve the complete anyhow source chain. In particular, rmcp's
        // stdio initialization errors distinguish an unexpected first MCP
        // message from an early EOF or a response-write failure; printing only
        // the outer context made all of those regressions look identical.
        eprintln!("ForgeMCP failed to start: {error:#}");
        std::process::exit(1);
    }
}
