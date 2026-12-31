#![forbid(unsafe_code)]

pub mod config;
#[doc(hidden)]
pub mod contract;
pub mod diagnostics;
mod handler;
mod history_dispatch;
mod image_download;
mod image_limiter;
mod image_write;
pub mod mxc;
mod project_gateway;
pub mod project_registry;
mod read_limiter;
mod root_authorization;
mod task_manager;
mod tool_discovery;

/// Internal execution boundary exports used by local PC4 acceptance examples.
#[doc(hidden)]
pub mod pc4_acceptance {
    pub use crate::project_gateway::{ProjectContext, ProjectExecution, ProjectGateway};
    pub use crate::read_limiter::ReadLimiter;
    pub use crate::task_manager::{ExecutionTaskManager, ShellWaitResult, TaskToolResult};
}

use anyhow::{Context, Result};
use config::GatewayConfiguration;
use handler::ForgeMcpHandler;
use project_gateway::ProjectGateway;
use rmcp::{ServiceExt, transport::stdio};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::sync::CancellationToken;

pub async fn run_gateway(configuration: GatewayConfiguration) -> Result<()> {
    let (diagnostics, worker) = diagnostics::Diagnostics::start(&configuration.diagnostics)?;
    let result = run_gateway_with_diagnostics(configuration, diagnostics.clone()).await;
    drop(diagnostics);
    if let Some(worker) = worker {
        worker.finish();
    }
    result
}

async fn run_gateway_with_diagnostics(
    configuration: GatewayConfiguration,
    diagnostics: diagnostics::Diagnostics,
) -> Result<()> {
    let gateway = Arc::new(ProjectGateway::open_for_client(
        &configuration.data_root,
        configuration.max_access,
        &configuration.client,
    )?);
    let handler = ForgeMcpHandler::from_gateway_configuration(&configuration, gateway.clone())?
        .with_diagnostics(diagnostics);
    #[cfg(windows)]
    let result = {
        let mut requests = tokio::time::interval(std::time::Duration::from_millis(200));
        requests.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let serving = run_stdio(handler);
        tokio::pin!(serving);
        loop {
            tokio::select! {
                result = &mut serving => break result,
                _ = requests.tick() => gateway.release_requested_idle_project(),
            }
        }
    };
    #[cfg(not(windows))]
    let result = run_stdio(handler).await;
    gateway.close().await.map_err(anyhow::Error::msg)?;
    result
}

async fn run_stdio(handler: ForgeMcpHandler) -> Result<()> {
    let read_shutdown = handler.read_shutdown_token();
    let (input, output) = stdio();
    let service = handler
        .serve((
            ReadShutdown {
                input,
                cancellation: read_shutdown.clone(),
            },
            ReadShutdown {
                input: output,
                cancellation: read_shutdown.clone(),
            },
        ))
        .await
        .context("MCP stdio initialization failed.")?;
    let cancellation = service.cancellation_token();
    let mut waiting = Box::pin(service.waiting());
    tokio::select! {
        result = &mut waiting => {
            read_shutdown.cancel();
            result.context("MCP stdio service failed.")?;
            return Ok(());
        }
        () = shutdown_signal() => {
            read_shutdown.cancel();
            cancellation.cancel();
        },
    }
    waiting.await.context("MCP stdio shutdown failed.")?;
    Ok(())
}

// rmcp drains in-flight responses on EOF. Cancel reads before that drain starts.
struct ReadShutdown<R> {
    input: R,
    cancellation: CancellationToken,
}

impl<R: AsyncRead + Unpin> AsyncRead for ReadShutdown<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let filled = buffer.filled().len();
        let had_capacity = buffer.remaining() > 0;
        let result = Pin::new(&mut this.input).poll_read(context, buffer);
        if matches!(&result, Poll::Ready(Err(_)))
            || (matches!(&result, Poll::Ready(Ok(())))
                && had_capacity
                && buffer.filled().len() == filled)
        {
            this.cancellation.cancel();
        }
        result
    }
}

impl<R> Drop for ReadShutdown<R> {
    fn drop(&mut self) {
        self.cancellation.cancel();
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ReadShutdown<W> {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.input).poll_write(context, buffer);
        if matches!(&result, Poll::Ready(Err(_))) {
            this.cancellation.cancel();
        }
        result
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.input).poll_flush(context);
        if matches!(&result, Poll::Ready(Err(_))) {
            this.cancellation.cancel();
        }
        result
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        context: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        this.cancellation.cancel();
        Pin::new(&mut this.input).poll_shutdown(context)
    }
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let terminate = signal(SignalKind::terminate());
        if let Ok(mut terminate) = terminate {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn input_eof_cancels_reads_but_empty_buffers_do_not() {
        let token = CancellationToken::new();
        let mut input = ReadShutdown {
            input: &b"x"[..],
            cancellation: token.clone(),
        };
        assert_eq!(input.read(&mut []).await.unwrap(), 0);
        assert!(!token.is_cancelled());
        let mut byte = [0];
        assert_eq!(input.read(&mut byte).await.unwrap(), 1);
        assert!(!token.is_cancelled());
        assert_eq!(input.read(&mut byte).await.unwrap(), 0);
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn broken_output_cancels_reads() {
        let token = CancellationToken::new();
        let (output, peer) = tokio::io::duplex(16);
        drop(peer);
        let mut output = ReadShutdown {
            input: output,
            cancellation: token.clone(),
        };
        assert!(output.write_all(b"response").await.is_err());
        assert!(token.is_cancelled());
    }
}
