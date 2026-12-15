//! The main window, in three columns: projects on the left, the project's
//! coordinator in the middle, and its threads on the right, as a list or with
//! one of them open. The coordinator and the open thread are both [`Pane`]s: a
//! conversation with its own prompt and pi's own interface around it.

mod chat;
mod mirror;
mod sidebar;
mod threads;

use crate::config::{self, Settings};
use crate::surface::{self, SessionUi};
use crate::transcript::{Change, Item, Level, Row, ToolStatus, Transcript};
use gpui_kit::assets::IconName;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::diff::{Diff, DiffFile, DiffParseOptions, DiffState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::{TextView, TextViewStyle};
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Icon, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use pi_client::Identity;
use pi_client::live::{self, ConnState, Handle, Update};
use pi_protocol::HostInfo;
use pi_protocol::app::{
    AppRequest, BaseChoice, CommandInfo, CommandList, FinishAction, FinishResult, HostUpdate,
    ProjectInfo, SessionDiff, SessionRole, SessionState, SessionSummary,
};
use serde_json::json;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

/// The two conversations on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Coordinator,
    Thread,
}

const SIDES: [Side; 2] = [Side::Coordinator, Side::Thread];

/// What the right column shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Right {
    List,
    /// The thread pane; without a session it starts one.
    Thread,
}

/// One conversation: its session, its prompt, and pi's interface in it.
struct Pane {
    /// Without one, the first message makes it.
    session: Option<String>,
    scroller: Entity<MessageScrollerState>,
    /// What the scroller shows, see [`Transcript::rows`].
    rows: Vec<Row>,
    prompt: Entity<TextareaState>,
    /// The first message of a session that is being made.
    starting: Option<String>,
    /// A start that waits for the user's trust answer: (prompt, question).
    pending_trust: Option<(String, String)>,
    /// The keyboard goes to pi while this has focus.
    ui_focus: FocusHandle,
    ui_took_keys: bool,
    /// Columns and rows pi draws for.
    grid: (usize, usize),
    /// Width of the pane in the last frame.
    width: Rc<Cell<Pixels>>,
    keys: Vec<String>,
    keys_busy: bool,
    wheel: f32,
    completion: Option<mirror::Completion>,
    completion_asked: u64,
    prompt_edit: Option<mirror::PromptEdit>,
    /// The session was just opened, so pi's prompt text counts.
    opening: bool,
    /// Text a completion or pi put into the prompt.
    filled_in: Option<String>,
    /// Put the cursor into the prompt on the next render.
    focus: bool,
}

/// A message for the user.
#[derive(Clone)]
struct Notice {
    error: bool,
    text: SharedString,
    side: Side,
}

const HEADER: f32 = 48.;
const SIDEBAR: f32 = 230.;
const RIGHT: f32 = 480.;
/// Line height of text, and of code, which reads fine tighter.
const LINE: f32 = 1.45;
const CODE_LINE: f32 = 1.35;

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
    /// By host and project, see [`list_key`].
    sessions: HashMap<String, Vec<SessionSummary>>,
    panes: [Pane; 2],
    right: Right,
    right_open: bool,
    thread_search: Entity<InputState>,
    /// Show sessions from before Pi Desktop in the thread list.
    show_earlier: bool,
    /// Rows that were opened or closed by hand, see [`AppView::is_open`].
    toggled: HashSet<String>,
    /// Sessions the user wrote to here, which report when they're done.
    mine: HashSet<String>,
    transcripts: HashMap<String, Transcript>,
    relay_input: Entity<InputState>,
    token_input: Entity<InputState>,
    code_input: Entity<InputState>,
    notice: Option<Notice>,
    pairing: bool,
    pairing_open: bool,
    _subscriptions: Vec<Subscription>,
    _pump: Option<Task<()>>,
    /// Sessions that finished while not shown.
    unread: HashSet<String>,
    /// Patches of edit tool cards, by `session:call`.
    tool_diffs: HashMap<String, Entity<DiffState>>,
    /// Model and thinking level of running sessions.
    session_model: HashMap<String, (String, String)>,
    /// Inputs for extension prompts that want text, by prompt id.
    prompt_inputs: HashMap<String, Entity<InputState>>,
    finishing: bool,
    /// Prompt ids whose text input is created on the next render.
    pending_inputs: Vec<String>,
    /// The selected project's slash commands, for a prompt without a session.
    commands: Vec<CommandInfo>,
    /// What pi shows around the prompt, by session.
    ui: HashMap<String, SessionUi>,
    /// Unsent text of sessions that aren't shown, and of new threads by project.
    drafts: HashMap<String, String>,
}

