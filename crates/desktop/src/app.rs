//! The main window: hosts and projects on the left, a project's sessions in
//! the middle, the selected session's transcript and composer on the right.
//! There are no free-floating chats: every session belongs to a project.

use crate::config::{self, Settings};
use crate::transcript::{Change, Item, ToolStatus, Transcript};
use gpui_kit::assets::IconName;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{Diff, DiffFile, DiffParseOptions, DiffState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pi_client::Identity;
use pi_client::live::{self, ConnState, Handle, Update};
use pi_protocol::HostInfo;
use pi_protocol::app::{
    AppRequest, BaseChoice, CommandInfo, CommandList, FinishAction, FinishResult, HostUpdate,
    ProjectInfo, SessionDiff, SessionState, SessionSummary,
};
use serde_json::json;
use std::collections::{HashMap, HashSet};

pub struct AppView {
    runtime: tokio::runtime::Handle,
    settings: Settings,
    client: Option<Handle>,
    conn: ConnState,
    paired: bool,
    hosts: Vec<HostInfo>,
    host: Option<String>,
    projects: HashMap<String, Vec<ProjectInfo>>,
    project: Option<String>,
    sessions: HashMap<String, Vec<SessionSummary>>,
    /// Selected session; `None` with a project selected means a new session.
    session: Option<String>,
    transcripts: HashMap<String, Transcript>,
    scroller: Entity<MessageScrollerState>,
    relay_input: Entity<InputState>,
    token_input: Entity<InputState>,
    code_input: Entity<InputState>,
    prompt: Entity<TextareaState>,
    /// A message for the user: (is_error, text).
    notice: Option<(bool, SharedString)>,
    pairing: bool,
    pairing_open: bool,
    starting: bool,
    _subscriptions: Vec<Subscription>,
    _pump: Option<Task<()>>,
    /// A start that waits for the user's trust answer: (prompt, question).
    pending_trust: Option<(String, String)>,
    /// Sessions that finished while not shown.
    unread: HashSet<String>,
    /// Patches of edit tool cards, by `session:call`.
    tool_diffs: HashMap<String, Entity<DiffState>>,
    /// Model and thinking level of running sessions.
    session_model: HashMap<String, (String, String)>,
    /// `provider/id` of every model the host offers.
    models: Vec<String>,
    /// Inputs for extension prompts that want text, by prompt id.
    prompt_inputs: HashMap<String, Entity<InputState>>,
    finishing: bool,
    /// Prompt ids whose text input is created on the next render.
    pending_inputs: Vec<String>,
    /// Slash commands for the selected project and session.
    commands: Option<CommandList>,
}

fn state_label(s: SessionState) -> &'static str {
    match s {
        SessionState::Starting => "starting",
        SessionState::Idle => "idle",
        SessionState::Running => "running",
        SessionState::Stopped => "stopped",
        SessionState::Crashed => "crashed",
    }
}

