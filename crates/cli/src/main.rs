//! `pdctl`: talk to pi --rc hosts through a relay from the command line.
//!
//! ```text
//! pdctl hosts
//! pdctl projects
//! pdctl sessions api
//! pdctl start api "add a test for the parser"
//! pdctl send 3f2a "now run it"
//! pdctl attach 3f2a --after 0
//! ```

mod render;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand, ValueEnum};
use futures_util::{SinkExt, StreamExt};
use pi_protocol::app::{
    AppRequest, AppResult, BaseChoice, CloseAction, HostStatus, ProjectInfo, SessionSummary,
};
use pi_protocol::{Frame, Hello, HostInfo, PROTOCOL_VERSION, Payload, Request, Role};
use serde_json::{Value, json};
use std::collections::VecDeque;
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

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
    /// Print raw frames as JSON lines instead of rendering them.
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
enum Close {
    Keep,
    Remove,
    Discard,
}

#[derive(Subcommand)]
enum Cmd {
    /// List hosts the relay knows.
    Hosts,
    /// Show a host's status.
    Status,
    /// List a host's projects.
    Projects,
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
    },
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
    /// Send any pi RPC command, given as JSON.
    Rpc { session: String, command: String },
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Conn {
    ws: Ws,
    backlog: VecDeque<Frame>,
    hosts: Vec<HostInfo>,
    next_id: u64,
}

impl Conn {
    async fn open(url: &str, token: Option<String>) -> Result<Self> {
        let (ws, _) = connect_async(url)
            .await
            .with_context(|| format!("connecting to {url}"))?;
        let mut c = Conn {
            ws,
            backlog: VecDeque::new(),
            hosts: vec![],
            next_id: 1,
        };
        c.send(&Frame::Hello(Hello {
            role: Role::Client,
            device_id: format!("cli-{}", uuid::Uuid::new_v4()),
            name: Some("pdctl".into()),
            protocol: PROTOCOL_VERSION,
            token,
        }))
        .await?;
        match c.read().await? {
            Frame::Welcome(_) => {}
            Frame::Error { message, .. } => bail!("relay: {message}"),
            f => bail!("unexpected first frame: {f:?}"),
        }
        // The host list follows the welcome.
        loop {
            match c.read().await? {
                Frame::HostList { hosts } => {
                    c.hosts = hosts;
                    break;
                }
                f => c.backlog.push_back(f),
            }
        }
        Ok(c)
    }

