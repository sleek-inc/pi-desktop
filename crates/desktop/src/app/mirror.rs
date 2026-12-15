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
            v.watch(false, cx);
        });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(RENEW).await;
                if this.update(cx, |v, cx| v.watch(true, cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        vec![keys, theme]
    }

    fn shown_ui(&self) -> Option<&SessionUi> {
        self.ui.get(self.session.as_ref()?)
    }

    fn ui_command(
        &mut self,
        command: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, anyhow::Result<Value>, &mut Context<Self>) + 'static,
    ) {
        let (Some(host), Some(sid)) = (self.host.clone(), self.session.clone()) else {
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
    pub(super) fn watch(&mut self, renew: bool, cx: &mut Context<Self>) {
        let (cols, rows) = self.grid;
        if cols == 0 || self.session.is_none() {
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
        let asked = self.session.clone();
        let opening = std::mem::take(&mut self.opening);
        self.ui_command(command, cx, move |v, r, cx| {
            // A forked session starts with the message it forked from.
            if let Ok(data) = r
                && opening
                && v.session == asked
                && let Some(text) = data["editor_text"].as_str()
                && !text.is_empty()
                && v.prompt.read(cx).value().is_empty()
            {
                v.edit_prompt(text.to_string(), None, false);
            }
        });
    }

    pub(super) fn edit_prompt(&mut self, text: String, cursor: Option<(u32, u32)>, send: bool) {
        self.prompt_edit = Some(PromptEdit { text, cursor, send });
    }

    pub(super) fn on_ui_update(&mut self, sid: String, update: &Value, cx: &mut Context<Self>) {
        let shown = self.session.as_ref() == Some(&sid);
        if update["ui"].is_object() {
            let changed = &update["ui"];
            self.ui.entry(sid.clone()).or_default().apply(changed);
            if shown {
                if let Some(text) = changed["editor_text"].as_str() {
                    self.edit_prompt(text.to_string(), None, false);
                }
                // The footer shows the model, so it changes with it.
                if changed.get("footer").is_some() {
                    self.load_model(&sid, cx);
                }
            }
        }
        if !shown {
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
        let project = self
            .sessions
            .values()
            .flatten()
            .find(|s| s.id == id)
            .map(|s| s.project_id.clone());
        if let Some(p) = project {
            if self.project.as_ref() != Some(&p) {
                self.select_project(p.clone(), cx);
            } else {
                self.load_sessions(&p, cx);
            }
        }
        self.select_session(id, cx);
    }

    // ---- keys ----------------------------------------------------------------

    /// Returns whether the key was used.
    fn on_keystroke(&mut self, k: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.session.is_some() && self.ui_focus.is_focused(window) {
            let m = k.modifiers;
            if k.key == "v" && (m.platform || m.control) && !m.alt {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.send_key(surface::encode_paste(&text), cx);
                }
                return true;
            }
            // Cmd+Q and friends are the app's. Elsewhere that's Ctrl+Q.
            let quit = k.key == "q" && m.control && !cfg!(target_os = "macos");
            if m.platform || quit {
                return false;
            }
            if let Some(data) = surface::encode_key(k) {
                self.send_key(data, cx);
            }
            return true;
        }
        if !self.prompt.focus_handle(cx).is_focused(window) {
            return false;
        }
        let plain = !k.modifiers.modified();
        if self.completion.is_some() && plain {
            match k.key.as_str() {
                "up" => self.move_completion(-1, cx),
                "down" => self.move_completion(1, cx),
                "tab" => self.accept_completion(false, cx),
                // Like in pi: Enter on a command runs it, on anything else
                // fills it in.
                "enter" => self.accept_completion(true, cx),
                "escape" => {
                    self.completion = None;
                    cx.notify();
                }
                _ => return false,
            }
            return true;
        }
        if plain && k.key == "tab" {
            self.complete(true, cx);
            return true;
        }
        if plain && k.key == "escape" {
            let running = self
                .session
                .as_ref()
                .and_then(|s| self.transcripts.get(s))
                .is_some_and(|t| t.running);
            if running {
                self.stop(cx);
            }
            return running;
        }
        let name = surface::normalize_key(&surface::key_name(k));
        if self.shown_ui().is_some_and(|u| u.shortcuts.contains(&name))
            && let Some(data) = surface::encode_key(k)
        {
            self.send_key(data, cx);
            return true;
        }
        false
    }

    /// One request at a time, so keys arrive in order.
    fn send_key(&mut self, data: String, cx: &mut Context<Self>) {
        self.keys.push(data);
        self.flush_keys(cx);
    }

    fn flush_keys(&mut self, cx: &mut Context<Self>) {
        if self.keys_busy || self.keys.is_empty() || self.client.is_none() {
            return;
        }
        self.keys_busy = true;
        let data = std::mem::take(&mut self.keys);
        self.ui_command(json!({"type": "rc_input", "data": data}), cx, |v, r, cx| {
            v.keys_busy = false;
            if let Err(e) = r {
                v.keys.clear();
                v.notice = Some((true, format!("pi didn't get that: {e}").into()));
            }
            v.flush_keys(cx);
        });
    }

    fn click(
        &mut self,
        region: &'static str,
        index: usize,
        x: usize,
        y: usize,
        cx: &mut Context<Self>,
    ) {
        let command = json!({
            "type": "rc_mouse", "kind": "click", "region": region, "index": index, "x": x, "y": y,
        });
        self.ui_command(command, cx, |_, _, _| {});
    }

    fn wheel(&mut self, region: &'static str, index: usize, lines: f32, cx: &mut Context<Self>) {
        self.wheel += lines;
        if self.keys_busy || self.wheel.abs() < 1. {
            return;
        }
        let delta = if self.wheel > 0. { -1 } else { 1 };
        self.wheel = 0.;
        self.keys_busy = true;
        let command = json!({
            "type": "rc_mouse", "kind": "wheel", "region": region, "index": index,
            "x": 2, "y": 2, "delta": delta,
        });
        self.ui_command(command, cx, |v, _, cx| {
            v.keys_busy = false;
            v.flush_keys(cx);
        });
    }

    // ---- completions -----------------------------------------------------------

    /// The prompt's text and cursor, the column in UTF-16 units like pi's.
    fn prompt_cursor(&self, cx: &App) -> (String, u32, u32) {
        let state = self.prompt.read(cx);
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

    pub(super) fn on_prompt_change(&mut self, cx: &mut Context<Self>) {
        // Text that was just filled in doesn't open another menu.
        if self.filled_in.as_deref() != Some(self.prompt.read(cx).value().as_ref()) {
            self.filled_in = None;
            self.complete(false, cx);
        }
        // Extensions can read the prompt.
        let text = self.prompt.read(cx).value().to_string();
        let asked = self.session.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.session == asked && v.prompt.read(cx).value().as_ref() == text {
                    v.ui_command(json!({"type": "rc_editor", "text": text}), cx, |_, _, _| {});
                }
            });
        })
        .detach();
    }

    /// Ask for completions where pi would: commands and their arguments,
    /// `@` files, an extension's own triggers, or anywhere with Tab.
    fn complete(&mut self, force: bool, cx: &mut Context<Self>) {
        let (text, line, col) = self.prompt_cursor(cx);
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
            .shown_ui()
            .map(|u| u.triggers.clone())
            .unwrap_or_default();
        let wanted = force
            || (line == 0 && before.starts_with('/'))
            || token.starts_with('@')
            || triggers.iter().any(|t| token.starts_with(t.as_str()));
        self.completion_asked += 1;
        if !wanted || text.is_empty() {
            self.completion = None;
            cx.notify();
            return;
        }
        if self.session.is_none() {
            self.complete_locally(&before, cx);
            return;
        }
        let asked = self.completion_asked;
        let command = json!({
            "type": "rc_complete", "text": text, "line": line, "col": col, "force": force,
        });
        self.ui_command(command, cx, move |v, r, cx| {
            if v.completion_asked != asked {
                return;
            }
            let Ok(data) = r else {
                v.completion = None;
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
            v.completion = (!items.is_empty()).then(|| Completion {
                prefix,
                items,
                selected,
                local: false,
            });
            if only {
                v.accept_completion(false, cx);
            }
        });
    }

    /// A prompt without a session completes from the project's command list.
    fn complete_locally(&mut self, before: &str, cx: &mut Context<Self>) {
        let query = before.strip_prefix('/').unwrap_or("").to_lowercase();
        if !before.starts_with('/') || query.contains(char::is_whitespace) {
            self.completion = None;
            return;
        }
        if self.commands.is_empty() {
            self.load_commands(cx);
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
        self.completion = (!items.is_empty()).then(|| Completion {
            prefix: before.to_string(),
            items,
            selected: 0,
            local: true,
        });
        cx.notify();
    }

    fn load_commands(&mut self, cx: &mut Context<Self>) {
        let (Some(host), Some(project)) = (self.host.clone(), self.project.clone()) else {
            return;
        };
        let req = AppRequest::ListCommands {
            project_id: project,
        };
        self.call(&host, req, cx, |v, r: anyhow::Result<CommandList>, cx| {
            if let Ok(list) = r
                && !list.commands.is_empty()
            {
                v.commands = list.commands;
                v.complete(false, cx);
            }
        });
    }

    fn move_completion(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(c) = &mut self.completion {
            let n = c.items.len() as isize;
            c.selected = (c.selected as isize + by).rem_euclid(n) as usize;
        }
        cx.notify();
    }

    fn accept_completion(&mut self, enter: bool, cx: &mut Context<Self>) {
        let Some(c) = self.completion.take() else {
            return;
        };
        self.completion_asked += 1;
        let item = &c.items[c.selected];
        let (text, line, col) = self.prompt_cursor(cx);
        // Enter runs a command from the command menu, and fills in everything
        // else, unless it's typed in full already.
        let command_menu = line == 0 && text.starts_with('/') && c.prefix.starts_with('/') && {
            !text.contains(char::is_whitespace)
        };
        if enter && !command_menu && item.raw["value"].as_str() == Some(&c.prefix) {
            self.edit_prompt(text, None, true);
            cx.notify();
            return;
        }
        let send = enter && command_menu;
        if c.local {
            self.edit_prompt(format!("/{} ", item.label), None, send);
            cx.notify();
            return;
        }
        let command = json!({
            "type": "rc_apply", "text": text, "line": line, "col": col,
            "item": item.raw, "prefix": c.prefix,
        });
        self.ui_command(command, cx, move |v, r, _| {
            let d = match r {
                Ok(d) => d,
                Err(e) => {
                    v.notice = Some((true, format!("Couldn't complete that: {e}").into()));
                    return;
                }
            };
            if let Some(text) = d["text"].as_str() {
                let n = |v: &Value| v.as_u64().unwrap_or(0) as u32;
                v.edit_prompt(text.to_string(), Some((n(&d["line"]), n(&d["col"]))), send);
            }
        });
    }

    // ---- rendering ---------------------------------------------------------------

    /// Before drawing: keep pi's view the size of ours, put text into the
    /// prompt, and move the keyboard to whatever pi opened.
    pub(super) fn sync_mirror(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let size = window.viewport_size();
        let cell = surface::cell_width(window, cx);
        let width = size.width - px(220. + 260. + 24. + 26.);
        let grid = (
            (width / cell).max(30.) as usize,
            ((size.height - px(48.)) / px(surface::LINE_HEIGHT)).max(10.) as usize,
        );
        if grid != self.grid {
            self.grid = grid;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                let _ = this.update(cx, |v, cx| {
                    if v.grid == grid {
                        v.watch(false, cx);
                    }
                });
            })
            .detach();
        }

        if let Some(edit) = self.prompt_edit.take() {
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
            self.filled_in = Some(edit.text.clone());
            self.prompt.update(cx, |s, cx| {
                s.set_value(edit.text.clone(), window, cx);
                s.set_cursor_position(
                    gpui_kit::component::input::Position::new(line, chars),
                    window,
                    cx,
                );
            });
            if edit.send {
                self.send(false, window, cx);
            } else {
                self.on_prompt_change(cx);
            }
        }

        let takes = self.shown_ui().is_some_and(SessionUi::takes_keys);
        if takes != self.ui_took_keys {
            self.ui_took_keys = takes;
            if takes {
                self.completion = None;
                window.focus(&self.ui_focus, cx);
            } else {
                self.prompt.update(cx, |s, cx| s.focus(window, cx));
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
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let ui = self.shown_ui()?;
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
                window.focus(&v.ui_focus, cx);
                v.click(region, 0, x, y + skipped, cx);
            });
        });
        let focused = self.ui_focus.is_focused(window);
        v_flex()
            .id(region)
            .track_focus(&self.ui_focus)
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
                v.wheel(region, 0, lines, cx);
            }))
            .child(surface::draw(
                format!("pi-{region}"),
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
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(ui) = self.shown_ui() else {
            return vec![];
        };
        let theme = cx.theme().clone();
        let cell = surface::cell_width(window, cx);
        let own_focus = ui.dialog.is_none() && ui.editor.is_none();
        let overlays = ui.overlays.clone();
        overlays
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let view = cx.entity().downgrade();
                let on_click: surface::OnClick = std::rc::Rc::new(move |x, y, window, cx| {
                    let _ = view.update(cx, |v, cx| {
                        window.focus(&v.ui_focus, cx);
                        v.click("overlay", i, x, y, cx);
                    });
                });
                div()
                    .id(("pi-overlay", i))
                    .absolute()
                    .left(px(24.) + cell * o.col as f32)
                    .top(px(surface::LINE_HEIGHT) * o.row as f32)
                    .w(cell * o.width as f32 + px(2.))
                    .occlude()
                    .overflow_hidden()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .bg(theme.popover)
                    .when(own_focus && o.focused, |el| el.track_focus(&self.ui_focus))
                    .on_scroll(cx.listener(move |v, e: &ScrollEvent, _, cx| {
                        let lines = e.delta.pixel_delta(px(surface::LINE_HEIGHT)).y
                            / px(surface::LINE_HEIGHT);
                        v.wheel("overlay", i, lines, cx);
                    }))
                    .child(surface::draw(
                        format!("pi-overlay-{i}"),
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
        normal: AnyElement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(ui) = self.shown_ui().cloned() else {
            return v_flex()
                .gap_2()
                .child(self.render_completion(cx))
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
            col.child(self.screen("dialog", d, window, cx)).child(
                h_flex().justify_end().child(
                    Button::new("pi-cancel")
                        .small()
                        .ghost()
                        .label("Cancel")
                        .on_click(cx.listener(|v, _, _, cx| v.send_key("\x1b".into(), cx))),
                ),
            )
        } else if let Some(e) = &ui.editor {
            col.child(self.screen("editor", e, window, cx))
        } else {
            col.child(self.render_completion(cx)).child(normal)
        };
        if !ui.below.is_empty() {
            col = col.child(self.lines("pi-below", &ui.below, window, cx));
        }
        if !ui.footer.is_empty() {
            col = col.child(self.lines("pi-footer", &ui.footer, window, cx));
        }
        col.into_any_element()
    }

    fn render_completion(&self, cx: &mut Context<Self>) -> AnyElement {
        const SHOWN: usize = 9;
        let Some(c) = &self.completion else {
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
                        if let Some(c) = &mut v.completion {
                            c.selected = i;
                        }
                        v.accept_completion(false, cx);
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