/// Project ids repeat between hosts with the same folders.
fn list_key(host: &str, project: &str) -> String {
    format!("{host}/{project}")
}

impl Pane {
    fn new(
        side: Side,
        window: &mut Window,
        cx: &mut Context<AppView>,
    ) -> (Self, Vec<Subscription>) {
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 12)
                .submit_on_enter(true)
                .placeholder(match side {
                    Side::Coordinator => "Message the coordinator",
                    Side::Thread => "Reply in thread",
                })
        });
        let scroller = cx.new(|cx| MessageScrollerState::new(0, cx));
        let subs = vec![
            cx.observe(&scroller, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &prompt,
                window,
                move |this, _, event, window, cx| match event {
                    InputEvent::PressEnter { shift: false, .. } => {
                        this.send(side, false, window, cx)
                    }
                    InputEvent::Change => this.on_prompt_change(side, cx),
                    _ => {}
                },
            ),
        ];
        let pane = Self {
            session: None,
            scroller,
            rows: vec![],
            prompt,
            starting: None,
            pending_trust: None,
            ui_focus: cx.focus_handle(),
            ui_took_keys: false,
            grid: (0, 0),
            width: Rc::default(),
            keys: vec![],
            keys_busy: false,
            wheel: 0.,
            completion: None,
            completion_asked: 0,
            prompt_edit: None,
            opening: false,
            filled_in: None,
            focus: false,
        };
        (pane, subs)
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
        let thread_search = cx.new(|cx| InputState::new(window, cx).placeholder("Search threads"));
        let (coordinator, mut subs) = Pane::new(Side::Coordinator, window, cx);
        let (thread, more) = Pane::new(Side::Thread, window, cx);
        subs.extend(more);
        subs.push(cx.subscribe(&thread_search, |_, _, event, cx| {
            if let InputEvent::Change = event {
                cx.notify();
            }
        }));
        subs.push(
            cx.subscribe_in(&code_input, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.pair(window, cx);
                }
            }),
        );

        subs.extend(Self::start_mirror(window, cx));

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
            panes: [coordinator, thread],
            right: Right::List,
            right_open: true,
            thread_search,
            show_earlier: false,
            toggled: HashSet::new(),
            mine: HashSet::new(),
            transcripts: HashMap::new(),
            relay_input,
            token_input,
            code_input,
            notice: None,
            pairing: false,
            pairing_open: false,
            unread: HashSet::new(),
            tool_diffs: HashMap::new(),
            session_model: HashMap::new(),
            prompt_inputs: HashMap::new(),
            commands: vec![],
            ui: HashMap::new(),
            drafts: HashMap::new(),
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
                self.tell(
                    Side::Coordinator,
                    false,
                    "Signed in. Now enter the pairing code from pi --rc.",
                );
                self.save_settings_and_connect(cx);
            }
        }
        cx.notify();
    }

    // ---- panes ----------------------------------------------------------------

    fn pane(&self, side: Side) -> &Pane {
        &self.panes[side as usize]
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        &mut self.panes[side as usize]
    }

    /// Where a session is on screen.
    fn side_of(&self, session: &str) -> Option<Side> {
        SIDES
            .into_iter()
            .find(|s| self.pane(*s).session.as_deref() == Some(session))
    }

    fn tell(&mut self, side: Side, error: bool, text: impl Into<SharedString>) {
        self.notice = Some(Notice {
            error,
            text: text.into(),
            side,
        });
    }

    /// Where a notice shows: the thread it's about can be closed by now.
    fn notice_side(&self, n: &Notice) -> Side {
        if self.right == Right::Thread && self.right_open {
            n.side
        } else {
            Side::Coordinator
        }
    }

    fn fail(&mut self, text: impl Into<SharedString>) {
        self.tell(Side::Coordinator, true, text);
    }

    /// Sessions of the selected project.
    fn project_sessions(&self) -> &[SessionSummary] {
        self.host
            .as_ref()
            .zip(self.project.as_ref())
            .and_then(|(h, p)| self.sessions.get(&list_key(h, p)))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn summary(&self, id: &str) -> Option<&SessionSummary> {
        self.sessions.values().flatten().find(|s| s.id == id)
    }

    fn project_info(&self) -> Option<&ProjectInfo> {
        self.projects
            .get(self.host.as_ref()?)?
            .iter()
            .find(|p| Some(&p.id) == self.project.as_ref())
    }

    /// Bring a pane's rows up to date with its transcript. `touched` are items
    /// that changed in place.
    fn sync_rows(&mut self, side: Side, touched: Range<usize>, cx: &mut Context<Self>) {
        let Some(t) = self
            .pane(side)
            .session
            .as_ref()
            .and_then(|s| self.transcripts.get(s))
        else {
            return;
        };
        let new = t.rows();
        let pane = self.pane_mut(side);
        let old = std::mem::replace(&mut pane.rows, new);
        let same = old
            .iter()
            .zip(&pane.rows)
            .take_while(|(a, b)| a == b)
            .count();
        let rows = &pane.rows;
        pane.scroller.update(cx, |s, cx| {
            for (i, row) in rows.iter().enumerate().take(same) {
                let hit = match row {
                    Row::Item(x) => touched.contains(x),
                    Row::Work(r) => r.start < touched.end && touched.start < r.end,
                };
                if hit {
                    let _ = s.remeasure_items(i..i + 1, cx);
                }
            }
            if same < old.len() || same < rows.len() {
                let _ = s.splice(same..old.len(), rows.len() - same, cx);
            }
        });
    }

    /// Show a pane's whole transcript from its end.
    fn reset_rows(&mut self, side: Side, cx: &mut Context<Self>) {
        let rows = self
            .pane(side)
            .session
            .as_ref()
            .and_then(|s| self.transcripts.get(s))
            .map(Transcript::rows)
            .unwrap_or_default();
        let pane = self.pane_mut(side);
        pane.rows = rows;
        let n = pane.rows.len();
        pane.scroller.update(cx, |s, cx| s.reset(n, cx));
    }

    /// Rows start closed, except where `default` says otherwise.
    fn is_open(&self, key: &str, default: bool) -> bool {
        self.toggled.contains(key) != default
    }

    fn toggle(&mut self, side: Side, row: usize, key: String, cx: &mut Context<Self>) {
        if !self.toggled.remove(&key) {
            self.toggled.insert(key);
        }
        self.pane(side).scroller.clone().update(cx, |s, cx| {
            // At the end the list would keep its last row in place and push
            // the line that was clicked up.
            let top = s.logical_scroll_top();
            let _ = s.remeasure_items(row..row + 1, cx);
            let _ = s.scroll_to_offset(top, cx);
        });
        cx.notify();
    }

    // ---- connection ---------------------------------------------------------

    fn connect(&mut self, cx: &mut Context<Self>) {
        let identity = match Identity::load_or_create(config::identity_path(), &device_name()) {
            Ok(i) => i,
            Err(e) => {
                self.fail(format!("Can't read this device's identity: {e}"));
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
                    for h in self.hosts.clone().iter().filter(|h| h.online) {
                        self.load_projects(&h.host_id, cx);
                    }
                    if let Some(p) = self.project.clone() {
                        self.load_sessions(&p, cx);
                    }
                    for side in SIDES {
                        self.pane_mut(side).keys_busy = false;
                        self.watch(side, false, cx);
                    }
                }
                self.conn = state;
            }
            Update::Hosts(hosts) => {
                let before = std::mem::replace(&mut self.hosts, hosts);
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
                }
                for h in self.hosts.clone().iter().filter(|h| h.online) {
                    let was_online = before.iter().any(|b| b.host_id == h.host_id && b.online);
                    if !was_online {
                        self.load_projects(&h.host_id, cx);
                        if self.host.as_ref() == Some(&h.host_id)
                            && let Some(p) = self.project.clone()
                        {
                            self.load_sessions(&p, cx);
                        }
                    }
                }
            }
            Update::HostUpdate { host_id, update } => match update {
                HostUpdate::Projects { projects } => {
                    self.projects.insert(host_id, projects);
                }
                HostUpdate::Ui { session_id, update } => {
                    self.on_ui_update(session_id, &update, cx);
                }
                HostUpdate::Session { session } => self.on_session(&host_id, session, cx),
            },
            Update::Event { event, .. } => {
                let t = self
                    .transcripts
                    .entry(event.session_id.clone())
                    .or_default();
                let before = t.items.len();
                let was_running = t.running;
                let change = t.apply(event.seq, &event.record);
                let settled = was_running && !t.running;
                let after = t.items.len();
                // Retained state for things rows show: patches and text answers.
                let touched = match change {
                    Change::Appended => before..after,
                    Change::Updated(i) => i..i + 1,
                    Change::Reset => 0..after,
                    Change::None => 0..0,
                };
                for i in touched.clone() {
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
                if let Some(side) = self.side_of(&event.session_id) {
                    match change {
                        Change::Reset => self.reset_rows(side, cx),
                        // Spinners stop with the run.
                        Change::None if settled => self.sync_rows(side, 0..after, cx),
                        Change::None => {}
                        _ => self.sync_rows(side, touched, cx),
                    }
                }
            }
            Update::Replayed { .. } => {}
            Update::Error(e) => self.fail(e),
        }
        cx.notify();
    }

    /// A session of any project changed on its host.
    fn on_session(&mut self, host: &str, session: SessionSummary, cx: &mut Context<Self>) {
        let side = self.side_of(&session.id);
        let (id, state) = (session.id.clone(), session.state);
        if matches!(state, SessionState::Stopped | SessionState::Crashed) {
            self.ui.remove(&id);
        }
        let key = list_key(host, &session.project_id);
        let list = self.sessions.entry(key).or_default();
        let before = match list.iter_mut().find(|s| s.id == id) {
            Some(s) => Some(std::mem::replace(s, session.clone())),
            None => {
                list.insert(0, session.clone());
                None
            }
        };
        let was = before.as_ref().map(|s| s.state);
        let waited = before.as_ref().is_some_and(|s| s.waiting.is_some());
        if side.is_none() {
            let title = self.session_title(&session);
            if let Some(question) = session.waiting.as_ref().filter(|_| !waited) {
                notify("pi needs an answer", &format!("{title}: {question}"));
            }
            if was == Some(SessionState::Running) && state != SessionState::Running {
                self.unread.insert(id.clone());
                // Threads report to the coordinator, unless you wrote to them.
                if session.role == SessionRole::Coordinator || self.mine.remove(&id) {
                    notify("pi is done", &title);
                }
            }
        }
        // Counts on the project list follow the sessions.
        if was != Some(state) || waited != session.waiting.is_some() {
            self.load_projects(host, cx);
            if side.is_some() && state == SessionState::Idle {
                self.load_model(&id, cx);
            }
        }
        self.attach_coordinator(cx);
    }

    /// Show the selected project's coordinator in the middle, once it has one.
    fn attach_coordinator(&mut self, cx: &mut Context<Self>) {
        let id = self
            .project_sessions()
            .iter()
            .find(|s| s.role == SessionRole::Coordinator)
            .map(|s| s.id.clone());
        let pane = self.pane(Side::Coordinator);
        // While one is being made its answer does this, with the first prompt sent.
        if pane.session == id || pane.starting.is_some() {
            return;
        }
        match id {
            Some(id) => self.select_session(Side::Coordinator, id, cx),
            None => self.leave_session(Side::Coordinator, None, cx),
        }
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
                        && view.host.as_ref() == Some(&h)
                        && let Some(first) = list.first()
                    {
                        let id = first.id.clone();
                        view.project = Some(id.clone());
                        view.pane_mut(Side::Coordinator).focus = true;
                        view.load_sessions(&id, cx);
                    }
                    view.projects.insert(h, list);
                }
                Err(e) => view.fail(format!("Couldn't list projects: {e}")),
            },
        );
    }

    fn load_sessions(&mut self, project: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let key = list_key(&host, project);
        self.call(
            &host,
            AppRequest::ListSessions {
                project_id: project.into(),
            },
            cx,
            move |view, r: anyhow::Result<Vec<SessionSummary>>, cx| match r {
                Ok(list) => {
                    view.sessions.insert(key, list);
                    view.attach_coordinator(cx);
                }
                Err(e) => view.fail(format!("Couldn't list threads: {e}")),
            },
        );
    }

    // ---- actions --------------------------------------------------------------

    fn save_settings_and_connect(&mut self, cx: &mut Context<Self>) {
        let relay = self.relay_input.read(cx).value().trim().to_string();
        let token = self.token_input.read(cx).value().trim().to_string();
        if relay.is_empty() {
            self.fail("Enter the relay's address first.");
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
            self.fail(format!("Couldn't save settings: {e}"));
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
            self.fail("Enter the code shown on the host's pi --rc screen.");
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
                        view.tell(
                            Side::Coordinator,
                            false,
                            "Paired. Your projects will appear in a moment.",
                        );
                        for side in SIDES {
                            view.leave_session(side, None, cx);
                        }
                        view.host = Some(host.clone());
                        view.project = None;
                        view.load_projects(&host, cx);
                    }
                    Err(e) => view.fail(format!("Pairing failed: {e}")),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn select_project(&mut self, host: String, id: String, cx: &mut Context<Self>) {
        self.right_open = true;
        if self.host.as_ref() == Some(&host) && self.project.as_ref() == Some(&id) {
            self.show_threads(cx);
            return;
        }
        for side in SIDES {
            self.leave_session(side, None, cx);
        }
        self.host = Some(host);
        self.project = Some(id.clone());
        self.right = Right::List;
        self.notice = None;
        self.commands.clear();
        self.restore_draft(Side::Coordinator);
        self.pane_mut(Side::Coordinator).focus = true;
        self.attach_coordinator(cx);
        self.load_sessions(&id, cx);
        cx.notify();
    }

    /// Back to the list in the right column.
    fn show_threads(&mut self, cx: &mut Context<Self>) {
        self.leave_session(Side::Thread, None, cx);
        self.right = Right::List;
        cx.notify();
    }

    fn new_thread(&mut self, cx: &mut Context<Self>) {
        self.leave_session(Side::Thread, None, cx);
        self.right = Right::Thread;
        self.right_open = true;
        self.restore_draft(Side::Thread);
        self.pane_mut(Side::Thread).focus = true;
        cx.notify();
    }

    /// Show a session of the selected project: the coordinator is in the
    /// middle already, a thread opens on the right.
    fn open_thread(&mut self, id: String, cx: &mut Context<Self>) {
        if self.side_of(&id) == Some(Side::Coordinator) {
            return;
        }
        self.right = Right::Thread;
        self.right_open = true;
        if self.side_of(&id).is_none() {
            self.select_session(Side::Thread, id, cx);
        }
        self.pane_mut(Side::Thread).focus = true;
        cx.notify();
    }

    /// What a command's response asks this device to do.
    fn apply_command_result(&mut self, side: Side, data: &serde_json::Value) {
        if let (Some(name), Some(b64)) = (
            data["download"]["name"].as_str(),
            data["download"]["base64"].as_str(),
        ) {
            match save_download(name, b64) {
                Ok(path) => self.tell(side, false, format!("Saved {}", path.display())),
                Err(e) => self.tell(side, true, format!("Couldn't save {name}: {e}")),
            }
        }
    }

    /// Where a pane's unsent text is kept while something else is shown.
    fn draft_key(&self, side: Side) -> String {
        match &self.pane(side).session {
            Some(id) => id.clone(),
            None => format!("{side:?}:{:?}:{:?}", self.host, self.project),
        }
    }

    fn restore_draft(&mut self, side: Side) {
        let key = self.draft_key(side);
        let draft = self.drafts.remove(&key).unwrap_or_default();
        self.edit_prompt(side, draft, None, false);
    }

    /// Stop following a pane's session, keeping its unsent text. `next` is the
    /// session that comes in its place.
    fn leave_session(&mut self, side: Side, next: Option<&str>, cx: &mut Context<Self>) {
        if self.pane(side).session.as_deref() == next && next.is_some() {
            return;
        }
        let text = self.pane(side).prompt.read(cx).value().to_string();
        let key = self.draft_key(side);
        if text.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, text);
        }
        let pane = self.pane_mut(side);
        let old = pane.session.take();
        pane.completion = None;
        pane.pending_trust = None;
        pane.starting = None;
        pane.keys.clear();
        pane.ui_took_keys = false;
        pane.prompt_edit = None;
        if let (Some(old), Some(c)) = (&old, &self.client) {
            c.unsubscribe(old);
            self.ui_unwatch(old.clone(), cx);
        }
        self.edit_prompt(side, String::new(), None, false);
        self.reset_rows(side, cx);
    }

    fn select_session(&mut self, side: Side, id: String, cx: &mut Context<Self>) {
        if self.pane(side).session.as_ref() == Some(&id) {
            return;
        }
        self.leave_session(side, Some(&id), cx);
        let after = self.transcripts.entry(id.clone()).or_default().last_seq;
        if let Some(c) = &self.client {
            c.subscribe(&id, after);
        }
        self.unread.remove(&id);
        let pane = self.pane_mut(side);
        pane.session = Some(id.clone());
        pane.opening = true;
        self.restore_draft(side);
        self.reset_rows(side, cx);
        self.load_model(&id, cx);
        self.watch(side, false, cx);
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

    fn send(&mut self, side: Side, steer: bool, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.pane(side).prompt.clone();
        let text = prompt.read(cx).value().trim().to_string();
        if text.is_empty() || self.project.is_none() || self.pane(side).starting.is_some() {
            return;
        }
        prompt.update(cx, |s, cx| s.set_value("", window, cx));
        self.on_prompt_change(side, cx);
        self.submit(side, text, steer, cx);
    }

    fn submit(&mut self, side: Side, text: String, steer: bool, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        self.notice = None;
        let Some(sid) = self.pane(side).session.clone() else {
            self.start(side, text, None, cx);
            return;
        };
        self.mine.insert(sid.clone());
        self.pane(side)
            .scroller
            .clone()
            .update(cx, |s, cx| s.scroll_to_end(cx));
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
            move |view, r: anyhow::Result<serde_json::Value>, _| match r {
                Ok(data) => view.apply_command_result(side, &data),
                Err(e) => view.tell(side, true, format!("Couldn't send: {e}")),
            },
        );
        cx.notify();
    }

    /// The first message of a pane makes its session: the project's
    /// coordinator, or a thread.
    fn start(&mut self, side: Side, text: String, trust: Option<bool>, cx: &mut Context<Self>) {
        let (Some(host), Some(project)) = (self.host.clone(), self.project.clone()) else {
            return;
        };
        let pane = self.pane_mut(side);
        pane.starting = Some(text.clone());
        pane.pending_trust = None;
        let req = match side {
            Side::Coordinator => AppRequest::OpenCoordinator {
                project_id: project.clone(),
                prompt: Some(text.clone()),
                model: None,
                trust,
            },
            Side::Thread => AppRequest::StartSession {
                project_id: project.clone(),
                name: None,
                prompt: Some(text.clone()),
                base: Some(BaseChoice::Default),
                model: None,
                trust,
                pull_request: None,
            },
        };
        let key = list_key(&host, &project);
        self.call(
            &host,
            req,
            cx,
            move |view, r: anyhow::Result<SessionSummary>, cx| {
                // The user may look at another project by now.
                let here = view
                    .host
                    .as_ref()
                    .zip(view.project.as_ref())
                    .is_some_and(|(h, p)| list_key(h, p) == key)
                    && view.pane(side).starting.as_ref() == Some(&text);
                if here {
                    view.pane_mut(side).starting = None;
                }
                match r {
                    Ok(s) => {
                        let id = s.id.clone();
                        view.mine.insert(id.clone());
                        let list = view.sessions.entry(key).or_default();
                        if !list.iter().any(|x| x.id == id) {
                            list.insert(0, s);
                        }
                        if here {
                            view.select_session(side, id, cx);
                        }
                    }
                    Err(e) if here => {
                        let msg = e.to_string();
                        if let Some(q) = msg.strip_prefix("needs_trust: ") {
                            view.pane_mut(side).pending_trust = Some((text, q.to_string()));
                            return;
                        }
                        let old_host = msg.contains("invalid type: null");
                        view.edit_prompt(side, text, None, false);
                        view.tell(
                            side,
                            true,
                            if old_host {
                                "This host's pi-rc doesn't know coordinators yet. Run pi update npm:@sleek-inc/pi-rc on it and restart pi --rc.".to_string()
                            } else {
                                format!("Couldn't start: {msg}")
                            },
                        );
                    }
                    Err(e) => view.fail(format!("Couldn't start: {e}")),
                }
            },
        );
        cx.notify();
    }

    /// Model and thinking level of a session whose pi is running. Stopped
    /// sessions are left alone, since asking would start pi.
    fn load_model(&mut self, sid: &str, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let alive = self.summary(sid).is_some_and(|s| {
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
    }

    /// Answer an extension's question in a session.
    fn answer_prompt(
        &mut self,
        sid: String,
        prompt_id: String,
        mut response: serde_json::Value,
        shown: String,
        cx: &mut Context<Self>,
    ) {
        let (Some(host), Some(side)) = (self.host.clone(), self.side_of(&sid)) else {
            return;
        };
        if let Some(t) = self.transcripts.get_mut(&sid)
            && let Some(i) = t.answer(&prompt_id, shown)
        {
            self.sync_rows(side, i..i + 1, cx);
        }
        response["id"] = json!(prompt_id);
        self.call(
            &host,
            AppRequest::UiResponse {
                session_id: sid,
                response,
            },
            cx,
            move |view, r: anyhow::Result<serde_json::Value>, _| {
                if let Err(e) = r {
                    view.tell(side, true, format!("Couldn't answer: {e}"));
                }
            },
        );
        cx.notify();
    }

    /// Fetch the session's branch diff and show it with the finish actions.
    fn open_changes(&mut self, sid: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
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
                        v.tell(
                            Side::Thread,
                            true,
                            format!("Couldn't load the changes: {e}"),
                        );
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
                        view.tell(Side::Thread, false, text);
                        if matches!(action, FinishAction::Merge | FinishAction::Discard) {
                            for list in view.sessions.values_mut() {
                                list.retain(|s| s.id != sid);
                            }
                            if view.side_of(&sid) == Some(Side::Thread) {
                                view.show_threads(cx);
                            }
                        }
                    }
                    Err(e) => view.tell(Side::Thread, true, format!("Couldn't finish: {e}")),
                }
            },
        );
    }

    fn stop(&mut self, side: Side, cx: &mut Context<Self>) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.pane(side).session.clone()) else {
            return;
        };
        self.call(
            &host,
            AppRequest::Rpc {
                session_id: sid,
                command: json!({"type": "abort"}),
            },
            cx,
            move |view, r: anyhow::Result<serde_json::Value>, _| {
                if let Err(e) = r {
                    view.tell(side, true, format!("Couldn't stop: {e}"));
                }
            },
        );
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
                                    None => this.fail("Enter the relay's address first."),
                                }
                                cx.notify();
                            }),
                        )),
                    )
                    .child(div().text_sm().child("Pairing code"))
                    .child(Input::new(&self.code_input))
                    .when_some(self.notice.clone(), |el, n| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(if n.error { theme.danger } else { theme.success })
                                .child(n.text),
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
            .text_sm()
            // GPUI's default is 1.62, too airy for this much text.
            .line_height(relative(LINE))
            .bg(theme.background)
            .text_color(theme.foreground);
        if self.settings.relay.is_empty() || !self.paired || self.pairing_open {
            return root.child(self.render_setup(cx));
        }
        for side in SIDES {
            self.sync_mirror(side, window, cx);
            if std::mem::take(&mut self.pane_mut(side).focus) && !self.pane(side).ui_took_keys {
                // Not while drawing: the click that led here still moves the focus.
                let prompt = self.pane(side).prompt.clone();
                window.defer(cx, move |window, cx| {
                    prompt.update(cx, |s, cx| s.focus(window, cx))
                });
            }
        }
        let right = self.right_open.then(|| self.render_right(window, cx));
        root.child(
            h_resizable("columns")
                .child(
                    resizable_panel()
                        .size(px(SIDEBAR))
                        .size_range(px(170.)..px(400.))
                        .fixed()
                        .child(self.render_sidebar(cx)),
                )
                .child(
                    resizable_panel()
                        .size_range(px(340.)..Pixels::MAX)
                        .child(self.render_coordinator(window, cx)),
                )
                .child(
                    resizable_panel()
                        .size(px(RIGHT))
                        .size_range(px(320.)..px(1200.))
                        .visible(right.is_some())
                        .children(right),
                ),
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
        match diff.commits {
            0 => String::new(),
            1 => " · 1 commit".into(),
            n => format!(" · {n} commits"),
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
                .pb_3()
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

/// Tell the desktop about a session in the background.
fn notify(summary: &'static str, title: &str) {
    let title = title.to_string();
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new()
            .appname("Pi Desktop")
            .summary(summary)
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
