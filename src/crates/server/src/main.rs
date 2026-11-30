use foldvia_server::{AppState, ServerLimits, Store, router};
use std::{env::VarError, net::SocketAddr, path::PathBuf};

/// Branded variables win; legacy names keep existing deployments working.
fn env(name: &str, legacy: &str) -> Result<String, VarError> {
    match std::env::var(name) {
        Ok(value) => Ok(value),
        Err(VarError::NotPresent) => std::env::var(legacy),
        Err(error) => Err(error),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if let Some(arg) = std::env::args().nth(1)
        && matches!(arg.as_str(), "--version" | "-V" | "--help" | "-h")
    {
        println!(
            "Foldvia 折距 服务端 {}（线协议 {}）",
            env!("CARGO_PKG_VERSION"),
            foldvia_protocol::VERSION
        );
        return Ok(());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let bind: SocketAddr = env("FOLDVIA_BIND", "REMOTELINK_RUST_BIND")
        .unwrap_or_else(|_| "127.0.0.1:47991".into())
        .parse()?;
    if !bind.ip().is_loopback() {
        return Err("HTTP backend must bind loopback behind the HTTPS reverse proxy".into());
    }
    let data = PathBuf::from(
        std::env::var_os("FOLDVIA_DATA")
            .or_else(|| std::env::var_os("REMOTELINK_RUST_DATA"))
            .ok_or("set FOLDVIA_DATA to a dedicated, private data directory")?,
    );
    std::fs::create_dir_all(&data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&data)?.permissions().mode() & 0o077 != 0 {
            return Err("data directory must have mode 0700".into());
        }
    }
    let limits = ServerLimits::from_env()?;
    tracing::info!(
        accounts = limits.accounts,
        online_devices = limits.online_devices,
        remote_sessions = limits.remote_sessions,
        "server resource limits"
    );
    let mut state = AppState::new(Store::with_limits(
        rusqlite::Connection::open(data.join("server.sqlite3"))?,
        limits,
    )?);
    let reliable = env("FOLDVIA_QUIC_BIND", "REMOTELINK_RUST_QUIC_BIND")
        .unwrap_or_else(|_| "[::]:47981".into())
        .parse()?;
    let media = env("FOLDVIA_MEDIA_BIND", "REMOTELINK_RUST_MEDIA_BIND")
        .unwrap_or_else(|_| "[::]:47982".into())
        .parse()?;
    let network = foldvia_server::network::NetworkServer::start(&mut state, reliable, media)?;
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, protocol=foldvia_protocol::VERSION, "Foldvia dual-plane service listening");
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            // Stop network admission and both planes before draining HTTP polls.
            let traffic = network.traffic();
            drop(network);
            tracing::info!(
                udp_bytes = traffic.udp_forwarded_bytes,
                reliable_bytes = traffic.reliable_forwarded_bytes,
                media_bytes = traffic.media_forwarded_bytes,
                media_rejected = traffic.media_rejected_datagrams,
                "network service stopped; process forwarding totals"
            );
        })
        .await?;
    Ok(())
}
