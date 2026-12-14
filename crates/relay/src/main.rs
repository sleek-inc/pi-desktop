use clap::Parser;
use pi_relay::{Config, Relay, store::MemoryStore};
use std::net::SocketAddr;
use tracing_subscriber::EnvFilter;

/// Relay between pi --rc hosts and Pi Desktop clients.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Address to listen on.
    #[arg(long, env = "PI_RELAY_LISTEN", default_value = "127.0.0.1:8787")]
    listen: SocketAddr,
    /// Shared token every device must present. Required off loopback.
    #[arg(long, env = "PI_RELAY_TOKEN")]
    token: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();
    if args.token.is_none() && !args.listen.ip().is_loopback() {
        anyhow::bail!("refusing to listen on {} without --token", args.listen);
    }
    let relay = Relay::new(MemoryStore::new(), Config { token: args.token });
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!("relay listening on ws://{}/ws", listener.local_addr()?);
    axum::serve(listener, relay.router())
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
