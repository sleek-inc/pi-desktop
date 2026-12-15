//! A conversation: the rows of a session and the prompt under them. Both the
//! coordinator and an open thread are drawn here.

use super::*;
use crate::transcript::{RelayKind, ThreadLink, describe, patch_counts};

/// Text wider than this is hard to read.
const CONTENT: f32 = 780.;
const PADDING: f32 = 16.;

/// Width of what's in a pane.
pub(super) fn content_width(pane: Pixels) -> Pixels {
    (pane - px(2. * PADDING)).min(px(CONTENT))
}

/// A click handler that updates the view.
fn act(
    view: &WeakEntity<AppView>,
    f: impl Fn(&mut AppView, &mut Window, &mut Context<AppView>) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let view = view.clone();
    move |_, window, cx| {
        cx.stop_propagation();
        let _ = view.update(cx, |v, cx| f(v, window, cx));
    }
}

/// What a row needs to draw itself and to answer clicks.
struct RowCx<'a> {
    side: Side,
    sid: &'a str,
    /// Its place in the list, to measure it again when it opens.
    row: usize,
    view: &'a WeakEntity<AppView>,
}

impl RowCx<'_> {
    fn toggle(&self, key: &str) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let (side, row, key) = (self.side, self.row, key.to_string());
        act(self.view, move |v, _, cx| {
            v.toggle(side, row, key.clone(), cx)
        })
    }
}

fn markdown(id: SharedString, text: String) -> TextView {
    // With its own padding the box behind code covers the line. Without, it's
    // placed by a font's cap height, which some fonts don't give.
    TextView::markdown(id, text)
        .inline_code_style(StyleRefinement::default().px(px(4.)).py(px(0.)))
        .style(TextViewStyle::default().paragraph_gap(rems(0.6)))
}

fn chevron(open: bool) -> Icon {
    Icon::new(if open {
        IconName::ChevronDown
    } else {
        IconName::ChevronRight
    })
    .xsmall()
}