    async fn send(&mut self, f: &Frame) -> Result<()> {
        self.ws.send(Message::Text(f.to_json().into())).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Frame> {
        loop {
            match self.ws.next().await {
                Some(Ok(Message::Text(t))) => return Ok(Frame::from_json(&t)?),
                Some(Ok(Message::Close(_))) | None => bail!("relay closed the connection"),
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(e.into()),
            }
        }
    }

    async fn next(&mut self) -> Result<Frame> {
        if let Some(f) = self.backlog.pop_front() {
            return Ok(f);
        }
        let f = self.read().await?;
        if let Frame::HostList { hosts } = &f {
            self.hosts = hosts.clone();
        }
        Ok(f)
    }

    fn pick_host(&self, want: Option<&str>) -> Result<String> {
        if let Some(w) = want {
            return self
                .hosts
                .iter()
                .find(|h| h.host_id == w || h.name.as_deref() == Some(w))
                .map(|h| h.host_id.clone())
                .ok_or_else(|| anyhow!("no host {w}"));
        }
        let online: Vec<_> = self.hosts.iter().filter(|h| h.online).collect();
        match online.as_slice() {
            [one] => Ok(one.host_id.clone()),
            [] => bail!("no host is online; run pi --rc on a machine first"),
            _ => bail!("several hosts are online; pick one with --host"),
        }
    }

    /// Send an app request to a host and wait for its result.
    async fn call(&mut self, host: &str, req: &AppRequest) -> Result<Value> {
        let req_id = format!("r{}", self.next_id);
        self.next_id += 1;
        self.send(&Frame::Request(Request {
            host_id: host.into(),
            req_id: req_id.clone(),
            from: None,
            body: Payload::plain(serde_json::to_value(req)?),
        }))
        .await?;
        loop {
            match self.read().await? {
                Frame::Response(r) if r.req_id == req_id => {
                    if !r.body.is_plain() {
                        bail!("sealed responses arrive in M1");
                    }
                    let res: AppResult = serde_json::from_value(r.body.data)?;
                    return if res.ok {
                        Ok(res.data.unwrap_or(Value::Null))
                    } else {
                        Err(anyhow!(
                            res.error.unwrap_or_else(|| "request failed".into())
                        ))
                    };
                }
                Frame::Error {
                    req_id: Some(id),
                    message,
                    ..
                } if id == req_id => bail!("{message}"),
                Frame::HostList { hosts } => self.hosts = hosts,
                f => self.backlog.push_back(f),
            }
        }
    }

    async fn project_id(&mut self, host: &str, want: &str) -> Result<String> {
        let projects: Vec<ProjectInfo> =
            serde_json::from_value(self.call(host, &AppRequest::ListProjects).await?)?;
        projects
            .iter()
            .find(|p| p.id == want || p.name == want)
            .map(|p| p.id.clone())
            .ok_or_else(|| anyhow!("no project {want}"))
    }

    /// Resolve a session by id or unique id prefix across all projects.
    async fn session(&mut self, host: &str, want: &str) -> Result<SessionSummary> {
        let projects: Vec<ProjectInfo> =
            serde_json::from_value(self.call(host, &AppRequest::ListProjects).await?)?;
        let mut found = vec![];
        for p in projects {
            let list: Vec<SessionSummary> = serde_json::from_value(
                self.call(host, &AppRequest::ListSessions { project_id: p.id })
                    .await?,
            )?;
            found.extend(list.into_iter().filter(|s| s.id.starts_with(want)));
        }
        match found.len() {
            1 => Ok(found.remove(0)),
            0 => bail!("no session {want}"),
            n => bail!("{n} sessions start with {want}; give more of the id"),
        }
    }

    /// Subscribe and print until `settled` (or forever when `follow`).
    async fn stream(
        &mut self,
        session_id: &str,
        after: u64,
        follow: bool,
        json: bool,
    ) -> Result<()> {
        self.send(&Frame::Subscribe {
            session_id: session_id.into(),
            after_seq: after,
        })
        .await?;
        let mut r = render::Renderer::new(json);
        let mut replayed = false;
        let mut last_settled = false;
        loop {
            match self.next().await? {
                Frame::Event(ev) if ev.session_id == session_id => {
                    last_settled = r.event(&ev);
                    if last_settled && replayed && !follow {
                        return Ok(());
                    }
                }
                Frame::Replayed { session_id: s, .. } if s == session_id => {
                    replayed = true;
                    if last_settled && !follow {
                        return Ok(());
                    }
                }
                Frame::Error { message, .. } => bail!("relay: {message}"),
                _ => {}
            }
        }
    }

    /// Subscribe from the current head and wait until replay is done, so a
    /// command sent afterwards is streamed from its first event.
    async fn subscribe_at_head(&mut self, session_id: &str, head: u64) -> Result<()> {
        self.send(&Frame::Subscribe {
            session_id: session_id.into(),
            after_seq: head,
        })
        .await?;
        loop {
            match self.read().await? {
                Frame::Replayed { session_id: s, .. } if s == session_id => return Ok(()),
                f => self.backlog.push_back(f),
            }
        }
    }
}

fn print_json(v: &Value) {
    println!("{}", serde_json::to_string_pretty(v).unwrap());
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut c = Conn::open(&cli.relay, cli.token.clone()).await?;

    if let Cmd::Hosts = cli.cmd {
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
    let host = c.pick_host(cli.host.as_deref())?;

    match cli.cmd {
        Cmd::Hosts => unreachable!(),
        Cmd::Status => {
            let s: HostStatus = serde_json::from_value(c.call(&host, &AppRequest::Status).await?)?;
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
                    "{}  {:<8} {:<28} {}",
                    s.id,
                    format!("{:?}", s.state).to_lowercase(),
                    s.branch.as_deref().or(s.name.as_deref()).unwrap_or("-"),
                    s.first_message.as_deref().unwrap_or("").replace('\n', " ")
                );
            }
        }
        Cmd::Start {
            project,
            prompt,
            name,
            base,
            model,
            detach,
        } => {
            let pid = c.project_id(&host, &project).await?;
            let req = AppRequest::StartSession {
                project_id: pid,
                name,
                prompt: prompt.clone(),
                base: match base {
                    Base::Default => BaseChoice::Default,
                    Base::Head => BaseChoice::Head,
                },
                model,
            };
            let s: SessionSummary = serde_json::from_value(c.call(&host, &req).await?)?;
            eprintln!(
                "session {}{}",
                s.id,
                s.branch
                    .as_deref()
                    .map(|b| format!(" on {b}"))
                    .unwrap_or_default()
            );
            if !detach && prompt.is_some() {
                c.stream(&s.id, 0, false, cli.json).await?;
            }
        }
        Cmd::Send {
            session,
            prompt,
            steer,
        } => {
            let s = c.session(&host, &session).await?;
            c.subscribe_at_head(&s.id, s.head_seq).await?;
            let command = if steer {
                json!({"type": "steer", "message": prompt})
            } else {
                json!({"type": "prompt", "message": prompt, "streamingBehavior": "followUp"})
            };
            c.call(
                &host,
                &AppRequest::Rpc {
                    session_id: s.id.clone(),
                    command,
                },
            )
            .await?;
            // Already subscribed: keep reading from the backlog and socket.
            let mut r = render::Renderer::new(cli.json);
            loop {
                match c.next().await? {
                    Frame::Event(ev) if ev.session_id == s.id => {
                        if r.event(&ev) {
                            break;
                        }
                    }
                    Frame::Error { message, .. } => bail!("relay: {message}"),
                    _ => {}
                }
            }
        }
        Cmd::Attach { session, after } => {
            let s = c.session(&host, &session).await?;
            c.stream(&s.id, after, true, cli.json).await?;
        }
        Cmd::Abort { session } => {
            let s = c.session(&host, &session).await?;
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
            let s = c.session(&host, &session).await?;
            c.call(&host, &AppRequest::StopSession { session_id: s.id })
                .await?;
        }
        Cmd::Close { session, action } => {
            let s = c.session(&host, &session).await?;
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
                        action,
                    },
                )
                .await?,
            );
        }
        Cmd::Rpc { session, command } => {
            let s = c.session(&host, &session).await?;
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
