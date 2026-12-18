#![forbid(unsafe_code)]

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let service = forgemcp_runner_service::run_from_environment().await?;
    eprintln!(
        "ForgeMCP Rust runner service listening at {}",
        service.origin
    );
    shutdown_signal().await;
    service
        .close()
        .await
        .map_err(|error| anyhow::anyhow!(error.message().to_owned()))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
