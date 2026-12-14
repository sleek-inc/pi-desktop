use clap::{Parser, Subcommand};
use pi_relay::hosted::{GithubOAuth, HostedConfig};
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
    /// Shared token every device must present. Required off loopback unless
    /// the relay is hosted.
    #[arg(long, env = "PI_RELAY_TOKEN")]
    token: Option<String>,
    /// MongoDB connection string (a replica set). Without it the relay keeps
    /// everything in memory and forgets it on exit.
    #[arg(long, env = "PI_RELAY_MONGO_URI")]
    mongo_uri: Option<String>,
    /// Database name, when the URI doesn't name one.
    #[arg(long, env = "PI_RELAY_MONGO_DB")]
    mongo_db: Option<String>,

    /// Run as a hosted relay with accounts, reachable at this public URL
    /// (https://...). Devices then sign in instead of sharing a token.
    #[arg(long, env = "PI_RELAY_PUBLIC_URL")]
    public_url: Option<String>,
    #[arg(long, env = "PI_RELAY_GITHUB_CLIENT_ID")]
    github_client_id: Option<String>,
    #[arg(long, env = "PI_RELAY_GITHUB_CLIENT_SECRET")]
    github_client_secret: Option<String>,
    /// SMTP URL for sign-in emails, e.g. smtps://user:pass@smtp.example.com.
    #[arg(long, env = "PI_RELAY_SMTP_URL")]
    smtp_url: Option<String>,
    #[arg(
        long,
        env = "PI_RELAY_MAIL_FROM",
        default_value = "Pi Desktop <no-reply@localhost>"
    )]
    mail_from: String,
    /// Days of history kept per plan, e.g. free=7,pro=90.
    #[arg(long, env = "PI_RELAY_RETENTION", default_value = "free=7,pro=90")]
    retention: String,

    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Exit 0 if the relay on --listen answers /healthz. For container
    /// health checks, since the image has no shell or curl.
    Health,
    /// Account administration on a hosted relay (needs --mongo-uri).
    Admin {
        #[command(subcommand)]
        cmd: AdminCmd,
    },
}

#[derive(Subcommand)]
enum AdminCmd {
    /// Put an account on a plan (by email).
    SetPlan { email: String, plan: String },
}

async fn serve<S: Store>(store: S, config: Config, listen: SocketAddr) -> anyhow::Result<()> {
    let relay = Relay::new(store, config);
    let listener = tokio::net::TcpListener::bind(listen).await?;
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

fn hosted_config(args: &Args) -> anyhow::Result<Option<HostedConfig>> {
    let Some(url) = &args.public_url else {
        return Ok(None);
    };
    let github = match (&args.github_client_id, &args.github_client_secret) {
        (Some(id), Some(secret)) => Some(GithubOAuth {
            client_id: id.clone(),
            client_secret: secret.clone(),
        }),
        (None, None) => None,
        _ => anyhow::bail!("GitHub sign-in needs both a client id and a client secret"),
    };
    let mut state_secret = [0u8; 32];
    getrandom::fill(&mut state_secret).map_err(|e| anyhow::anyhow!("random: {e}"))?;
    Ok(Some(HostedConfig {
        public_url: url.trim_end_matches('/').to_string(),
        github,
        smtp_url: args.smtp_url.clone(),
        mail_from: args.mail_from.clone(),
        retention_days: HostedConfig::parse_retention(&args.retention)
            .map_err(|e| anyhow::anyhow!(e))?,
        state_secret,
    }))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();

    if let Some(Cmd::Health) = &args.cmd {
        let port = args.listen.port();
        let url = format!("http://127.0.0.1:{port}/healthz");
        let ok = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()?
            .get(&url)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success());
        if !ok {
            anyhow::bail!("{url} did not answer");
        }
        return Ok(());
    }
    if let Some(Cmd::Admin { cmd }) = &args.cmd {
        let uri = args
            .mongo_uri
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("admin commands need --mongo-uri"))?;
        let store = MongoStore::connect(uri, args.mongo_db.as_deref()).await?;
        match cmd {
            AdminCmd::SetPlan { email, plan } => {
                if store.set_plan(&email.to_lowercase(), plan).await? {
                    println!("{email} is on {plan}");
                } else {
                    anyhow::bail!("no account with email {email}");
                }
            }
        }
        return Ok(());
    }

    let hosted = hosted_config(&args)?;
    if hosted.is_none() && args.token.is_none() && !args.listen.ip().is_loopback() {
        anyhow::bail!(
            "refusing to listen on {} without --token (or --public-url for a hosted relay)",
            args.listen
        );
    }
    if hosted.is_some() && args.mongo_uri.is_none() {
        tracing::warn!("hosted relay without --mongo-uri: accounts are lost on restart");
    }
    let config = Config {
        token: args.token.clone(),
        hosted,
    };
    match &args.mongo_uri {
        Some(uri) => {
            let store = MongoStore::connect(uri, args.mongo_db.as_deref()).await?;
            tracing::info!("using MongoDB");
            serve(store, config, args.listen).await
        }
        None => {
            tracing::warn!("no --mongo-uri: keeping state in memory");
            serve(MemoryStore::new(), config, args.listen).await
        }
    }
}
