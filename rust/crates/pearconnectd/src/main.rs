//! pearconnectd-rs: drop-in replacement for `pearconnectd` (python -m pearconnect --daemon).

use pearconnect_core::protocol::{DEFAULT_PORT, STREAM_PORT};
use pearconnect_core::Daemon;
use std::time::Duration;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("PEARCONNECT_LOG").unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    // Few threads: the daemon is I/O bound; blocking work goes to the blocking pool.
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    rt.block_on(async {
        let daemon = Daemon::new(DEFAULT_PORT, STREAM_PORT, None)?;
        daemon.start().await?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = term.recv() => {},
        }
        tracing::info!("stopping");
        let _ = tokio::time::timeout(Duration::from_secs(10), daemon.stop()).await;
        anyhow::Ok(())
    })?;
    rt.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}
