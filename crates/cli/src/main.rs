//! `pdctl`: talk to pi --rc hosts through a relay from the command line.
//!
//! ```text
//! pdctl pair K7P2-9XQM-4TWD-HC3A
//! pdctl projects
//! pdctl sessions api
//! pdctl start api "add a test for the parser"
//! pdctl send 3f2a "now run it"
//! pdctl attach 3f2a --after 0
//! ```

mod render;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use pi_client::{Conn, Identity, default_identity_path};
use pi_protocol::Frame;
use pi_protocol::app::{
    AppRequest, BaseChoice, CloseAction, HostStatus, ProjectInfo, SessionRole, SessionSummary,
};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Command-line client for pi --rc hosts")]
struct Cli {
    /// Relay WebSocket URL.
    #[arg(
        long,
        global = true,
        env = "PI_RELAY_URL",
        default_value = "ws://127.0.0.1:8787/ws"
    )]
    relay: String,
    /// Relay token.
    #[arg(long, global = true, env = "PI_RELAY_TOKEN")]
    token: Option<String>,
    /// Host id or name. Defaults to the only online host.
    #[arg(long, global = true, env = "PI_HOST")]
    host: Option<String>,
    /// This device's identity file.
    #[arg(long, global = true, env = "PDCTL_IDENTITY")]
    identity: Option<PathBuf>,
    /// Print opened events as JSON lines instead of rendering them.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Base {
    Default,
    Head,
}

#[derive(Clone, Copy, ValueEnum)]
enum Finish {
    Merge,
    Push,
    Discard,
}

#[derive(Clone, Copy, ValueEnum)]
enum Close {
    Keep,
    Remove,
    Discard,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pair this device with the host showing the code.
    Pair { code: String },
    /// This device's id and key fingerprint.
    Whoami,
    /// List the hosts this device is paired with.
    Hosts,
    /// Show a host's status.
    Status,
    /// List a host's projects.
    Projects,
    /// Talk to a project's coordinator, which starts threads for the work.
    Ask {
        project: String,
        prompt: String,
        /// Load (true) or ignore (false) the project's own .pi settings.
        #[arg(long)]
        trust: Option<bool>,
    },
    /// List a project's sessions.
    Sessions { project: String },
    /// Start a session in a project and stream it until pi settles.
    Start {
        project: String,
        /// First prompt.
        prompt: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum, default_value = "default")]
        base: Base,
        /// provider/model for pi.
        #[arg(long)]
        model: Option<String>,
        /// Return once started instead of streaming.
        #[arg(long)]
        detach: bool,
        /// Load (true) or ignore (false) the project's own .pi settings.
        #[arg(long)]
        trust: Option<bool>,
        /// Start from a GitHub pull request's head.
        #[arg(long)]
        pr: Option<u32>,
    },
    /// List a project's open pull requests (needs the GitHub CLI on the host).
    Prs { project: String },
    /// Send a prompt to a session and stream until pi settles.
    Send {
        session: String,
        prompt: String,
        /// Steer the current run instead of queueing a new prompt.
        #[arg(long)]
        steer: bool,
    },
    /// Print a session's log from `--after`, then follow it live.
    Attach {
        session: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    /// Abort the current run.
    Abort { session: String },
    /// Stop a session's pi process (the worktree stays).
    Stop { session: String },
    /// Stop a session and decide what happens to its worktree.
    Close {
        session: String,
        #[arg(long, value_enum, default_value = "keep")]
        action: Close,
    },
    /// Show a session's branch against its base as a patch.
    Diff { session: String },
    /// Finish a session: commit and merge into the base, commit and push, or discard.
    Finish {
        session: String,
        #[arg(value_enum)]
        action: Finish,
        /// Commit message for uncommitted changes.
        #[arg(long, short)]
        message: Option<String>,
    },
    /// Send any pi RPC command, given as JSON.
    Rpc { session: String, command: String },
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap());
}

