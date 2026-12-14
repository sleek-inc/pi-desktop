use clap::Parser;
use pi_relay::{Config, Relay, mongo::MongoStore, store::MemoryStore, store::Store};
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
    /// MongoDB connection string (a replica set). Without it the relay keeps
    /// everything in memory and forgets it on exit.
    #[arg(long, env = "PI_RELAY_MONGO_URI")]
    mongo_uri: Option<String>,
    /// Database name, when the URI doesn't name one.
    #[arg(long, env = "PI_RELAY_MONGO_DB")]
    mongo_db: Option<String>,
}

async fn serve<S: Store>(store: S, args: &Args) -> anyhow::Result<()> {
    let relay = Relay::new(
        store,
        Config {
            token: args.token.clone(),
        },
    );
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    tracing::info!("relay listening on ws://{}/ws", listener.local_addr()?);
    axum::serve(listener, relay.router())
        .with_graceful_shutdown(async {
            let ctrl_c = async {
                let _ = tokio::signal::ctrl_c().await;
            };
            #[cfg(unix)]
            let term = async {
                if let Ok(mut s) =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                {
                    s.recv().await;
                }
            };
            #[cfg(not(unix))]
            let term = std::future::pending::<()>();
            tokio::select! { _ = ctrl_c => {}, _ = term => {} }
        })
        .await?;
    Ok(())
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
    match &args.mongo_uri {
        Some(uri) => {
            let store = MongoStore::connect(uri, args.mongo_db.as_deref()).await?;
            tracing::info!("using MongoDB");
            serve(store, &args).await
        }
        None => {
            tracing::warn!("no --mongo-uri: keeping state in memory");
            serve(MemoryStore::new(), &args).await
        }
    }
}