impl AppView {
    pub fn new(
        runtime: tokio::runtime::Handle,
        mut links: tokio::sync::mpsc::UnboundedReceiver<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = Settings::load();
        let relay_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("wss://relay.example.com/ws")
                .default_value(if settings.relay.is_empty() {
                    "ws://127.0.0.1:8787/ws".to_string()
                } else {
                    settings.relay.clone()
                })
        });
        let token_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Relay token, if it has one")
                .default_value(settings.token.clone().unwrap_or_default())
        });
        let code_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("XXXX-XXXX-XXXX-XXXX"));
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 10)
                .submit_on_enter(true)
                .placeholder("Message pi…")
        });
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));

        let mut subs = vec![cx.observe(&scroller, |_, _, cx| cx.notify())];
        subs.push(
            cx.subscribe_in(&prompt, window, |this, _, event, window, cx| {
                match event {
                    InputEvent::PressEnter { shift: false, .. } => this.send(false, window, cx),
                    // The command menu follows what's typed.
                    InputEvent::Change => {
                        if this.commands.is_none() && this.prompt.read(cx).value().starts_with('/')
                        {
                            this.load_commands(cx);
                        }
                        cx.notify();
                    }
                    _ => {}
                }
            }),
        );
        subs.push(
            cx.subscribe_in(&code_input, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.pair(window, cx);
                }
            }),
        );

        let paired = Identity::load_or_create(config::identity_path(), &device_name())
            .map(|i| !i.hosts().is_empty())
            .unwrap_or(false);
        let mut view = Self {
            runtime,
            settings,
            client: None,
            conn: ConnState::Offline("not connected".into()),
            paired,
            hosts: vec![],
            host: None,
            projects: HashMap::new(),
            project: None,
            sessions: HashMap::new(),
            session: None,
            transcripts: HashMap::new(),
            scroller,
            relay_input,
            token_input,
            code_input,
            prompt,
            notice: None,
            pairing: false,
            pairing_open: false,
            starting: false,
            pending_trust: None,
            unread: HashSet::new(),
            tool_diffs: HashMap::new(),
            session_model: HashMap::new(),
            models: vec![],
            prompt_inputs: HashMap::new(),
            commands: None,
            finishing: false,
            pending_inputs: vec![],
            _subscriptions: subs,
            _pump: None,
        };
        if !view.settings.relay.is_empty() {
            view.connect(cx);
        }
        // pidesktop:// links, from the command line or the OS.
        cx.spawn_in(window, async move |this, cx| {
            while let Some(url) = links.recv().await {
                let Some(link) = crate::links::parse(&url) else {
                    continue;
                };
                if this
                    .update_in(cx, |v, window, cx| v.apply_link(link, window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        view
    }

    fn apply_link(
        &mut self,
        link: crate::links::DeepLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::links::DeepLink;
        match link {
            DeepLink::Pair { relay, code } => {
                self.relay_input
                    .update(cx, |s, cx| s.set_value(relay, window, cx));
                self.code_input
                    .update(cx, |s, cx| s.set_value(code, window, cx));
                self.pairing_open = true;
                self.pair(window, cx);
            }
            DeepLink::Auth { relay, token } => {
                self.relay_input
                    .update(cx, |s, cx| s.set_value(relay, window, cx));
                self.token_input
                    .update(cx, |s, cx| s.set_value(token, window, cx));
                self.pairing_open = true;
                self.notice = Some((
                    false,
                    "Signed in. Now enter the pairing code from pi --rc.".into(),
                ));
                self.save_settings_and_connect(cx);
            }
        }
        cx.notify();
    }

    // ---- connection ---------------------------------------------------------

    fn connect(&mut self, cx: &mut Context<Self>) {
        let identity = match Identity::load_or_create(config::identity_path(), &device_name()) {
            Ok(i) => i,
            Err(e) => {
                self.notice = Some((
                    true,
                    format!("Can't read this device's identity: {e}").into(),
                ));
                return;
            }
        };
        let (handle, mut updates) = live::spawn(
            &self.runtime,
            live::Config {
                relay: self.settings.relay.clone(),
                token: self.settings.token.clone(),
            },
            identity,
        );
        self.client = Some(handle);
        self._pump = Some(cx.spawn(async move |this, cx| {
            while let Some(u) = updates.recv().await {
                if this.update(cx, |view, cx| view.on_update(u, cx)).is_err() {
                    return;
                }
            }
            // The connection task ended on its own, so it crashed. Forget it:
            // the next attempt starts a new one.
            let _ = this.update(cx, |view, cx| {
                view.client = None;
                view.conn = ConnState::Offline("the connection stopped unexpectedly".into());
                cx.notify();
            });
        }));
    }

    fn on_update(&mut self, u: Update, cx: &mut Context<Self>) {
        match u {
            Update::Connection(state) => {
                if state == ConnState::Connected {
                    // Reload what we show; events resume through subscriptions.
                    if let Some(h) = self.host.clone() {
                        self.load_projects(&h, cx);
                    }
                    if let Some(p) = self.project.clone() {
                        self.load_sessions(&p, cx);
                    }
                }
                self.conn = state;
            }
            Update::Hosts(hosts) => {
                self.hosts = hosts;
                if !self.hosts.is_empty() {
                    self.paired = true;
                }
                let keep = self
                    .host
                    .as_ref()
                    .is_some_and(|h| self.hosts.iter().any(|x| &x.host_id == h));
                if !keep {
                    self.host = self
                        .hosts
                        .iter()
                        .find(|h| h.online)
                        .or(self.hosts.first())
                        .map(|h| h.host_id.clone());
                    if let Some(h) = self.host.clone() {
                        self.load_projects(&h, cx);
                    }
                }
            }
            Update::HostUpdate { host_id, update } => match update {
                HostUpdate::Projects { projects } => {
                    self.projects.insert(host_id, projects);
                }
                HostUpdate::Session { session } => {
                    let list = self.sessions.entry(session.project_id.clone()).or_default();
                    let changed_state = match list.iter_mut().find(|s| s.id == session.id) {
                        Some(s) => {
                            let changed = s.state != session.state;
                            *s = session;
                            changed
                        }
                        None => {
                            list.insert(0, session);
                            true
                        }
                    };
                    // Running counts on the project list follow session states.
                    if changed_state {
                        self.load_projects(&host_id, cx);
                    }
                }
            },
            Update::Event { event, .. } => {
                let t = self
                    .transcripts
                    .entry(event.session_id.clone())
                    .or_default();
                let before = t.items.len();
                let was_running = t.running;
                let change = t.apply(event.seq, &event.record);
                let after = t.items.len();
                let settled = was_running && !t.running;
                // Retained state for things rows show: patches and text answers.
                let touched = match change {
                    Change::Appended => before..after,
                    Change::Updated(i) => i..i + 1,
                    Change::None => 0..0,
                };
                for i in touched {
                    let item = self.transcripts[&event.session_id].items[i].clone();
                    match item {
                        Item::Tool {
                            call_id,
                            patch: Some(patch),
                            ..
                        } => {
                            let key = format!("{}:{call_id}", event.session_id);
                            if !self.tool_diffs.contains_key(&key)
                                && let Ok(files) = DiffFile::parse_with(
                                    &patch,
                                    DiffParseOptions::new().truncated_hunks(true),
                                )
                            {
                                let state = cx.new(|cx| DiffState::new(files, cx));
                                self.tool_diffs.insert(key, state);
                            }
                        }
                        Item::Prompt { id, method, .. }
                            if method == "input" || method == "editor" =>
                        {
                            self.pending_inputs.push(id);
                        }
                        _ => {}
                    }
                }
                let shown = self.session.as_deref() == Some(event.session_id.as_str());
                if settled && !shown {
                    self.unread.insert(event.session_id.clone());
                    notify_settled(&self.session_title_by_id(&event.session_id));
                }
                if shown {
                    self.scroller.update(cx, |s, cx| match change {
                        Change::Appended => {
                            let _ = s.append(after - before, cx);
                        }
                        Change::Updated(i) => {
                            let _ = s.remeasure_items(i..i + 1, cx);
                        }
                        Change::None => {}
                    });
                }
            }
            Update::Replayed { .. } => {}
            Update::Error(e) => self.notice = Some((true, e.into())),
        }
        cx.notify();
    }

    fn call<T: serde::de::DeserializeOwned + 'static>(
        &mut self,
        host: &str,
        req: AppRequest,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, anyhow::Result<T>, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let host = host.to_string();
        cx.spawn(async move |this, cx| {
            let result = client.call_as::<T>(&host, req).await;
            let _ = this.update(cx, |view, cx| {
                done(view, result, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn load_projects(&mut self, host: &str, cx: &mut Context<Self>) {
        let h = host.to_string();
        self.call(
            host,
            AppRequest::ListProjects,
            cx,
            move |view, r: anyhow::Result<Vec<ProjectInfo>>, cx| match r {
                Ok(list) => {
                    if view.project.is_none()
                        && let Some(first) = list.first()
                    {
                        let id = first.id.clone();
                        view.project = Some(id.clone());
                        view.load_sessions(&id, cx);
                    }
                    view.projects.insert(h, list);
                }
                Err(e) => view.notice = Some((true, format!("Couldn't list projects: {e}").into())),
            },
        );
    }

    fn load_sessions(&mut self, project: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let p = project.to_string();
        self.call(
            &host,
            AppRequest::ListSessions {
                project_id: project.into(),
            },
            cx,
            move |view, r: anyhow::Result<Vec<SessionSummary>>, _| match r {
                Ok(list) => {
                    view.sessions.insert(p, list);
                }
                Err(e) => view.notice = Some((true, format!("Couldn't list sessions: {e}").into())),
            },
        );
    }

    // ---- actions --------------------------------------------------------------

    fn save_settings_and_connect(&mut self, cx: &mut Context<Self>) {
        let relay = self.relay_input.read(cx).value().trim().to_string();
        let token = self.token_input.read(cx).value().trim().to_string();
        if relay.is_empty() {
            self.notice = Some((true, "Enter the relay's address first.".into()));
            return;
        }
        let changed = relay != self.settings.relay
            || (if token.is_empty() {
                None
            } else {
                Some(token.clone())
            }) != self.settings.token;
        self.settings.relay = relay;
        self.settings.token = if token.is_empty() { None } else { Some(token) };
        if let Err(e) = self.settings.save() {
            self.notice = Some((true, format!("Couldn't save settings: {e}").into()));
        }
        if changed || self.client.is_none() {
            self.connect(cx);
        }
    }

    fn pair(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.save_settings_and_connect(cx);
        let code = self.code_input.read(cx).value().trim().to_string();
        let Some(client) = self.client.clone() else {
            return;
        };
        if code.is_empty() {
            self.notice = Some((
                true,
                "Enter the code shown on the host's pi --rc screen.".into(),
            ));
            return;
        }
        self.pairing = true;
        self.notice = None;
        cx.spawn(async move |this, cx| {
            // The connection may still be coming up.
            let mut result = client.pair(&code).await;
            for _ in 0..10 {
                match &result {
                    Err(e)
                        if !e.to_string().contains("token")
                            && (e.to_string().contains("offline")
                                || e.to_string().contains("connection lost")) =>
                    {
                        cx.background_executor()
                            .timer(std::time::Duration::from_millis(500))
                            .await;
                        result = client.pair(&code).await;
                    }
                    _ => break,
                }
            }
            let _ = this.update(cx, |view, cx| {
                view.pairing = false;
                match result {
                    Ok(host) => {
                        view.paired = true;
                        view.pairing_open = false;
                        view.notice = Some((
                            false,
                            "Paired. Your projects will appear in a moment.".into(),
                        ));
                        view.host = Some(host.clone());
                        view.project = None;
                        view.load_projects(&host, cx);
                    }
                    Err(e) => view.notice = Some((true, format!("Pairing failed: {e}").into())),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select_project(&mut self, id: String, cx: &mut Context<Self>) {
        self.project = Some(id.clone());
        self.session = None;
        self.commands = None;
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
        self.load_sessions(&id, cx);
        cx.notify();
    }

    /// Built-ins plus the session's extension, template and skill commands.
    fn load_commands(&mut self, cx: &mut Context<Self>) {
        let (Some(host), Some(project)) = (self.host.clone(), self.project.clone()) else {
            return;
        };
        let req = AppRequest::ListCommands {
            project_id: project,
            session_id: self.session.clone(),
        };
        self.call(&host, req, cx, |view, r: anyhow::Result<CommandList>, _| {
            if let Ok(list) = r {
                view.commands = Some(list);
            }
        });
    }

    /// Commands matching what's typed after `/`, before any space.
    fn command_matches(&self, cx: &App) -> Vec<CommandInfo> {
        let text = self.prompt.read(cx).value();
        let Some(q) = text.strip_prefix('/') else {
            return vec![];
        };
        if q.contains(char::is_whitespace) {
            return vec![];
        }
        let Some(list) = &self.commands else {
            return vec![];
        };
        let q = q.to_lowercase();
        let mut out: Vec<CommandInfo> = list
            .commands
            .iter()
            .chain(list.builtins.iter())
            .filter(|c| c.name.to_lowercase().starts_with(&q))
            .cloned()
            .collect();
        if out.len() < 8 {
            let more: Vec<CommandInfo> = list
                .commands
                .iter()
                .chain(list.builtins.iter())
                .filter(|c| {
                    !c.name.to_lowercase().starts_with(&q) && c.name.to_lowercase().contains(&q)
                })
                .cloned()
                .collect();
            out.extend(more);
        }
        out.truncate(8);
        out
    }

    /// What a command's response asks this device to do.
    fn apply_command_result(&mut self, data: &serde_json::Value, cx: &mut Context<Self>) {
        if let Some(text) = data["copy"].as_str() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
            self.notice = Some((false, "Copied the last reply to the clipboard.".into()));
        }
        if let (Some(name), Some(b64)) = (
            data["download"]["name"].as_str(),
            data["download"]["base64"].as_str(),
        ) {
            self.notice = Some(match save_download(name, b64) {
                Ok(path) => (false, format!("Saved {}", path.display()).into()),
                Err(e) => (true, format!("Couldn't save {name}: {e}").into()),
            });
        }
        if let Some(id) = data["switch_to"].as_str() {
            let id = id.to_string();
            if let Some(p) = self.project.clone() {
                self.load_sessions(&p, cx);
            }
            self.select_session(id, cx);
        }
    }

    fn select_session(&mut self, id: String, cx: &mut Context<Self>) {
        if let Some(old) = self.session.take()
            && let Some(c) = &self.client
            && old != id
        {
            c.unsubscribe(&old);
        }
        let t = self.transcripts.entry(id.clone()).or_default();
        let (count, after) = (t.items.len(), t.last_seq);
        self.scroller.update(cx, |s, cx| s.reset(count, cx));
        if let Some(c) = &self.client {
            c.subscribe(&id, after);
        }
        self.unread.remove(&id);
        self.session = Some(id.clone());
        self.load_model(&id, cx);
        self.commands = None;
        self.load_commands(cx);
        cx.notify();
    }

    /// A session's title: its name, its first message, or the first prompt
    /// seen in its transcript.
    fn session_title(&self, s: &SessionSummary) -> String {
        s.name
            .clone()
            .or_else(|| s.first_message.clone())
            .or_else(|| {
                self.transcripts.get(&s.id).and_then(|t| {
                    t.items.iter().find_map(|i| match i {
                        Item::User { text } => Some(text.clone()),
                        _ => None,
                    })
                })
            })
            .unwrap_or_else(|| format!("Session {}", &s.id[..8.min(s.id.len())]))
            .replace('\n', " ")
    }

    fn current_session(&self) -> Option<&SessionSummary> {
        let p = self.project.as_ref()?;
        let s = self.session.as_ref()?;
        self.sessions.get(p)?.iter().find(|x| &x.id == s)
    }

    fn send(&mut self, steer: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.prompt.read(cx).value().trim().to_string();
        if text.is_empty() {
            return;
        }
        let (Some(host), Some(project)) = (self.host.clone(), self.project.clone()) else {
            return;
        };
        self.prompt.update(cx, |s, cx| s.set_value("", window, cx));
        self.notice = None;
        match self.session.clone() {
            Some(sid) => {
                let running = self.transcripts.get(&sid).is_some_and(|t| t.running);
                let command = if steer && running {
                    json!({"type": "steer", "message": text})
                } else {
                    json!({"type": "prompt", "message": text, "streamingBehavior": "followUp"})
                };
                self.call(
                    &host,
                    AppRequest::Rpc {
                        session_id: sid,
                        command,
                    },
                    cx,
                    |view, r: anyhow::Result<serde_json::Value>, cx| match r {
                        Ok(data) => view.apply_command_result(&data, cx),
                        Err(e) => view.notice = Some((true, format!("Couldn't send: {e}").into())),
                    },
                );
            }
            None => self.start_session(project, text, None, cx),
        }
        cx.notify();
    }

    fn start_session(
        &mut self,
        project: String,
        text: String,
        trust: Option<bool>,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        self.starting = true;
        self.pending_trust = None;
        let req = AppRequest::StartSession {
            project_id: project.clone(),
            name: None,
            prompt: Some(text.clone()),
            base: Some(BaseChoice::Default),
            model: None,
            trust,
            pull_request: None,
        };
        self.call(
            &host,
            req,
            cx,
            move |view, r: anyhow::Result<SessionSummary>, cx| {
                view.starting = false;
                match r {
                    Ok(s) => {
                        let id = s.id.clone();
                        let list = view.sessions.entry(project).or_default();
                        if !list.iter().any(|x| x.id == id) {
                            list.insert(0, s);
                        }
                        view.select_session(id, cx);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if let Some(q) = msg.strip_prefix("needs_trust: ") {
                            view.pending_trust = Some((text, q.to_string()));
                        } else {
                            view.notice =
                                Some((true, format!("Couldn't start the session: {msg}").into()));
                        }
                    }
                }
            },
        );
    }

    fn session_title_by_id(&self, id: &str) -> String {
        self.sessions
            .values()
            .flatten()
            .find(|s| s.id == id)
            .map(|s| self.session_title(s))
            .unwrap_or_else(|| "A session".into())
    }

    /// Model and thinking level of a session whose pi is running, and the
    /// models it can switch to. Stopped sessions are left alone, since asking
    /// would start pi.
    fn load_model(&mut self, sid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let alive = self.current_session().is_some_and(|s| {
            matches!(
                s.state,
                SessionState::Idle | SessionState::Running | SessionState::Starting
            )
        });
        if !alive {
            return;
        }
        let id = sid.to_string();
        self.call(
            &host,
            AppRequest::Rpc {
                session_id: sid.into(),
                command: json!({"type": "get_state"}),
            },
            cx,
            move |view, r: anyhow::Result<serde_json::Value>, _| {
                if let Ok(state) = r {
                    let model = state["model"]["provider"]
                        .as_str()
                        .zip(state["model"]["id"].as_str())
                        .map(|(p, i)| format!("{p}/{i}"))
                        .unwrap_or_default();
                    let thinking = state["thinkingLevel"].as_str().unwrap_or("").to_string();
                    view.session_model.insert(id, (model, thinking));
                }
            },
        );
        if self.models.is_empty() {
            self.call(
                &host,
                AppRequest::Rpc {
                    session_id: sid.into(),
                    command: json!({"type": "get_available_models"}),
                },
                cx,
                |view, r: anyhow::Result<serde_json::Value>, _| {
                    if let Ok(v) = r {
                        let list = v.get("models").unwrap_or(&v);
                        view.models = list
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|m| {
                                Some(format!("{}/{}", m["provider"].as_str()?, m["id"].as_str()?))
                            })
                            .collect();
                    }
                },
            );
        }
    }

    fn set_model(&mut self, model: String, cx: &mut Context<Self>) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
            return;
        };
        let Some((provider, id)) = model.split_once('/') else {
            return;
        };
        let command = json!({"type": "set_model", "provider": provider, "modelId": id});
        self.call(
            &host,
            AppRequest::Rpc {
                session_id: sid.clone(),
                command,
            },
            cx,
            move |view, r: anyhow::Result<serde_json::Value>, _| match r {
                Ok(_) => view.session_model.entry(sid).or_default().0 = model,
                Err(e) => {
                    view.notice = Some((true, format!("Couldn't switch the model: {e}").into()))
                }
            },
        );
    }

    fn set_thinking(&mut self, level: &'static str, cx: &mut Context<Self>) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
            return;
        };
        let command = json!({"type": "set_thinking_level", "level": level});
        self.call(
            &host,
            AppRequest::Rpc {
                session_id: sid.clone(),
                command,
            },
            cx,
            move |view, r: anyhow::Result<serde_json::Value>, _| match r {
                Ok(_) => view.session_model.entry(sid).or_default().1 = level.to_string(),
                Err(e) => {
                    view.notice = Some((true, format!("Couldn't change thinking: {e}").into()))
                }
            },
        );
    }

    /// Answer an extension's question in the selected session.
    fn answer_prompt(
        &mut self,
        prompt_id: String,
        mut response: serde_json::Value,
        shown: String,
        cx: &mut Context<Self>,
    ) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
            return;
        };
        if let Some(t) = self.transcripts.get_mut(&sid)
            && let Some(i) = t.answer(&prompt_id, shown)
        {
            self.scroller.update(cx, |s, cx| {
                let _ = s.remeasure_items(i..i + 1, cx);
            });
        }
        response["id"] = json!(prompt_id);
        self.call(
            &host,
            AppRequest::UiResponse {
                session_id: sid,
                response,
            },
            cx,
            |view, r: anyhow::Result<serde_json::Value>, _| {
                if let Err(e) = r {
                    view.notice = Some((true, format!("Couldn't answer: {e}").into()));
                }
            },
        );
        cx.notify();
    }

    /// Fetch the session's branch diff and show it with the finish actions.
    fn open_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        let view = cx.entity().downgrade();
        cx.spawn_in(window, async move |_, cx| {
            let result = client
                .call_as::<SessionDiff>(
                    &host,
                    AppRequest::GetDiff {
                        session_id: sid.clone(),
                    },
                )
                .await;
            let _ = cx.update(|window, cx| {
                let Some(view) = view.upgrade() else { return };
                match result {
                    Err(e) => view.update(cx, |v, cx| {
                        v.notice = Some((true, format!("Couldn't load the changes: {e}").into()));
                        cx.notify();
                    }),
                    Ok(diff) => {
                        let files = DiffFile::parse_with(
                            &diff.patch,
                            DiffParseOptions::new().truncated_hunks(true),
                        )
                        .unwrap_or_default();
                        let state = cx.new(|cx| DiffState::new(files, cx));
                        open_changes_sheet(view, sid, diff, state, window, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn finish(
        &mut self,
        sid: String,
        action: FinishAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(host) = self.host.clone() else {
            return;
        };
        self.finishing = true;
        window.close_sheet(cx);
        self.call(
            &host,
            AppRequest::FinishSession {
                session_id: sid.clone(),
                action,
                message: None,
            },
            cx,
            move |view, r: anyhow::Result<FinishResult>, cx| {
                view.finishing = false;
                match r {
                    Ok(res) => {
                        let text = match &res.url {
                            Some(u) => format!("{} Open a pull request: {u}", res.summary),
                            None => res.summary.clone(),
                        };
                        view.notice = Some((false, text.into()));
                        if matches!(action, FinishAction::Merge | FinishAction::Discard) {
                            for list in view.sessions.values_mut() {
                                list.retain(|s| s.id != sid);
                            }
                            if view.session.as_deref() == Some(sid.as_str()) {
                                view.session = None;
                                view.scroller.update(cx, |s, cx| s.reset(0, cx));
                            }
                        }
                    }
                    Err(e) => view.notice = Some((true, format!("Couldn't finish: {e}").into())),
                }
            },
        );
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
            return;
        };
        self.call(
            &host,
            AppRequest::Rpc {
                session_id: sid,
                command: json!({"type": "abort"}),
            },
            cx,
            |view, r: anyhow::Result<serde_json::Value>, _| {
                if let Err(e) = r {
                    view.notice = Some((true, format!("Couldn't stop: {e}").into()));
                }
            },
        );
    }

    fn new_session(&mut self, cx: &mut Context<Self>) {
        if let Some(old) = self.session.take()
            && let Some(c) = &self.client
        {
            c.unsubscribe(&old);
        }
        self.scroller.update(cx, |s, cx| s.reset(0, cx));
        cx.notify();
    }

    // ---- rendering ------------------------------------------------------------

    fn render_setup(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .bg(theme.background)
            .child(
                v_flex()
                    .w(px(440.))
                    .gap_3()
                    .p_6()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child("Connect to a host"))
                    .child(
                        div().text_sm().text_color(theme.muted_foreground).child(
                            "Run pi --rc in your codebases folder. It shows a pairing code; enter it here with the relay's address.",
                        ),
                    )
                    .child(div().text_sm().child("Relay"))
                    .child(Input::new(&self.relay_input))
                    .child(div().text_sm().child("Token"))
                    .child(Input::new(&self.token_input))
                    .child(
                        h_flex().child(Button::new("sign-in").link().small().label("Hosted relay? Sign in to get a token").on_click(
                            cx.listener(|this, _, _, cx| {
                                let relay = this.relay_input.read(cx).value().to_string();
                                match crate::links::login_url(relay.trim()) {
                                    Some(url) => cx.open_url(&url),
                                    None => this.notice = Some((true, "Enter the relay's address first.".into())),
                                }
                                cx.notify();
                            }),
                        )),
                    )
                    .child(div().text_sm().child("Pairing code"))
                    .child(Input::new(&self.code_input))
                    .when_some(self.notice.clone(), |el, (err, text)| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(if err { theme.danger } else { theme.success })
                                .child(text),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .when(self.paired, |el| {
                                el.child(Button::new("cancel-pair").ghost().label("Cancel").on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.pairing_open = false;
                                        this.notice = None;
                                        cx.notify();
                                    },
                                )))
                            })
                            .child(
                                Button::new("pair")
                                    .primary()
                                    .label("Pair")
                                    .loading(self.pairing)
                                    .on_click(cx.listener(|this, _, window, cx| this.pair(window, cx))),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let conn = match &self.conn {
            ConnState::Connected => ("Connected", theme.success),
            ConnState::Connecting => ("Connecting…", theme.warning),
            ConnState::Offline(_) => ("Offline", theme.danger),
        };
        let mut col = v_flex()
            .id("sidebar")
            .w(px(220.))
            .h_full()
            .flex_none()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .p_2()
            .gap_1()
            .overflow_y_scroll();
        col = col.child(
            h_flex()
                .px_2()
                .py_1()
                .gap_2()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(div().size(px(8.)).rounded_full().bg(conn.1))
                .child(conn.0),
        );
        for h in &self.hosts {
            let selected = self.host.as_deref() == Some(h.host_id.as_str());
            col = col.child(
                h_flex()
                    .px_2()
                    .pt_2()
                    .gap_2()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Inbox).xsmall())
                    .child(h.name.clone().unwrap_or_else(|| h.host_id.clone()))
                    .when(!h.online, |el| el.child("· offline")),
            );
            if !selected {
                continue;
            }
            for p in self.projects.get(&h.host_id).into_iter().flatten() {
                let active = self.project.as_deref() == Some(p.id.as_str());
                let id = p.id.clone();
                col = col.child(
                    h_flex()
                        .id(SharedString::from(format!("project-{}", p.id)))
                        .px_2()
                        .py_1()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .when(active, |el| {
                            el.bg(theme.sidebar_accent)
                                .text_color(theme.sidebar_accent_foreground)
                        })
                        .hover(|el| el.bg(theme.sidebar_accent))
                        .child(Icon::new(IconName::Folder).xsmall())
                        .child(div().flex_1().truncate().child(p.name.clone()))
                        .when(p.running > 0, |el| {
                            el.child(div().size(px(7.)).rounded_full().bg(theme.success))
                        })
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.select_project(id.clone(), cx)),
                        ),
                );
            }
        }
        col.child(div().flex_1()).child(
            Button::new("add-host")
                .ghost()
                .small()
                .icon(IconName::Plus)
                .label("Pair a host")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.pairing_open = true;
                    this.notice = None;
                    cx.notify();
                })),
        )
    }

    fn render_sessions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let list = self
            .project
            .as_ref()
            .and_then(|p| self.sessions.get(p))
            .cloned()
            .unwrap_or_default();
        let project_name = self
            .host
            .as_ref()
            .and_then(|h| self.projects.get(h))
            .and_then(|ps| ps.iter().find(|p| Some(&p.id) == self.project.as_ref()))
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let mut col = v_flex()
            .id("sessions")
            .w(px(260.))
            .h_full()
            .flex_none()
            .border_r_1()
            .border_color(theme.border)
            .p_2()
            .gap_1()
            .overflow_y_scroll()
            .child(
                h_flex()
                    .justify_between()
                    .px_1()
                    .pb_2()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(project_name),
                    )
                    .child(
                        Button::new("new-session")
                            .small()
                            .primary()
                            .icon(IconName::Plus)
                            .label("New")
                            .disabled(self.project.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.new_session(cx))),
                    ),
            );
        if list.is_empty() {
            col = col.child(
                div()
                    .p_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("No sessions yet. Write a message to start one."),
            );
        }
        for s in list {
            let active = self.session.as_deref() == Some(s.id.as_str());
            let title = self.session_title(&s);
            let id = s.id.clone();
            let state_color = match s.state {
                SessionState::Running | SessionState::Starting => theme.success,
                SessionState::Crashed => theme.danger,
                SessionState::Idle => theme.primary,
                SessionState::Stopped => theme.muted_foreground,
            };
            col = col.child(
                v_flex()
                    .id(SharedString::from(format!("session-{}", s.id)))
                    .p_2()
                    .gap_0p5()
                    .rounded_md()
                    .cursor_pointer()
                    .when(active, |el| {
                        el.bg(theme.list_active)
                            .border_1()
                            .border_color(theme.list_active_border)
                    })
                    .hover(|el| el.bg(theme.list_hover))
                    .child(
                        div()
                            .text_sm()
                            .line_clamp(2)
                            .child(title.replace('\n', " ")),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(div().size(px(6.)).rounded_full().bg(state_color))
                            .child(state_label(s.state))
                            .when(self.unread.contains(&s.id), |el| {
                                el.child(div().text_color(theme.primary).child("· new"))
                            })
                            .when_some(s.branch.clone(), |el, b| el.child(format!("· {b}"))),
                    )
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.select_session(id.clone(), cx)),
                    ),
            );
        }
        col
    }

    fn render_row(&self, ix: usize, view: &WeakEntity<AppView>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Some(sid) = &self.session else {
            return div().into_any_element();
        };
        let Some(item) = self.transcripts.get(sid).and_then(|t| t.items.get(ix)) else {
            return div().into_any_element();
        };
        let row = div()
            .id(SharedString::from(format!("row-{sid}-{ix}")))
            .w_full()
            .px_6()
            .py_2();
        match item {
            Item::User { text } => row
                .child(
                    h_flex().justify_end().child(
                        div()
                            .max_w(px(560.))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(theme.secondary)
                            .text_color(theme.secondary_foreground)
                            .child(text.clone()),
                    ),
                )
                .into_any_element(),
            Item::Assistant { done, error, .. } => {
                let thinking = item.thinking();
                let text = item.text();
                if *done && error.is_none() && text.is_empty() && thinking.is_empty() {
                    // A turn that only called tools: its tool cards say it all.
                    return div()
                        .id(SharedString::from(format!("row-{sid}-{ix}")))
                        .into_any_element();
                }
                row.child(
                    v_flex()
                        .gap_2()
                        .when(!thinking.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_sm()
                                    .italic()
                                    .text_color(theme.muted_foreground)
                                    .border_l_2()
                                    .border_color(theme.border)
                                    .pl_3()
                                    .line_clamp(6)
                                    .child(thinking),
                            )
                        })
                        .when(text.is_empty() && !done && error.is_none(), |el| {
                            el.child(Spinner::new().small())
                        })
                        .when(!text.is_empty(), |el| {
                            el.child(TextView::markdown(
                                SharedString::from(format!("md-{sid}-{ix}")),
                                text,
                            ))
                        })
                        .when_some(error.clone(), |el, e| {
                            el.child(div().text_sm().text_color(theme.danger).child(e))
                        }),
                )
                .into_any_element()
            }
            Item::Tool {
                name,
                args,
                status,
                output,
                call_id,
                ..
            } => {
                let diff = self.tool_diffs.get(&format!("{sid}:{call_id}")).cloned();
                let diff_height = match item {
                    Item::Tool { patch: Some(p), .. } => {
                        (40. + p.lines().count() as f32 * 21.).min(260.)
                    }
                    _ => 0.,
                };
                let (icon, color) = match status {
                    ToolStatus::Running => (IconName::Loader, theme.muted_foreground),
                    ToolStatus::Done => (IconName::Check, theme.success),
                    ToolStatus::Failed => (IconName::CircleX, theme.danger),
                };
                let preview: String = output
                    .lines()
                    .rev()
                    .take(6)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n");
                row.child(
                    v_flex()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted)
                        .child(
                            h_flex()
                                .px_3()
                                .py_1p5()
                                .gap_2()
                                .text_sm()
                                .child(Icon::new(icon).xsmall().text_color(color))
                                .child(div().font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .font_family("monospace")
                                        .text_color(theme.muted_foreground)
                                        .child(args.clone()),
                                ),
                        )
                        .when_some(diff.clone(), |el, d| {
                            el.child(
                                div()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .child(Diff::new(&d).h(px(diff_height)).w_full()),
                            )
                        })
                        .when(diff.is_none() && !preview.is_empty(), |el| {
                            el.child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .border_t_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .font_family("monospace")
                                    .text_color(theme.muted_foreground)
                                    .whitespace_normal()
                                    .child(preview),
                            )
                        }),
                )
                .into_any_element()
            }
            Item::Prompt {
                id,
                method,
                title,
                message,
                options,
                answer,
            } => {
                let mut card = v_flex()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.warning)
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(title.clone()))
                    .when_some(message.clone(), |el, m| el.child(div().text_sm().child(m)));
                if let Some(a) = answer {
                    card = card.child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("You answered: {a}")),
                    );
                } else {
                    let mut buttons = h_flex().gap_2().flex_wrap();
                    let answer_with =
                        |label: String, response: serde_json::Value, bid: String, primary: bool| {
                            let view = view.clone();
                            let pid = id.clone();
                            let shown = label.clone();
                            let b = Button::new(SharedString::from(bid)).small().label(label);
                            let b = if primary { b.primary() } else { b };
                            b.on_click(move |_, _, cx| {
                                let (pid, response, shown) =
                                    (pid.clone(), response.clone(), shown.clone());
                                let _ = view
                                    .update(cx, |v, cx| v.answer_prompt(pid, response, shown, cx));
                            })
                        };
                    match method.as_str() {
                        "confirm" => {
                            buttons = buttons
                                .child(answer_with(
                                    "Yes".into(),
                                    json!({"confirmed": true}),
                                    format!("{id}-yes"),
                                    true,
                                ))
                                .child(answer_with(
                                    "No".into(),
                                    json!({"confirmed": false}),
                                    format!("{id}-no"),
                                    false,
                                ));
                        }
                        "select" => {
                            for (n, o) in options.iter().enumerate() {
                                buttons = buttons.child(answer_with(
                                    o.clone(),
                                    json!({"value": o}),
                                    format!("{id}-{n}"),
                                    n == 0,
                                ));
                            }
                        }
                        _ => {
                            if let Some(input) = self.prompt_inputs.get(id) {
                                card = card.child(Input::new(input));
                                let view = view.clone();
                                let pid = id.clone();
                                let input = input.clone();
                                buttons = buttons.child(
                                    Button::new(SharedString::from(format!("{id}-send")))
                                        .small()
                                        .primary()
                                        .label("Answer")
                                        .on_click(move |_, _, cx| {
                                            let text = input.read(cx).value().to_string();
                                            let pid = pid.clone();
                                            let _ = view.update(cx, |v, cx| {
                                                v.answer_prompt(
                                                    pid,
                                                    json!({"value": text.clone()}),
                                                    text,
                                                    cx,
                                                )
                                            });
                                        }),
                                );
                            }
                        }
                    }
                    buttons = buttons.child(answer_with(
                        "Cancel".into(),
                        json!({"cancelled": true}),
                        format!("{id}-cancel"),
                        false,
                    ));
                    card = card.child(buttons);
                }
                row.child(card).into_any_element()
            }
            Item::Notice { text } => row
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(text.clone()),
                )
                .into_any_element(),
            Item::Command { input, ok, text } => row
                .child(
                    v_flex()
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(if *ok { theme.border } else { theme.warning })
                        .child(
                            div()
                                .text_sm()
                                .font_family("monospace")
                                .text_color(theme.muted_foreground)
                                .child(input.clone()),
                        )
                        .child(TextView::markdown(
                            SharedString::from(format!("cmd-{sid}-{ix}")),
                            text.clone(),
                        )),
                )
                .into_any_element(),
        }
    }

    fn render_command_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let matches = self.command_matches(cx);
        if matches.is_empty() {
            return div().into_any_element();
        }
        let theme = cx.theme();
        let mut menu = v_flex()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .py_1();
        for c in matches {
            let name = c.name.clone();
            let host_only = c.support.as_deref() == Some("host");
            let tag = match c.source.as_str() {
                "builtin" => "pi",
                "extension" => "extension",
                "prompt" => "template",
                "skill" => "skill",
                other => other,
            }
            .to_string();
            menu = menu.child(
                h_flex()
                    .id(SharedString::from(format!("cmd-menu-{}", c.name)))
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text_sm()
                    .cursor_pointer()
                    .hover(|el| el.bg(theme.list_hover))
                    .child(div().font_family("monospace").child(format!("/{}", c.name)))
                    .when_some(c.args.clone(), |el, a| {
                        el.child(div().text_color(theme.muted_foreground).child(a))
                    })
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(c.description.clone().unwrap_or_default()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(if host_only {
                                theme.warning
                            } else {
                                theme.muted_foreground
                            })
                            .child(if host_only {
                                "host terminal".to_string()
                            } else {
                                tag
                            }),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let text = format!("/{name} ");
                        this.prompt
                            .update(cx, |s, cx| s.set_value(text, window, cx));
                        cx.notify();
                    })),
            );
        }
        menu.into_any_element()
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let summary = self.current_session().cloned();
        let transcript = self.session.as_ref().and_then(|s| self.transcripts.get(s));
        let running = transcript.is_some_and(|t| t.running);
        let count = transcript.map(|t| t.items.len()).unwrap_or(0);
        let offline_host = self
            .host
            .as_ref()
            .and_then(|h| self.hosts.iter().find(|x| &x.host_id == h))
            .is_some_and(|h| !h.online);

        let header = h_flex()
            .h(px(48.))
            .flex_none()
            .px_4()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        summary
                            .as_ref()
                            .map(|s| self.session_title(s))
                            .unwrap_or_else(|| {
                                if self.project.is_some() {
                                    "New session".into()
                                } else {
                                    "Pick a project".into()
                                }
                            }),
                    ),
            )
            .when_some(summary.as_ref().and_then(|s| s.branch.clone()), |el, b| {
                el.child(
                    h_flex()
                        .gap_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .min_w_0()
                        .child(div().truncate().child(b)),
                )
            })
            .when_some(
                self.session
                    .as_ref()
                    .and_then(|s| self.session_model.get(s))
                    .cloned(),
                |el, (model, thinking)| {
                    let models = self.models.clone();
                    let view = cx.entity().downgrade();
                    let view2 = view.clone();
                    el.child(
                        Button::new("model")
                            .small()
                            .ghost()
                            .label(model.rsplit('/').next().unwrap_or(&model).to_string())
                            .dropdown_menu(move |mut menu, _, _| {
                                for m in &models {
                                    let view = view.clone();
                                    let pick = m.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(m.clone())
                                            .checked(*m == model)
                                            .on_click(move |_, _, cx| {
                                                let pick = pick.clone();
                                                let _ =
                                                    view.update(cx, |v, cx| v.set_model(pick, cx));
                                            }),
                                    );
                                }
                                menu.max_h(px(420.)).scrollable(true)
                            }),
                    )
                    .child(
                        Button::new("thinking")
                            .small()
                            .ghost()
                            .label(if thinking.is_empty() {
                                "thinking".to_string()
                            } else {
                                format!("thinking: {thinking}")
                            })
                            .dropdown_menu(move |mut menu, _, _| {
                                for level in ["off", "minimal", "low", "medium", "high", "xhigh"] {
                                    let view = view2.clone();
                                    menu = menu.item(
                                        PopupMenuItem::new(level)
                                            .checked(thinking == level)
                                            .on_click(move |_, _, cx| {
                                                let _ = view
                                                    .update(cx, |v, cx| v.set_thinking(level, cx));
                                            }),
                                    );
                                }
                                menu
                            }),
                    )
                },
            )
            .when(summary.as_ref().is_some_and(|s| s.branch.is_some()), |el| {
                el.child(
                    Button::new("changes")
                        .small()
                        .label("Changes")
                        .icon(IconName::FileText)
                        .loading(self.finishing)
                        .on_click(cx.listener(|this, _, window, cx| this.open_changes(window, cx))),
                )
            })
            .when(running, |el| {
                el.child(
                    Button::new("stop")
                        .small()
                        .danger()
                        .label("Stop")
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
            });

        let body = if self.session.is_some() && count > 0 {
            let view = cx.entity().downgrade();
            MessageScroller::new(
                "transcript",
                self.scroller.clone(),
                move |ix, _window, cx| {
                    view.upgrade()
                        .map(|v| v.read(cx).render_row(ix, &view, cx))
                        .unwrap_or_else(|| div().into_any_element())
                },
            )
            .flex_1()
            .into_any_element()
        } else {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(theme.muted_foreground)
                .child(if self.starting {
                    h_flex()
                        .gap_2()
                        .child(Spinner::new().small())
                        .child("Creating a worktree and starting pi…")
                        .into_any_element()
                } else if self.session.is_some() {
                    div().child("Loading the session…").into_any_element()
                } else if self.project.is_some() {
                    div()
                        .child("Write a message to start a session in its own worktree.")
                        .into_any_element()
                } else {
                    div()
                        .child("Pick a project on the left.")
                        .into_any_element()
                })
                .into_any_element()
        };

        let composer = v_flex()
            .flex_none()
            .p_3()
            .gap_2()
            .border_t_1()
            .border_color(theme.border)
            .when_some(self.notice.clone(), |el, (err, text)| {
                el.child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .text_color(if err { theme.danger } else { theme.success })
                        .child(div().flex_1().min_w_0().whitespace_normal().child(text))
                        .child(
                            Button::new("dismiss")
                                .ghost()
                                .xsmall()
                                .icon(IconName::Close)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.notice = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(offline_host, |el| {
                el.child(div().text_sm().text_color(theme.warning).child(
                    "This host is offline. Messages will fail until pi --rc is running again.",
                ))
            })
            .when_some(self.pending_trust.clone(), |el, (text, question)| {
                let project = self.project.clone().unwrap_or_default();
                let (t1, p1, t2, p2) = (text.clone(), project.clone(), text, project);
                el.child(
                    v_flex()
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(theme.warning)
                        .child(div().text_sm().child(question))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("trust-yes")
                                        .small()
                                        .primary()
                                        .label("Load them")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_session(
                                                p1.clone(),
                                                t1.clone(),
                                                Some(true),
                                                cx,
                                            )
                                        })),
                                )
                                .child(
                                    Button::new("trust-no")
                                        .small()
                                        .label("Ignore them")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.start_session(
                                                p2.clone(),
                                                t2.clone(),
                                                Some(false),
                                                cx,
                                            )
                                        })),
                                ),
                        ),
                )
            })
            .child(self.render_command_menu(cx))
            .child(Textarea::new(&self.prompt))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Enter to send · Shift+Enter for a new line"),
                    )
                    .when(running, |el| {
                        el.child(Button::new("steer").small().label("Steer").on_click(
                            cx.listener(|this, _, window, cx| this.send(true, window, cx)),
                        ))
                    })
                    .child(
                        Button::new("send")
                            .small()
                            .primary()
                            .icon(IconName::ArrowUp)
                            .label(if self.session.is_none() {
                                "Start"
                            } else if running {
                                "Queue"
                            } else {
                                "Send"
                            })
                            .disabled(self.project.is_none() || self.starting)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.send(false, window, cx)),
                            ),
                    ),
            );

        v_flex()
            .flex_1()
            .h_full()
            .min_w_0()
            .child(header)
            .child(body)
            .child(composer)
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for id in std::mem::take(&mut self.pending_inputs) {
            self.prompt_inputs.entry(id).or_insert_with(|| {
                cx.new(|cx| InputState::new(window, cx).placeholder("Your answer"))
            });
        }
        let theme = cx.theme().clone();
        let root = div()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground);
        if self.settings.relay.is_empty() || !self.paired || self.pairing_open {
            return root.child(self.render_setup(cx));
        }
        root.child(
            h_flex()
                .size_full()
                .child(self.render_sidebar(cx))
                .child(self.render_sessions(cx))
                .child(self.render_main(cx)),
        )
    }
}