/// Print events for `session_id` until pi settles (or forever when `follow`).
async fn stream(c: &mut Conn, session_id: &str, follow: bool, json: bool) -> Result<()> {
    let mut r = render::Renderer::new(json);
    loop {
        match c.next().await? {
            Frame::Event(ev) if ev.session_id == session_id => {
                let opened = c.open_event(&ev).await?;
                if r.event(&opened) && !follow {
                    return Ok(());
                }
            }
            Frame::Error { message, .. } => bail!("relay: {message}"),
            _ => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let path = cli
        .identity
        .clone()
        .unwrap_or_else(|| default_identity_path("pdctl"));
    let machine = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "this machine".into());
    let identity = Identity::load_or_create(&path, &format!("pdctl on {machine}"))
        .with_context(|| format!("identity {}", path.display()))?;

    if let Cmd::Whoami = cli.cmd {
        println!("device  {}", identity.device_id());
        println!("key     {}", identity.fingerprint());
        println!("file    {}", path.display());
        for (id, h) in identity.hosts() {
            println!(
                "paired  {id}  {}  via {}",
                h.name.as_deref().unwrap_or(""),
                h.relay
            );
        }
        return Ok(());
    }

    let mut c = Conn::open(&cli.relay, cli.token.clone(), identity).await?;

    match &cli.cmd {
        Cmd::Pair { code } => {
            eprintln!("pairing…");
            let host = c.pair(code).await?;
            let name = c
                .hosts
                .iter()
                .find(|h| h.host_id == host)
                .and_then(|h| h.name.clone());
            println!(
                "paired with {host}{}",
                name.map(|n| format!(" ({n})")).unwrap_or_default()
            );
            return Ok(());
        }
        Cmd::Hosts => {
            for h in &c.hosts {
                println!(
                    "{} {}  {}",
                    if h.online { "●" } else { "○" },
                    h.host_id,
                    h.name.as_deref().unwrap_or("")
                );
            }
            return Ok(());
        }
        _ => {}
    }
    let host = c.pick_host(cli.host.as_deref())?;

    match cli.cmd {
        Cmd::Pair { .. } | Cmd::Hosts | Cmd::Whoami => unreachable!(),
        Cmd::Status => {
            let s: HostStatus = c.call_as(&host, &AppRequest::Status).await?;
            println!("{}  {}", s.name, s.root);
            println!(
                "projects {}   sessions {} / {} running",
                s.projects, s.running, s.capacity
            );
        }
        Cmd::Projects => {
            let v = c.call(&host, &AppRequest::ListProjects).await?;
            if cli.json {
                print_json(&v);
                return Ok(());
            }
            let projects: Vec<ProjectInfo> = serde_json::from_value(v)?;
            for p in projects {
                println!(
                    "{:<24} {:<4} {} running   {}",
                    p.name,
                    if p.git { "git" } else { "" },
                    p.running,
                    p.id
                );
            }
        }
        Cmd::Sessions { project } => {
            let pid = c.project_id(&host, &project).await?;
            let v = c
                .call(&host, &AppRequest::ListSessions { project_id: pid })
                .await?;
            if cli.json {
                print_json(&v);
                return Ok(());
            }
            let list: Vec<SessionSummary> = serde_json::from_value(v)?;
            for s in list {
                println!(
                    "{}{} {:<8} {:<28} {}",
                    s.id,
                    // The project's coordinator.
                    if s.role == SessionRole::Coordinator {
                        "*"
                    } else {
                        " "
                    },
                    format!("{:?}", s.state).to_lowercase(),
                    s.name.as_deref().or(s.branch.as_deref()).unwrap_or("-"),
                    s.preview
                        .as_deref()
                        .or(s.first_message.as_deref())
                        .unwrap_or("")
                        .replace('\n', " ")
                );
            }
        }
        Cmd::Ask {
            project,
            prompt,
            trust,
        } => {
            let pid = c.project_id(&host, &project).await?;
            let req = |prompt| AppRequest::OpenCoordinator {
                project_id: pid.clone(),
                prompt,
                model: None,
                trust,
            };
            let s: SessionSummary = c.call_as(&host, &req(None)).await?;
            c.subscribe(&s.id, s.head_seq).await?;
            let _: SessionSummary = c.call_as(&host, &req(Some(prompt))).await?;
            stream(&mut c, &s.id, false, cli.json).await?;
        }
        Cmd::Start {
            project,
            prompt,
            name,
            base,
            model,
            detach,
            trust,
            pr,
        } => {
            let pid = c.project_id(&host, &project).await?;
            let req = AppRequest::StartSession {
                project_id: pid,
                name,
                prompt: prompt.clone(),
                base: Some(match base {
                    Base::Default => BaseChoice::Default,
                    Base::Head => BaseChoice::Head,
                }),
                model,
                trust,
                pull_request: pr,
            };
            let s: SessionSummary = c.call_as(&host, &req).await?;
            eprintln!(
                "session {}{}",
                s.id,
                s.branch
                    .as_deref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default()
            );
            if !detach && prompt.is_some() {
                c.subscribe(&s.id, 0).await?;
                stream(&mut c, &s.id, false, cli.json).await?;
            }
        }
        Cmd::Send {
            session,
            prompt,
            steer,
        } => {
            let s = c.find_session(&host, &session).await?;
            c.subscribe(&s.id, s.head_seq).await?;
            let command = if steer {
                json!({"type": "steer", "message": prompt})
            } else {
                json!({"type": "prompt", "message": prompt, "streamingBehavior": "followUp"})
            };
            let data = c
                .call(
                    &host,
                    &AppRequest::Rpc {
                        session_id: s.id.clone(),
                        command,
                    },
                )
                .await?;
            if data["disposition"] == "handled" {
                // A command pi or an extension ran: print what it logged, no run follows.
                let mut r = render::Renderer::new(cli.json);
                // What it prints can come just after the answer.
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let now = c.find_session(&host, &s.id).await?;
                for f in c.take_backlog() {
                    if let Frame::Event(ev) = f
                        && ev.session_id == s.id
                    {
                        let opened = c.open_event(&ev).await?;
                        r.event(&opened);
                    }
                }
                println!();
                if let Some(question) = now.waiting {
                    eprintln!("pi shows “{question}” and waits; answer it in Pi Desktop");
                }
                if let (Some(name), Some(b64)) = (
                    data["download"]["name"].as_str(),
                    data["download"]["base64"].as_str(),
                ) {
                    use base64::Engine;
                    let file = std::path::Path::new(name).file_name().unwrap_or_default();
                    std::fs::write(file, base64::engine::general_purpose::STANDARD.decode(b64)?)?;
                    eprintln!("saved {}", file.to_string_lossy());
                }
            } else {
                stream(&mut c, &s.id, false, cli.json).await?;
            }
        }
        Cmd::Attach { session, after } => {
            let s = c.find_session(&host, &session).await?;
            c.subscribe(&s.id, after).await?;
            stream(&mut c, &s.id, true, cli.json).await?;
        }
        Cmd::Abort { session } => {
            let s = c.find_session(&host, &session).await?;
            c.call(
                &host,
                &AppRequest::Rpc {
                    session_id: s.id,
                    command: json!({"type": "abort"}),
                },
            )
            .await?;
        }
        Cmd::Stop { session } => {
            let s = c.find_session(&host, &session).await?;
            c.call(&host, &AppRequest::StopSession { session_id: s.id })
                .await?;
        }
        Cmd::Close { session, action } => {
            let s = c.find_session(&host, &session).await?;
            let action = match action {
                Close::Keep => CloseAction::Keep,
                Close::Remove => CloseAction::RemoveIfClean,
                Close::Discard => CloseAction::Discard,
            };
            print_json(
                &c.call(
                    &host,
                    &AppRequest::CloseSession {
                        session_id: s.id,
                        action: Some(action),
                    },
                )
                .await?,
            );
        }
        Cmd::Prs { project } => {
            let pid = c.project_id(&host, &project).await?;
            let prs: Vec<pi_protocol::app::PullRequestInfo> = c
                .call_as(&host, &AppRequest::ListPullRequests { project_id: pid })
                .await?;
            for p in prs {
                println!(
                    "#{:<5} {:<50} {} ({})",
                    p.number, p.title, p.author, p.branch
                );
            }
        }
        Cmd::Diff { session } => {
            let s = c.find_session(&host, &session).await?;
            let d: pi_protocol::app::SessionDiff = c
                .call_as(&host, &AppRequest::GetDiff { session_id: s.id })
                .await?;
            eprintln!(
                "{} -> {}: {} files, +{} -{}{}{}",
                d.branch,
                d.base,
                d.files,
                d.additions,
                d.deletions,
                if d.dirty { ", uncommitted changes" } else { "" },
                if d.truncated { ", cut at 2 MB" } else { "" }
            );
            print!("{}", d.patch);
        }
        Cmd::Finish {
            session,
            action,
            message,
        } => {
            let s = c.find_session(&host, &session).await?;
            let action = match action {
                Finish::Merge => pi_protocol::app::FinishAction::Merge,
                Finish::Push => pi_protocol::app::FinishAction::Push,
                Finish::Discard => pi_protocol::app::FinishAction::Discard,
            };
            let r: pi_protocol::app::FinishResult = c
                .call_as(
                    &host,
                    &AppRequest::FinishSession {
                        session_id: s.id,
                        action,
                        message,
                    },
                )
                .await?;
            println!("{}", r.summary);
            if let Some(u) = r.url {
                println!("open a pull request: {u}");
            }
        }
        Cmd::Rpc { session, command } => {
            let s = c.find_session(&host, &session).await?;
            let command: Value = serde_json::from_str(&command).context("command must be JSON")?;
            print_json(
                &c.call(
                    &host,
                    &AppRequest::Rpc {
                        session_id: s.id,
                        command,
                    },
                )
                .await?,
            );
        }
    }
    Ok(())
}
