//! pi's own interface in the app: what pi and its extensions show around the
//! prompt, the keys and clicks that go back, and pi's completions.

use super::*;
use crate::surface::{self, Line, Palette, SessionUi};
use serde_json::Value;
use std::time::Duration;

/// How often to tell the host that someone still looks at a session.
const RENEW: Duration = Duration::from_secs(60);

pub(super) struct Completion {
    prefix: String,
    items: Vec<Suggestion>,
    selected: usize,
    /// From the project's command list, without a session to ask.
    local: bool,
}

struct Suggestion {
    label: String,
    description: String,
    raw: Value,
}

/// Text for the prompt, set on the next render (it needs the window).
pub(super) struct PromptEdit {
    pub text: String,
    /// Line and UTF-16 column; the end if absent.
    pub cursor: Option<(u32, u32)>,
    pub send: bool,
}

impl AppView {
    /// Subscriptions and timers for the mirrored interface.
    pub(super) fn start_mirror(window: &mut Window, cx: &mut Context<Self>) -> Vec<Subscription> {
        let view = cx.entity().downgrade();
        let keys = cx.intercept_keystrokes(move |e, window, cx| {
            let used = view
                .update(cx, |v, cx| v.on_keystroke(&e.keystroke, window, cx))
                .unwrap_or(false);
            if used {
                cx.stop_propagation();
            }
        });
        // pi's system theme is made of the app's colors.
        let theme = cx.observe_global_in::<gpui_kit::component::Theme>(window, |v, _, cx| {
            for side in SIDES {
                v.watch(side, false, cx);
            }
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(RENEW).await;
                let alive = this.update(cx, |v, cx| {
                    for side in SIDES {
                        v.watch(side, true, cx);
                    }
                    cx.notify(); // "5m" becomes "6m"
                });
                if alive.is_err() {
                    return;
                }
            }
        })
        .detach();
        vec![keys, theme]
    }

    fn shown_ui(&self, side: Side) -> Option<&SessionUi> {
        self.ui.get(self.pane(side).session.as_ref()?)
    }

    /// Nobody looks at this session here anymore.
    pub(super) fn ui_unwatch(&mut self, session: String, cx: &mut Context<Self>) {
        let Some(host) = self.host.clone() else {
            return;
        };
        let req = AppRequest::UiCommand {
            session_id: session,
            command: json!({"type": "rc_watch", "on": false}),
        };
        self.call(&host, req, cx, |_, _: anyhow::Result<Value>, _| {});
    }

    fn ui_command(
        &mut self,
        side: Side,
        command: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, anyhow::Result<Value>, &mut Context<Self>) + 'static,
    ) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.pane(side).session.clone()) else {
            return;
        };
        let req = AppRequest::UiCommand {
            session_id: sid,
            command,
        };
        self.call(&host, req, cx, done);
    }

    /// Ask for the shown session's interface, at this window's size and in
    /// this app's colors.
    pub(super) fn watch(&mut self, side: Side, renew: bool, cx: &mut Context<Self>) {
        let (cols, rows) = self.pane(side).grid;
        if cols == 0 || self.pane(side).session.is_none() {
            return;
        }
        let mut command = json!({
            "type": "rc_watch",
            "cols": cols,
            "rows": rows,
            "colors": Palette::of(cx).to_json(),
        });
        if renew {
            command["renew"] = json!(true);
        }
        let asked = self.pane(side).session.clone();
        let opening = std::mem::take(&mut self.pane_mut(side).opening);
        self.ui_command(side, command, cx, move |v, r, cx| {
            // A forked session starts with the message it forked from.
            if let Ok(data) = r
                && opening
                && v.pane(side).session == asked
                && let Some(text) = data["editor_text"].as_str()
                && !text.is_empty()
                && v.pane(side).prompt.read(cx).value().is_empty()
            {
                v.edit_prompt(side, text.to_string(), None, false);
            }
        });
    }

    pub(super) fn edit_prompt(
        &mut self,
        side: Side,
        text: String,
        cursor: Option<(u32, u32)>,
        send: bool,
    ) {
        self.pane_mut(side).prompt_edit = Some(PromptEdit { text, cursor, send });
    }

    pub(super) fn on_ui_update(&mut self, sid: String, update: &Value, cx: &mut Context<Self>) {
        let side = self.side_of(&sid);
        if update["ui"].is_object() {
            let changed = &update["ui"];
            self.ui.entry(sid.clone()).or_default().apply(changed);
            if let Some(side) = side {
                if let Some(text) = changed["editor_text"].as_str() {
                    self.edit_prompt(side, text.to_string(), None, false);
                }
                // The footer shows the model, so it changes with it.
                if changed.get("footer").is_some() {
                    self.load_model(&sid, cx);
                }
            }
        }
        if side.is_none() {
            return;
        }
        if let Some(text) = update["clipboard"].as_str() {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        }
        if let Some(id) = update["switch_to"].as_str() {
            self.open_session(id.to_string(), cx);
        }
    }

    /// Show a session wherever it is, such as one made by `/new` or `/fork`.
    fn open_session(&mut self, id: String, cx: &mut Context<Self>) {
        let found = self
            .summary(&id)
            .map(|s| (s.project_id.clone(), s.role == SessionRole::Coordinator));
        if let (Some((p, coordinator)), Some(host)) = (found, self.host.clone()) {
            if self.project.as_ref() != Some(&p) {
                self.select_project(host, p, cx);
            } else {
                self.load_sessions(&p, cx);
            }
            if coordinator {
                self.attach_coordinator(cx);
                return;
            }
        }
        self.open_thread(id, cx);
    }

    // ---- keys ----------------------------------------------------------------

    /// Returns whether the key was used.
    fn on_keystroke(&mut self, k: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for side in SIDES {
            let pane = self.pane(side);
            if pane.session.is_some() && pane.ui_focus.is_focused(window) {
                return self.on_pi_key(side, k, cx);
            }
            if pane.prompt.focus_handle(cx).is_focused(window) {
                return self.on_prompt_key(side, k, cx);
            }
        }
        false
    }

    /// A key while something of pi's has the keyboard.
    fn on_pi_key(&mut self, side: Side, k: &Keystroke, cx: &mut Context<Self>) -> bool {
        let m = k.modifiers;
        if k.key == "v" && (m.platform || m.control) && !m.alt {
            if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                self.send_key(side, surface::encode_paste(&text), cx);
            }
            return true;
        }
        // Cmd+Q and friends are the app's. Elsewhere that's Ctrl+Q.
        let quit = k.key == "q" && m.control && !cfg!(target_os = "macos");
        if m.platform || quit {
            return false;
        }
        if let Some(data) = surface::encode_key(k) {
            self.send_key(side, data, cx);
        }
        true
    }

    fn on_prompt_key(&mut self, side: Side, k: &Keystroke, cx: &mut Context<Self>) -> bool {
        let plain = !k.modifiers.modified();
        if self.pane(side).completion.is_some() && plain {
            match k.key.as_str() {
                "up" => self.move_completion(side, -1, cx),
                "down" => self.move_completion(side, 1, cx),
                "tab" => self.accept_completion(side, false, cx),
                // Like in pi: Enter on a command runs it, on anything else
                // fills it in.
                "enter" => self.accept_completion(side, true, cx),
                "escape" => {
                    self.pane_mut(side).completion = None;
                    cx.notify();
                }
                _ => return false,
            }
            return true;
        }
        if plain && k.key == "tab" {
            self.complete(side, true, cx);
            return true;
        }
        if plain && k.key == "escape" {
            let running = self
                .pane(side)
                .session
                .as_ref()
                .and_then(|s| self.transcripts.get(s))
                .is_some_and(|t| t.running);
            if running {
                self.stop(side, cx);
            }
            return running;
        }
        let name = surface::normalize_key(&surface::key_name(k));
        if self
            .shown_ui(side)
            .is_some_and(|u| u.shortcuts.contains(&name))
            && let Some(data) = surface::encode_key(k)
        {
            self.send_key(side, data, cx);
            return true;
        }
        false
    }

    /// One request at a time, so keys arrive in order.
    fn send_key(&mut self, side: Side, data: String, cx: &mut Context<Self>) {
        self.pane_mut(side).keys.push(data);
        self.flush_keys(side, cx);
    }

    fn flush_keys(&mut self, side: Side, cx: &mut Context<Self>) {
        let no_client = self.client.is_none();
        let pane = self.pane_mut(side);
        if pane.keys_busy || pane.keys.is_empty() || no_client {
            return;
        }
        pane.keys_busy = true;
        let data = std::mem::take(&mut pane.keys);
        let command = json!({"type": "rc_input", "data": data});
        self.ui_command(side, command, cx, move |v, r, cx| {
            v.pane_mut(side).keys_busy = false;
            if let Err(e) = r {
                v.pane_mut(side).keys.clear();
                v.tell(side, true, format!("pi didn't get that: {e}"));
            }
            v.flush_keys(side, cx);
        });
    }

    fn click(
        &mut self,
        side: Side,
        region: &'static str,
        index: usize,
        x: usize,
        y: usize,
        cx: &mut Context<Self>,
    ) {
        let command = json!({
            "type": "rc_mouse", "kind": "click", "region": region, "index": index, "x": x, "y": y,
        });
        self.ui_command(side, command, cx, |_, _, _| {});
    }

    fn wheel(
        &mut self,
        side: Side,
        region: &'static str,
        index: usize,
        lines: f32,
        cx: &mut Context<Self>,
    ) {
        let pane = self.pane_mut(side);
        pane.wheel += lines;
        if pane.keys_busy || pane.wheel.abs() < 1. {
            return;
        }
        let delta = if pane.wheel > 0. { -1 } else { 1 };
        pane.wheel = 0.;
        pane.keys_busy = true;
        let command = json!({
            "type": "rc_mouse", "kind": "wheel", "region": region, "index": index,
            "x": 2, "y": 2, "delta": delta,
        });
        self.ui_command(side, command, cx, move |v, _, cx| {
            v.pane_mut(side).keys_busy = false;
            v.flush_keys(side, cx);
        });
    }

    // ---- completions -----------------------------------------------------------

    /// The prompt's text and cursor, the column in UTF-16 units like pi's.
    fn prompt_cursor(&self, side: Side, cx: &App) -> (String, u32, u32) {
        let state = self.pane(side).prompt.read(cx);
        let at = state.cursor_position();
        let text = state.value().to_string();
        let col = text
            .split('\n')
            .nth(at.line as usize)
            .unwrap_or("")
            .chars()
            .take(at.character as usize)
            .map(|c| c.len_utf16() as u32)
            .sum();
        (text, at.line, col)
    }

    pub(super) fn on_prompt_change(&mut self, side: Side, cx: &mut Context<Self>) {
        let text = self.pane(side).prompt.read(cx).value().to_string();
        // Text that was just filled in doesn't open another menu.
        if self.pane(side).filled_in.as_ref() != Some(&text) {
            self.pane_mut(side).filled_in = None;
            self.complete(side, false, cx);
        }
        // Extensions can read the prompt.
        let asked = self.pane(side).session.clone();
        if asked.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |v, cx| {
                let pane = v.pane(side);
                if pane.session == asked && pane.prompt.read(cx).value().as_ref() == text {
                    let command = json!({"type": "rc_editor", "text": text});
                    v.ui_command(side, command, cx, |_, _, _| {});
                }
            });
        })
        .detach();
    }

    /// Ask for completions where pi would: commands and their arguments,
    /// `@` files, an extension's own triggers, or anywhere with Tab.
    fn complete(&mut self, side: Side, force: bool, cx: &mut Context<Self>) {
        let (text, line, col) = self.prompt_cursor(side, cx);
        let before: String = {
            let mut left = col as usize;
            text.split('\n')
                .nth(line as usize)
                .unwrap_or("")
                .chars()
                .take_while(|c| {
                    let fits = left >= c.len_utf16();
                    left = left.saturating_sub(c.len_utf16());
                    fits
                })
                .collect()
        };
        let token = before.rsplit(char::is_whitespace).next().unwrap_or("");
        let triggers = self
            .shown_ui(side)
            .map(|u| u.triggers.clone())
            .unwrap_or_default();
        let wanted = force
            || (line == 0 && before.starts_with('/'))
            || token.starts_with('@')
            || triggers.iter().any(|t| token.starts_with(t.as_str()));
        self.pane_mut(side).completion_asked += 1;
        if !wanted || text.is_empty() {
            self.pane_mut(side).completion = None;
            cx.notify();
            return;
        }
        if self.pane(side).session.is_none() {
            self.complete_locally(side, &before, cx);
            return;
        }
        let asked = self.pane(side).completion_asked;
        let command = json!({
            "type": "rc_complete", "text": text, "line": line, "col": col, "force": force,
        });
        self.ui_command(side, command, cx, move |v, r, cx| {
            if v.pane(side).completion_asked != asked {
                return;
            }
            let Ok(data) = r else {
                v.pane_mut(side).completion = None;
                return;
            };
            let items: Vec<Suggestion> = data["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|i| Suggestion {
                    label: Line::parse(i["label"].as_str().or(i["value"].as_str()).unwrap_or(""))
                        .text,
                    description: Line::parse(i["description"].as_str().unwrap_or("")).text,
                    raw: i.clone(),
                })
                .collect();
            let only = force && items.len() == 1;
            let prefix = data["prefix"].as_str().unwrap_or("").to_string();
            // Like pi: what's typed in full, then what it starts.
            let value = |s: &Suggestion| s.raw["value"].as_str().unwrap_or("").to_string();
            let selected = items
                .iter()
                .position(|s| !prefix.is_empty() && value(s) == prefix)
                .or_else(|| items.iter().position(|s| value(s).starts_with(&prefix)))
                .unwrap_or(0);
            v.pane_mut(side).completion = (!items.is_empty()).then(|| Completion {
                prefix,
                items,
                selected,
                local: false,
            });
            if only {
                v.accept_completion(side, false, cx);
            }
        });
    }

    /// A prompt without a session completes from the project's command list.
    fn complete_locally(&mut self, side: Side, before: &str, cx: &mut Context<Self>) {
        let query = before.strip_prefix('/').unwrap_or("").to_lowercase();
        if !before.starts_with('/') || query.contains(char::is_whitespace) {
            self.pane_mut(side).completion = None;
            return;
        }
        if self.commands.is_empty() {
            self.load_commands(side, cx);
        }
        let starts = |c: &&CommandInfo| c.name.to_lowercase().starts_with(&query);
        let contains = |c: &&CommandInfo| !starts(c) && c.name.to_lowercase().contains(&query);
        let items: Vec<Suggestion> = self
            .commands
            .iter()
            .filter(starts)
            .chain(self.commands.iter().filter(contains))
            .map(|c| Suggestion {
                label: c.name.clone(),
                description: match (&c.args, &c.description) {
                    (Some(a), Some(d)) => format!("{a} — {d}"),
                    (a, d) => a.clone().or(d.clone()).unwrap_or_default(),
                },
                raw: Value::Null,
            })
            .collect();
        self.pane_mut(side).completion = (!items.is_empty()).then(|| Completion {
            prefix: before.to_string(),
            items,
            selected: 0,
            local: true,
        });
        cx.notify();
    }

    fn load_commands(&mut self, side: Side, cx: &mut Context<Self>) {
        let (Some(host), Some(project)) = (self.host.clone(), self.project.clone()) else {
            return;
        };
        let req = AppRequest::ListCommands {
            project_id: project,
        };
        self.call(
            &host,
            req,
            cx,
            move |v, r: anyhow::Result<CommandList>, cx| {
                if let Ok(list) = r
                    && !list.commands.is_empty()
                {
                    v.commands = list.commands;
                    v.complete(side, false, cx);
                }
            },
        );
    }

    fn move_completion(&mut self, side: Side, by: isize, cx: &mut Context<Self>) {
        if let Some(c) = &mut self.pane_mut(side).completion {
            let n = c.items.len() as isize;
            c.selected = (c.selected as isize + by).rem_euclid(n) as usize;
        }
        cx.notify();
    }

    fn accept_completion(&mut self, side: Side, enter: bool, cx: &mut Context<Self>) {
        let Some(c) = self.pane_mut(side).completion.take() else {
            return;
        };
        self.pane_mut(side).completion_asked += 1;
        let item = &c.items[c.selected];
        let (text, line, col) = self.prompt_cursor(side, cx);
        // Enter runs a command from the command menu, and fills in everything
        // else, unless it's typed in full already.
        let command_menu = line == 0 && text.starts_with('/') && c.prefix.starts_with('/') && {
            !text.contains(char::is_whitespace)
        };
        if enter && !command_menu && item.raw["value"].as_str() == Some(&c.prefix) {
            self.edit_prompt(side, text, None, true);
            cx.notify();
            return;
        }
        let send = enter && command_menu;
        if c.local {
            self.edit_prompt(side, format!("/{} ", item.label), None, send);
            cx.notify();
            return;
        }
        let command = json!({
            "type": "rc_apply", "text": text, "line": line, "col": col,
            "item": item.raw, "prefix": c.prefix,
        });
        self.ui_command(side, command, cx, move |v, r, _| {
            let d = match r {
                Ok(d) => d,
                Err(e) => {
                    v.tell(side, true, format!("Couldn't complete that: {e}"));
                    return;
                }
            };
            if let Some(text) = d["text"].as_str() {
                let n = |v: &Value| v.as_u64().unwrap_or(0) as u32;
                let cursor = (n(&d["line"]), n(&d["col"]));
                v.edit_prompt(side, text.to_string(), Some(cursor), send);
            }
        });
    }

    // ---- rendering ---------------------------------------------------------------

    /// Before drawing: keep pi's view the size of ours, put text into the
    /// prompt, and move the keyboard to whatever pi opened.
    pub(super) fn sync_mirror(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let height = window.viewport_size().height;
        let cell = surface::cell_width(window, cx);
        // A screen's frame and padding take 26.
        let width = chat::content_width(self.pane(side).width.get()) - px(26.);
        let grid = (
            (width / cell).max(30.) as usize,
            ((height - px(48.)) / px(surface::LINE_HEIGHT)).max(10.) as usize,
        );
        // The pane's width is known from its first frame on.
        if grid != self.pane(side).grid && self.pane(side).width.get() > px(0.) {
            self.pane_mut(side).grid = grid;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let _ = this.update(cx, |v, cx| {
                    if v.pane(side).grid == grid {
                        v.watch(side, false, cx);
                    }
                });
            })
            .detach();
        }

        if let Some(edit) = self.pane_mut(side).prompt_edit.take() {
            let lines: Vec<&str> = edit.text.split('\n').collect();
            let (line, col) = edit.cursor.unwrap_or_else(|| {
                let last = lines.last().unwrap_or(&"");
                (
                    lines.len() as u32 - 1,
                    last.chars().map(|c| c.len_utf16() as u32).sum(),
                )
            });
            // Back to characters.
            let mut left = col as usize;
            let chars = lines
                .get(line as usize)
                .unwrap_or(&"")
                .chars()
                .take_while(|c| {
                    let fits = left >= c.len_utf16();
                    left = left.saturating_sub(c.len_utf16());
                    fits
                })
                .count() as u32;
            let pane = self.pane_mut(side);
            pane.filled_in = Some(edit.text.clone());
            pane.prompt.clone().update(cx, |s, cx| {
                s.set_value(edit.text.clone(), window, cx);
                s.set_cursor_position(
                    gpui_kit::component::input::Position::new(line, chars),
                    window,
                    cx,
                );
            });
            if edit.send {
                self.send(side, false, window, cx);
            } else {
                self.on_prompt_change(side, cx);
            }
        }

        let takes = self.shown_ui(side).is_some_and(SessionUi::takes_keys);
        let pane = self.pane_mut(side);
        if takes != pane.ui_took_keys {
            pane.ui_took_keys = takes;
            if takes {
                pane.completion = None;
                let focus = pane.ui_focus.clone();
                // Not while the user types in the other conversation.
                let other = match side {
                    Side::Coordinator => Side::Thread,
                    Side::Thread => Side::Coordinator,
                };
                let other = self.pane(other);
                let busy = other.ui_focus.is_focused(window)
                    || (other.prompt.focus_handle(cx).is_focused(window)
                        && !other.prompt.read(cx).value().is_empty());
                if !busy {
                    window.focus(&focus, cx);
                }
            } else if pane.ui_focus.is_focused(window) {
                pane.prompt.clone().update(cx, |s, cx| s.focus(window, cx));
            }
        }
    }

    fn lines(&self, id: &'static str, lines: &[Line], window: &Window, cx: &App) -> AnyElement {
        div()
            .id(SharedString::from(format!("{id}-scroll")))
            .w_full()
            .overflow_x_scroll()
            .child(surface::draw(id, lines, None, window, cx))
            .into_any_element()
    }

    /// An extension's header, above the conversation.
    pub(super) fn render_pi_header(
        &self,
        side: Side,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let ui = self.shown_ui(side)?;
        (!ui.header.is_empty()).then(|| {
            div()
                .flex_none()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(self.lines("pi-header", &ui.header, window, cx))
                .into_any_element()
        })
    }

    /// A screen pi gives the keyboard to, in the app's frame.
    fn screen(
        &self,
        side: Side,
        region: &'static str,
        lines: &[Line],
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let (inner, skipped) = surface::framed(lines);
        let view = cx.entity().downgrade();
        let on_click: surface::OnClick = std::rc::Rc::new(move |x, y, window, cx| {
            let _ = view.update(cx, |v, cx| {
                window.focus(&v.pane(side).ui_focus, cx);
                v.click(side, region, 0, x, y + skipped, cx);
            });
        });
        let ui_focus = &self.pane(side).ui_focus;
        let focused = ui_focus.is_focused(window);
        v_flex()
            .id(SharedString::from(format!("{region}-{side:?}")))
            .track_focus(ui_focus)
            .w_full()
            .max_h(window.viewport_size().height * 0.7)
            .overflow_y_scroll()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(if focused { theme.ring } else { theme.border })
            .bg(theme.popover)
            .on_scroll(cx.listener(move |v, e: &ScrollEvent, _, cx| {
                let lines =
                    e.delta.pixel_delta(px(surface::LINE_HEIGHT)).y / px(surface::LINE_HEIGHT);
                v.wheel(side, region, 0, lines, cx);
            }))
            .child(surface::draw(
                format!("pi-{region}-{side:?}"),
                inner,
                Some(on_click),
                window,
                cx,
            ))
            .into_any_element()
    }

    /// What goes over everything else, where pi would put it.
    pub(super) fn render_overlays(
        &self,
        side: Side,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(ui) = self.shown_ui(side) else {
            return vec![];
        };
        let theme = cx.theme().clone();
        let cell = surface::cell_width(window, cx);
        let own_focus = ui.dialog.is_none() && ui.editor.is_none();
        let overlays = ui.overlays.clone();
        // pi's columns are centered in the pane, like everything else.
        let pane = self.pane(side);
        let left = ((pane.width.get() - cell * pane.grid.0 as f32) / 2.).max(px(0.));
        overlays
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let view = cx.entity().downgrade();
                let on_click: surface::OnClick = std::rc::Rc::new(move |x, y, window, cx| {
                    let _ = view.update(cx, |v, cx| {
                        window.focus(&v.pane(side).ui_focus, cx);
                        v.click(side, "overlay", i, x, y, cx);
                    });
                });
                div()
                    .id(SharedString::from(format!("pi-overlay-{side:?}-{i}")))
                    .absolute()
                    .left(left + cell * o.col as f32)
                    .top(px(surface::LINE_HEIGHT) * o.row as f32)
                    .w(cell * o.width as f32 + px(2.))
                    .occlude()
                    .overflow_hidden()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .bg(theme.popover)
                    .when(own_focus && o.focused, |el| el.track_focus(&pane.ui_focus))
                    .on_scroll(cx.listener(move |v, e: &ScrollEvent, _, cx| {
                        let lines = e.delta.pixel_delta(px(surface::LINE_HEIGHT)).y
                            / px(surface::LINE_HEIGHT);
                        v.wheel(side, "overlay", i, lines, cx);
                    }))
                    .child(surface::draw(
                        format!("pi-overlay-lines-{side:?}-{i}"),
                        &o.lines,
                        Some(on_click),
                        window,
                        cx,
                    ))
                    .into_any_element()
            })
            .collect()
    }

    /// The prompt, or what pi shows in its place, with pi's widgets around it.
    pub(super) fn render_prompt(
        &self,
        side: Side,
        normal: AnyElement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(ui) = self.shown_ui(side).cloned() else {
            return v_flex()
                .gap_2()
                .child(self.render_completion(side, cx))
                .child(normal)
                .into_any_element();
        };
        let muted = cx.theme().muted_foreground;
        let mut col = v_flex().gap_2();
        if let Some(status) = &ui.status {
            col = col.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(muted)
                    .child(Spinner::new().small())
                    .child(div().flex_1().truncate().child(status.clone())),
            );
        }
        if !ui.pending.is_empty() {
            col = col.child(self.lines("pi-pending", &ui.pending, window, cx));
        }
        if !ui.above.is_empty() {
            col = col.child(self.lines("pi-above", &ui.above, window, cx));
        }
        col = if let Some(d) = &ui.dialog {
            col.child(self.screen(side, "dialog", d, window, cx)).child(
                h_flex().justify_end().child(
                    Button::new("pi-cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(
                            cx.listener(move |v, _, _, cx| v.send_key(side, "\x1b".into(), cx)),
                        ),
                ),
            )
        } else if let Some(e) = &ui.editor {
            col.child(self.screen(side, "editor", e, window, cx))
        } else {
            col.child(self.render_completion(side, cx)).child(normal)
        };
        if !ui.below.is_empty() {
            col = col.child(self.lines("pi-below", &ui.below, window, cx));
        }
        if !ui.footer.is_empty() {
            col = col.child(self.lines("pi-footer", &ui.footer, window, cx));
        }
        col.into_any_element()
    }

    fn render_completion(&self, side: Side, cx: &mut Context<Self>) -> AnyElement {
        const SHOWN: usize = 9;
        let Some(c) = &self.pane(side).completion else {
            return div().into_any_element();
        };
        let theme = cx.theme().clone();
        let first = (c.selected + 1).saturating_sub(SHOWN);
        let mut menu = v_flex()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .py_1();
        for (i, item) in c.items.iter().enumerate().skip(first).take(SHOWN) {
            menu = menu.child(
                h_flex()
                    .id(("completion", i))
                    .px_3()
                    .py_1()
                    .gap_3()
                    .text_sm()
                    .cursor_pointer()
                    .when(i == c.selected, |el| el.bg(theme.list_active))
                    .hover(|el| el.bg(theme.list_hover))
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(360.))
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .child(item.label.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(item.description.clone()),
                    )
                    .on_click(cx.listener(move |v, _, _, cx| {
                        if let Some(c) = &mut v.pane_mut(side).completion {
                            c.selected = i;
                        }
                        v.accept_completion(side, false, cx);
                    })),
            );
        }
        menu.when(c.items.len() > SHOWN, |el| {
            el.child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{} of {}", c.selected + 1, c.items.len())),
            )
        })
        .into_any_element()
    }
}