pub fn device_name() -> String {
    let host = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(mac_computer_name)
        .unwrap_or_else(|| "this computer".into());
    format!("Pi Desktop on {host}")
}

/// The name from System Settings > General > Sharing.
#[cfg(target_os = "macos")]
fn mac_computer_name() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

#[cfg(not(target_os = "macos"))]
fn mac_computer_name() -> Option<String> {
    None
}

/// The branch diff with the ways to finish a session's work.
fn open_changes_sheet(
    view: Entity<AppView>,
    sid: String,
    diff: SessionDiff,
    state: Entity<DiffState>,
    window: &mut Window,
    cx: &mut App,
) {
    let summary = format!(
        "{} → {} · {} files, +{} −{}{}{}",
        diff.branch,
        diff.base,
        diff.files,
        diff.additions,
        diff.deletions,
        if diff.commits > 0 {
            format!(" · {} commits", diff.commits)
        } else {
            String::new()
        },
        if diff.dirty {
            " · uncommitted changes"
        } else {
            ""
        },
    );
    let empty = diff.files == 0;
    window.open_sheet_at(gpui_kit::base::Placement::Right, cx, move |sheet, _, cx| {
        let theme = cx.theme();
        let act = |id: &'static str, label: &'static str, action: FinishAction| {
            let view = view.clone();
            let sid = sid.clone();
            Button::new(id)
                .small()
                .label(label)
                .on_click(move |_, window, cx| {
                    let sid = sid.clone();
                    view.update(cx, |v, cx| v.finish(sid, action, window, cx));
                })
        };
        sheet.title("Changes").size(px(760.)).child(
            v_flex()
                .size_full()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(summary.clone()),
                )
                .child(if empty {
                    div().text_sm().child("No changes yet.").into_any_element()
                } else {
                    Diff::new(&state).flex_1().w_full().into_any_element()
                })
                .child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            act(
                                "finish-discard",
                                if empty { "Remove worktree" } else { "Discard" },
                                FinishAction::Discard,
                            )
                            .danger(),
                        )
                        .when(!empty, |el| {
                            el.child(act("finish-push", "Commit and push", FinishAction::Push))
                                .child(
                                    act("finish-merge", "Commit and merge", FinishAction::Merge)
                                        .primary(),
                                )
                        }),
                ),
        )
    });
}

/// Tell the desktop that a session in the background finished.
fn notify_settled(title: &str) {
    let title = title.to_string();
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new()
            .appname("Pi Desktop")
            .summary("pi is done")
            .body(&title)
            .show();
    });
}

/// Save a file a command sent (`/export`) to the Downloads folder.
fn save_download(name: &str, base64: &str) -> anyhow::Result<std::path::PathBuf> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(base64)?;
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    let dir = home
        .as_ref()
        .map(|h| h.join("Downloads"))
        .filter(|d| d.is_dir())
        .or(home)
        .ok_or_else(|| anyhow::anyhow!("no home folder"))?;
    // Only the file name from the host, never its path.
    let file = std::path::Path::new(name)
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("bad file name"))?;
    let path = dir.join(file);
    std::fs::write(&path, bytes)?;
    Ok(path)
}