impl AppView {
    pub(super) fn render_coordinator(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let name = self.project_info().map(|p| p.name.clone());
        let header = h_flex()
            .flex_none()
            .h(px(HEADER))
            .px_4()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .when_some(name.clone(), |el, n| el.child(self.project_icon(&n, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name.unwrap_or_else(|| "Pi Desktop".into())),
            )
            .when(!self.right_open, |el| {
                el.child(
                    Button::new("show-threads")
                        .ghost()
                        .small()
                        .icon(IconName::PanelRight)
                        .label("Threads")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.right_open = true;
                            cx.notify();
                        })),
                )
            });
        let body = self.render_pane(Side::Coordinator, window, cx);
        v_flex()
            .size_full()
            .border_l_1()
            .border_color(theme.border)
            .child(header)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_pane(
        &mut self,
        side: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = self.pane(side);
        let transcript = pane.session.as_ref().and_then(|s| self.transcripts.get(s));
        let running = transcript.is_some_and(|t| t.running);

        let body = if pane.rows.is_empty() {
            self.render_empty(side, cx)
        } else {
            let view = cx.entity().downgrade();
            MessageScroller::new(
                SharedString::from(format!("transcript-{side:?}")),
                pane.scroller.clone(),
                move |ix, window, cx| {
                    view.upgrade()
                        .map(|v| v.read(cx).render_row(side, ix, &view, window, cx))
                        .unwrap_or_else(|| div().into_any_element())
                },
            )
            .with_row_style(StyleRefinement::default().px(px(PADDING)).pb(px(0.)))
            .flex_1()
            .into_any_element()
        };

        let prompt = self.render_composer(side, running, cx);
        let prompt = self.render_prompt(side, prompt, window, cx);
        let offline = self
            .host
            .as_ref()
            .and_then(|h| self.hosts.iter().find(|x| &x.host_id == h))
            .is_some_and(|h| !h.online);
        let bottom = v_flex()
            .w_full()
            .max_w(px(CONTENT))
            .gap_2()
            .when_some(
                self.notice.clone().filter(|n| self.notice_side(n) == side),
                |el, n| {
                    el.child(
                        h_flex()
                            .gap_2()
                            .items_start()
                            .text_color(if n.error { theme.danger } else { theme.success })
                            .child(div().flex_1().min_w_0().whitespace_normal().child(n.text))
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
                },
            )
            .when(offline, |el| {
                el.child(div().text_color(theme.warning).child(
                    "This host is offline. Messages will fail until pi --rc is running again.",
                ))
            })
            .children(self.render_trust(side, cx))
            .child(prompt);

        let width = self.pane(side).width.clone();
        let view = cx.entity().downgrade();
        v_flex()
            .id(SharedString::from(format!("pane-{side:?}")))
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .child(
                // pi draws for this width, so it has to know when it changes.
                canvas(
                    move |b, window, cx| {
                        if width.replace(b.size.width) != b.size.width {
                            let view = view.clone();
                            window.defer(cx, move |_, cx| {
                                let _ = view.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(self.render_pi_header(side, window, cx))
            .child(body)
            .child(
                h_flex()
                    .flex_none()
                    .w_full()
                    .justify_center()
                    .px(px(PADDING))
                    .pt_1()
                    .pb_3()
                    .child(bottom),
            )
            .children(self.render_overlays(side, window, cx))
            .into_any_element()
    }

    fn render_empty(&self, side: Side, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let pane = self.pane(side);
        let col = v_flex().flex_1().min_h_0().w_full();
        if let Some(text) = &pane.starting {
            return col
                .justify_end()
                .px(px(PADDING))
                .pb_4()
                .gap_3()
                .child(self.user_bubble(text, cx))
                .child(
                    h_flex()
                        .gap_2()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().small())
                        .child(match side {
                            Side::Coordinator => "Starting the coordinator…",
                            Side::Thread => "Starting the thread…",
                        }),
                )
                .into_any_element();
        }
        let summary = pane.session.as_ref().and_then(|s| self.summary(s));
        let loading = summary.is_some_and(|s| s.head_seq > 0)
            && pane
                .session
                .as_ref()
                .and_then(|s| self.transcripts.get(s))
                .is_none_or(|t| t.last_seq == 0);
        let git = self.project_info().is_none_or(|p| p.git);
        let (title, text) = match side {
            _ if loading => ("", "Loading…"),
            _ if self.project.is_none() => ("", "Pick a project on the left."),
            Side::Coordinator => (
                "What should we work on?",
                if git {
                    "The coordinator answers questions about the project and starts a thread for each piece of work. Threads run at the same time, each in its own worktree, and report back here."
                } else {
                    "The coordinator answers questions about the folder and starts a thread for each piece of work. Threads run at the same time, all in this folder, and report back here."
                },
            ),
            Side::Thread if pane.session.is_some() => ("", "Write a message to continue it."),
            Side::Thread => (
                "Start a thread yourself",
                if git {
                    "It works on its own in a new worktree. The coordinator knows about it."
                } else {
                    "It works on its own in this folder. The coordinator knows about it."
                },
            ),
        };
        col.items_center()
            .justify_center()
            .gap_1()
            .px_8()
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(
                div()
                    .max_w(px(420.))
                    .text_center()
                    .text_color(theme.muted_foreground)
                    .child(text),
            )
            .into_any_element()
    }

    fn render_trust(&self, side: Side, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let (text, question) = self.pane(side).pending_trust.clone()?;
        let answer = |id: &'static str, label: &'static str, trust: bool| {
            let text = text.clone();
            Button::new(id).small().label(label).on_click(
                cx.listener(move |this, _, _, cx| this.start(side, text.clone(), Some(trust), cx)),
            )
        };
        let (yes, no) = (
            answer("trust-yes", "Load them", true).primary(),
            answer("trust-no", "Ignore them", false),
        );
        Some(
            v_flex()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(theme.warning)
                .child(question)
                .child(h_flex().gap_2().child(yes).child(no))
                .into_any_element(),
        )
    }

    fn render_composer(&self, side: Side, running: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let pane = self.pane(side);
        let ready = self.project.is_some() && pane.starting.is_none();
        let empty = pane.prompt.read(cx).value().trim().is_empty();
        let model = pane
            .session
            .as_ref()
            .and_then(|s| self.session_model.get(s))
            .filter(|(m, _)| !m.is_empty())
            .cloned();
        let mut tools = h_flex().gap_1().child(
            h_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                // pi's own pickers.
                .when_some(model, |el, (model, thinking)| {
                    let muted = theme.muted_foreground;
                    el.child(
                        Button::new("model")
                            .xsmall()
                            .ghost()
                            .text_color(muted)
                            .label(model.rsplit('/').next().unwrap_or(&model).to_string())
                            .tooltip("Change the model")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit(side, "/model".into(), false, cx)
                            })),
                    )
                    .child(
                        Button::new("thinking")
                            .xsmall()
                            .ghost()
                            .text_color(muted)
                            .label(if thinking.is_empty() {
                                "thinking".to_string()
                            } else {
                                thinking
                            })
                            .tooltip("Change the thinking level")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.submit(side, "/thinking".into(), false, cx)
                            })),
                    )
                }),
        );
        if running {
            if !empty {
                tools = tools.child(
                    Button::new("steer")
                        .small()
                        .ghost()
                        .label("Steer")
                        .tooltip("Send it into the current run instead of after it")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.send(side, true, window, cx)
                        })),
                );
            }
            tools = tools.child(
                Button::new("stop")
                    .small()
                    .icon(IconName::Square)
                    .tooltip("Stop (Esc)")
                    .on_click(cx.listener(move |this, _, _, cx| this.stop(side, cx))),
            );
        }
        tools = tools.child(
            Button::new("send")
                .small()
                .primary()
                .icon(IconName::ArrowUp)
                .tooltip(if running {
                    "Send after the current run (Enter)"
                } else {
                    "Send (Enter)"
                })
                .disabled(!ready || empty)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.send(side, false, window, cx)),
                ),
        );
        v_flex()
            .p_2()
            .gap_1()
            .rounded_xl()
            .border_1()
            .border_color(theme.input)
            .bg(theme.popover)
            .child(Textarea::new(&pane.prompt).appearance(false))
            .child(tools)
            .into_any_element()
    }

    // ---- rows -----------------------------------------------------------------

    fn render_row(
        &self,
        side: Side,
        ix: usize,
        view: &WeakEntity<AppView>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let pane = self.pane(side);
        let (Some(sid), Some(row)) = (&pane.session, pane.rows.get(ix)) else {
            return div().into_any_element();
        };
        let Some(t) = self.transcripts.get(sid) else {
            return div().into_any_element();
        };
        let rcx = RowCx {
            side,
            sid,
            row: ix,
            view,
        };
        let content = match row {
            Row::Work(range) => self.render_work(t, range.clone(), &rcx, cx),
            Row::Item(i) => match t.items.get(*i) {
                Some(item) => self.render_item(item, *i, &rcx, window, cx),
                None => div().into_any_element(),
            },
        };
        h_flex()
            .id(SharedString::from(format!("row-{sid}-{ix}")))
            .w_full()
            .justify_center()
            .py(px(5.))
            .child(div().w_full().max_w(px(CONTENT)).min_w_0().child(content))
            .into_any_element()
    }

    fn user_bubble(&self, text: &str, cx: &App) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .w_full()
            .justify_end()
            .py_2()
            .child(
                div()
                    .max_w(relative(0.85))
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(theme.secondary)
                    .text_color(theme.secondary_foreground)
                    .child(text.to_string()),
            )
            .into_any_element()
    }

    /// Tool calls and thoughts between two replies, as one line that opens.
    fn render_work(
        &self,
        t: &Transcript,
        range: Range<usize>,
        rcx: &RowCx,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let items = &t.items[range.clone()];
        let live = t.is_live(&range);
        // One call needs no list around it.
        let parts = items
            .iter()
            .filter(|i| matches!(i, Item::Tool { .. }) || !i.thinking().trim().is_empty())
            .count();
        if parts == 1
            && let Some((i, item)) = range
                .clone()
                .zip(items)
                .find(|(_, i)| matches!(i, Item::Tool { .. }))
        {
            return self.render_tool(item, i, rcx, cx);
        }
        if parts == 1
            && !live
            && let Some((i, thought)) = range
                .clone()
                .zip(items)
                .map(|(i, item)| (i, item.thinking()))
                .find(|(_, t)| !t.trim().is_empty())
        {
            return div()
                .text_xs()
                .child(self.render_thought(thought.trim(), i, rcx, cx))
                .into_any_element();
        }
        let key = format!("{}/w{}", rcx.sid, range.start);
        let open = self.is_open(&key, false);
        // What it's doing now says more than what it did.
        let now = items.iter().rev().find_map(|i| match i {
            Item::Tool {
                name, args, status, ..
            } if *status == ToolStatus::Running => Some(if name == "bash" {
                format!("Running {args}")
            } else {
                format!("{name} {args}")
            }),
            _ => None,
        });
        let label = match now {
            Some(now) if live => now,
            _ if live && items.iter().all(|i| matches!(i, Item::Assistant { .. })) => {
                "Thinking…".into()
            }
            _ => describe(items),
        };
        if label.is_empty() {
            return div().into_any_element();
        }
        let mut col = v_flex().w_full().child(
            h_flex()
                .id(SharedString::from(format!("{key}-head")))
                .gap_2()
                .py_0p5()
                .text_color(theme.muted_foreground)
                .when(parts > 0, |el| {
                    el.cursor_pointer()
                        .hover(|el| el.text_color(theme.foreground))
                        .on_click(rcx.toggle(&key))
                })
                .when(live, |el| el.child(Spinner::new().xsmall()))
                .child(div().min_w_0().truncate().child(label))
                .when(parts > 0, |el| el.child(chevron(open))),
        );
        if open {
            let mut inner = v_flex()
                .w_full()
                .min_w_0()
                .mt_1()
                .ml(px(5.))
                .pl_3()
                .gap_1()
                .border_l_1()
                .border_color(theme.border);
            for (i, item) in range.clone().zip(items) {
                inner = match item {
                    Item::Tool { .. } => inner.child(self.render_tool(item, i, rcx, cx)),
                    _ => {
                        let thought = item.thinking();
                        if thought.trim().is_empty() {
                            continue;
                        }
                        inner.child(self.render_thought(thought.trim(), i, rcx, cx))
                    }
                };
            }
            col = col.child(inner);
        }
        col.into_any_element()
    }

    /// What the model thought: its first words, and all of it when opened.
    fn render_thought(&self, text: &str, i: usize, rcx: &RowCx, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let key = format!("{}/h{i}", rcx.sid);
        let open = self.is_open(&key, false);
        let first = text
            .lines()
            .next()
            .unwrap_or("")
            .replace(['*', '`', '#'], "");
        v_flex()
            .w_full()
            .min_w_0()
            .text_color(theme.muted_foreground)
            .child(
                h_flex()
                    .id(SharedString::from(format!("{key}-head")))
                    .gap_2()
                    .py_0p5()
                    .cursor_pointer()
                    .hover(|el| el.text_color(theme.foreground))
                    .on_click(rcx.toggle(&key))
                    .child(Icon::new(IconName::Asterisk).xsmall())
                    .child(div().flex_none().child("Thought"))
                    .when(!open, |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .italic()
                                .child(first.trim().to_string()),
                        )
                    })
                    .child(chevron(open)),
            )
            .when(open, |el| {
                el.child(div().pl_6().pb_1().child(markdown(
                    SharedString::from(format!("{key}-text")),
                    text.to_string(),
                )))
            })
            .into_any_element()
    }

    /// One tool call: a line, and what went in and came out when opened.
    fn render_tool(&self, item: &Item, i: usize, rcx: &RowCx, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Item::Tool {
            call_id,
            name,
            args,
            input,
            status,
            output,
            patch,
            ..
        } = item
        else {
            return div().into_any_element();
        };
        let key = format!("{}/t{i}", rcx.sid);
        // `!command` was run to see its output.
        let open = self.is_open(&key, name.starts_with('!'));
        let verb = match name.as_str() {
            "bash" if *status == ToolStatus::Running => "Running".to_string(),
            "bash" => "Ran".into(),
            "read" => "Read".into(),
            "edit" => "Edited".into(),
            "write" => "Wrote".into(),
            "grep" | "find" | "glob" => "Searched".into(),
            "ls" => "Listed".into(),
            "setup" => "Setup".into(),
            other => other.into(),
        };
        let mono = theme.mono_font_family.clone();
        let counts = patch.as_deref().map(patch_counts);
        let mut col = v_flex().w_full().min_w_0().child(
            h_flex()
                .id(SharedString::from(format!("{key}-head")))
                .gap_2()
                .py_0p5()
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .hover(|el| el.text_color(theme.foreground))
                .on_click(rcx.toggle(&key))
                .child(match status {
                    ToolStatus::Running => Spinner::new().xsmall().into_any_element(),
                    ToolStatus::Failed => Icon::new(IconName::CircleX)
                        .xsmall()
                        .text_color(theme.danger)
                        .into_any_element(),
                    ToolStatus::Done => Icon::new(IconName::Check).xsmall().into_any_element(),
                })
                .child(div().flex_none().child(verb))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_family(mono.clone())
                        .child(args.clone()),
                )
                .when_some(counts, |el, (add, del)| {
                    el.child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .text_xs()
                            .child(div().text_color(theme.success).child(format!("+{add}")))
                            .child(div().text_color(theme.danger).child(format!("−{del}"))),
                    )
                })
                .child(chevron(open)),
        );
        if !open {
            return col.into_any_element();
        }
        let diff = self.tool_diffs.get(&format!("{}:{call_id}", rcx.sid));
        let mut card = v_flex()
            .w_full()
            .min_w_0()
            .mt_1()
            .mb_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.muted)
            .overflow_hidden();
        if let Some(d) = diff {
            let lines = patch.as_deref().unwrap_or("").lines().count();
            let height = (40. + lines as f32 * 21.).min(360.);
            card = card.child(Diff::new(d).h(px(height)).w_full());
        } else {
            let block = |id: &str, text: String, color: Hsla| {
                div()
                    .id(SharedString::from(format!("{key}-{id}")))
                    .w_full()
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .line_height(relative(CODE_LINE))
                    .font_family(mono.clone())
                    .text_color(color)
                    .whitespace_normal()
                    .child(text)
            };
            if !input.trim().is_empty() {
                let shown = if name == "bash" || name.starts_with('!') {
                    format!("$ {input}")
                } else {
                    input.clone()
                };
                card = card.child(block("in", shown, theme.foreground));
            }
            let out = output.trim_end();
            if !out.is_empty() {
                card = card.child(
                    block("out", out.to_string(), theme.muted_foreground)
                        .border_t_1()
                        .border_color(theme.border),
                );
            } else if *status != ToolStatus::Running {
                card = card.child(
                    div()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("No output"),
                );
            }
        }
        col = col.child(card);
        col.into_any_element()
    }

    /// A thread the coordinator started: its state now, and a way in.
    fn render_thread_card(
        &self,
        link: &ThreadLink,
        status: ToolStatus,
        output: &str,
        rcx: &RowCx,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let summary = link.id.as_ref().and_then(|id| self.summary(id));
        let (icon, title, second) = match summary {
            Some(s) => (
                self.state_icon(s, cx),
                self.session_title(s),
                match (&s.waiting, s.state) {
                    (Some(q), _) => format!("Asks: {q}"),
                    (_, SessionState::Starting) => "Starting…".into(),
                    (_, SessionState::Running) => "Working…".into(),
                    (_, SessionState::Crashed) => "Stopped unexpectedly".into(),
                    _ => s.preview.clone().unwrap_or_default(),
                },
            ),
            None => (
                match status {
                    ToolStatus::Running => Spinner::new().xsmall().into_any_element(),
                    ToolStatus::Failed => Icon::new(IconName::CircleX)
                        .xsmall()
                        .text_color(theme.danger)
                        .into_any_element(),
                    ToolStatus::Done => Icon::new(IconName::Check).xsmall().into_any_element(),
                },
                link.title.clone(),
                match status {
                    ToolStatus::Running => "Making a worktree…".into(),
                    ToolStatus::Failed => output.lines().next().unwrap_or("").to_string(),
                    ToolStatus::Done => "Closed".into(),
                },
            ),
        };
        let card = h_flex()
            .id(SharedString::from(format!(
                "thread-{}-{}",
                rcx.sid, rcx.row
            )))
            .w_full()
            .max_w(px(480.))
            .items_start()
            .px_3()
            .py_2()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(div().pt(px(2.)).child(icon))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .when(!second.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .truncate()
                                .text_color(theme.muted_foreground)
                                .child(second),
                        )
                    }),
            );
        match summary.map(|s| s.id.clone()) {
            Some(id) => card
                .cursor_pointer()
                .hover(|el| el.bg(theme.list_hover))
                .child(
                    div().flex_none().self_center().child(
                        Icon::new(IconName::ChevronRight)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    ),
                )
                .on_click(act(rcx.view, move |v, _, cx| v.open_thread(id.clone(), cx)))
                .into_any_element(),
            None => card.into_any_element(),
        }
    }

    /// A line about a message to or from another session, which opens to the
    /// whole text.
    fn render_note(
        &self,
        key: String,
        (lead, color): (&'static str, Hsla),
        link: Option<&ThreadLink>,
        text: &str,
        rcx: &RowCx,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let open = self.is_open(&key, false);
        let id = link.and_then(|l| l.id.clone());
        let known = id.as_ref().is_some_and(|id| self.summary(id).is_some());
        let mut col = v_flex().w_full().min_w_0().child(
            h_flex()
                .id(SharedString::from(format!("{key}-head")))
                .gap_2()
                .py_0p5()
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .on_click(rcx.toggle(&key))
                .child(div().flex_none().size(px(6.)).rounded_full().bg(color))
                .child(div().flex_none().child(lead))
                .when_some(link, |el, l| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("{key}-link")))
                            .min_w_0()
                            .truncate()
                            .text_color(theme.foreground)
                            .child(l.title.clone())
                            .when(known, |el| {
                                let id = id.clone().unwrap_or_default();
                                el.hover(|el| el.underline())
                                    .on_click(act(rcx.view, move |v, _, cx| {
                                        v.open_thread(id.clone(), cx)
                                    }))
                            }),
                    )
                })
                .child(chevron(open)),
        );
        if open {
            col = col.child(
                div()
                    .w_full()
                    .mt_1()
                    .ml(px(2.))
                    .pl_3()
                    .border_l_1()
                    .border_color(theme.border)
                    .text_color(theme.muted_foreground)
                    .child(markdown(
                        SharedString::from(format!("{key}-text")),
                        text.to_string(),
                    )),
            );
        }
        col.into_any_element()
    }

    fn render_item(
        &self,
        item: &Item,
        i: usize,
        rcx: &RowCx,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let sid = rcx.sid;
        let key = format!("{sid}/i{i}");
        match item {
            Item::User { text } => self.user_bubble(text, cx),
            Item::Relay {
                kind,
                from: Some(link),
                text,
            } => {
                let lead = match kind {
                    RelayKind::Failed => ("Trouble in", theme.danger),
                    RelayKind::Report => ("Result from", theme.success),
                    _ => ("Message from", theme.primary),
                };
                self.render_note(key, lead, Some(link), text, rcx, cx)
            }
            // What the coordinator asked of this thread, where your own
            // messages are, in the coordinator's name.
            Item::Relay { text, .. } => {
                let long = text.lines().count() > 8 || text.len() > 600;
                let open = self.is_open(&key, !long);
                h_flex()
                    .w_full()
                    .justify_end()
                    .py_2()
                    .child(
                        v_flex()
                            .id(SharedString::from(key.clone()))
                            .max_w(relative(0.9))
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .gap_1()
                            .rounded_lg()
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                h_flex()
                                    .gap_1()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(Icon::new(IconName::Bot).xsmall())
                                    .child("From the coordinator"),
                            )
                            .child({
                                let view = markdown(
                                    SharedString::from(format!("{key}-text")),
                                    text.clone(),
                                );
                                if open { view } else { view.max_lines(6) }
                            })
                            .when(long, |el| {
                                el.cursor_pointer().on_click(rcx.toggle(&key)).child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(if open { "Show less" } else { "Show all" }),
                                )
                            }),
                    )
                    .into_any_element()
            }
            Item::Assistant { error, .. } => {
                let text = item.text();
                v_flex()
                    .w_full()
                    .gap_2()
                    .when(!text.is_empty(), |el| {
                        el.child(markdown(SharedString::from(format!("md-{sid}-{i}")), text))
                    })
                    .when_some(error.clone(), |el, e| {
                        el.child(div().text_color(theme.danger).child(e))
                    })
                    .into_any_element()
            }
            Item::Tool {
                name,
                thread: Some(link),
                status,
                output,
                ..
            } => {
                if name == "spawn_thread" {
                    return self.render_thread_card(link, *status, output, rcx, cx);
                }
                let lead = match status {
                    ToolStatus::Failed => ("Couldn't reach", theme.danger),
                    ToolStatus::Running => ("Writing to", theme.muted_foreground),
                    ToolStatus::Done => ("Wrote to", theme.muted_foreground),
                };
                let text = if *status == ToolStatus::Failed {
                    format!("{output}\n\n{}", link.text)
                } else {
                    link.text.clone()
                };
                self.render_note(key, lead, Some(link), &text, rcx, cx)
            }
            Item::Tool { .. } => self.render_tool(item, i, rcx, cx),
            Item::Prompt { .. } => self.render_question(item, rcx, cx),
            Item::Notice { level, text } => div()
                .text_color(match level {
                    Level::Info => theme.muted_foreground,
                    Level::Warning => theme.warning,
                    Level::Error => theme.danger,
                })
                .child(text.clone())
                .into_any_element(),
            Item::Output { lines } => {
                let (inner, _) = surface::framed(lines);
                div()
                    .id(SharedString::from(format!("output-{sid}-{i}")))
                    .w_full()
                    .overflow_x_scroll()
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.border)
                    .child(surface::draw(
                        format!("lines-{sid}-{i}"),
                        inner,
                        None,
                        window,
                        cx,
                    ))
                    .into_any_element()
            }
        }
    }

    /// An extension's question in RPC mode, where pi can't draw it.
    fn render_question(&self, item: &Item, rcx: &RowCx, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Item::Prompt {
            id,
            method,
            title,
            message,
            options,
            answer,
        } = item
        else {
            return div().into_any_element();
        };
        let card = v_flex()
            .gap_2()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(theme.warning)
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title.clone()))
            .when_some(message.clone(), |el, m| el.child(m));
        if let Some(a) = answer {
            return card
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(format!("You answered: {a}")),
                )
                .into_any_element();
        }
        let reply = |label: String, response: serde_json::Value, n: &str| {
            let (sid, pid, shown) = (rcx.sid.to_string(), id.clone(), label.clone());
            Button::new(SharedString::from(format!("{id}-{n}")))
                .small()
                .label(label)
                .on_click(act(rcx.view, move |v, _, cx| {
                    v.answer_prompt(
                        sid.clone(),
                        pid.clone(),
                        response.clone(),
                        shown.clone(),
                        cx,
                    )
                }))
        };
        let mut buttons = h_flex().gap_2().flex_wrap();
        let mut input_row = None;
        match method.as_str() {
            "confirm" => {
                buttons = buttons
                    .child(reply("Yes".into(), json!({"confirmed": true}), "yes").primary())
                    .child(reply("No".into(), json!({"confirmed": false}), "no"));
            }
            "select" => {
                for (n, o) in options.iter().enumerate() {
                    let b = reply(o.clone(), json!({"value": o}), &n.to_string());
                    buttons = buttons.child(if n == 0 { b.primary() } else { b });
                }
            }
            _ => {
                if let Some(input) = self.prompt_inputs.get(id) {
                    input_row = Some(Input::new(input));
                    let (sid, pid, input) = (rcx.sid.to_string(), id.clone(), input.clone());
                    buttons = buttons.child(
                        Button::new(SharedString::from(format!("{id}-send")))
                            .small()
                            .primary()
                            .label("Answer")
                            .on_click(act(rcx.view, move |v, _, cx| {
                                let text = input.read(cx).value().to_string();
                                let response = json!({"value": text.clone()});
                                v.answer_prompt(sid.clone(), pid.clone(), response, text, cx)
                            })),
                    );
                }
            }
        }
        card.children(input_row)
            .child(buttons.child(reply("Cancel".into(), json!({"cancelled": true}), "cancel")))
            .into_any_element()
    }
}
