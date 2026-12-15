//! The third column: the project's threads, grouped by what they need, or one
//! of them.

use super::*;
use gpui_kit::component::scroll::ScrollableElement as _;

/// "now", "5m", "3h", "2d".
pub(super) fn ago(ms: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    match now.saturating_sub(ms) / 60_000 {
        0 => "now".into(),
        m @ 1..60 => format!("{m}m"),
        m @ 60..2880 => format!("{}h", m / 60),
        m => format!("{}d", m / 1440),
    }
}

/// From a pi that ran without `pi --rc`.
fn is_earlier(s: &SessionSummary) -> bool {
    s.head_seq == 0 && s.branch.is_none() && s.state == SessionState::Stopped
}

impl AppView {
    /// Working, needing an answer, crashed, unread or idle.
    pub(super) fn state_icon(&self, s: &SessionSummary, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let dot = |fill: Option<Hsla>, line: Hsla| {
            div()
                .size(px(9.))
                .rounded_full()
                .border_1()
                .border_color(line)
                .when_some(fill, |el, c| el.bg(c))
                .into_any_element()
        };
        let icon = if s.waiting.is_some() {
            dot(Some(theme.warning), theme.warning)
        } else {
            match s.state {
                SessionState::Running | SessionState::Starting => Spinner::new()
                    .xsmall()
                    .color(theme.primary)
                    .into_any_element(),
                SessionState::Crashed => dot(Some(theme.danger), theme.danger),
                _ if self.unread.contains(&s.id) => dot(Some(theme.primary), theme.primary),
                _ => dot(None, theme.muted_foreground),
            }
        };
        h_flex()
            .flex_none()
            .size(px(16.))
            .justify_center()
            .child(icon)
            .into_any_element()
    }

    pub(super) fn render_right(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.right {
            Right::List => self.render_threads(cx),
            Right::Thread => self.render_thread(window, cx),
        }
    }

    fn hide_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("hide-threads")
            .ghost()
            .small()
            .icon(IconName::PanelRight)
            .tooltip("Hide threads")
            .on_click(cx.listener(|this, _, _, cx| {
                this.right_open = false;
                cx.notify();
            }))
    }

    fn render_threads(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let query = self.thread_search.read(cx).value().trim().to_lowercase();
        let mut groups: [(&str, Vec<&SessionSummary>); 4] = [
            ("Needs you", vec![]),
            ("Working", vec![]),
            ("Idle", vec![]),
            ("Earlier in pi", vec![]),
        ];
        let mut threads: Vec<&SessionSummary> = self
            .project_sessions()
            .iter()
            .filter(|s| s.role == SessionRole::Thread)
            .collect();
        let none = threads.is_empty();
        threads.sort_by_key(|s| std::cmp::Reverse(s.modified));
        for s in threads {
            let text = format!(
                "{} {} {}",
                self.session_title(s),
                s.preview.as_deref().unwrap_or(""),
                s.branch.as_deref().unwrap_or("")
            );
            if !query.is_empty() && !text.to_lowercase().contains(&query) {
                continue;
            }
            let group = if s.waiting.is_some() || s.state == SessionState::Crashed {
                0
            } else if matches!(s.state, SessionState::Running | SessionState::Starting) {
                1
            } else if is_earlier(s) {
                3
            } else {
                2
            };
            groups[group].1.push(s);
        }

        let mut list = v_flex().px_2().pb_4().gap_0p5();
        if none {
            list = list.child(
                div()
                    .px_2()
                    .pt_6()
                    .text_color(theme.muted_foreground)
                    .child("No threads yet. The coordinator starts one for each piece of work you give it, or start one yourself with the plus above."),
            );
        }
        for (i, (name, sessions)) in groups.into_iter().enumerate() {
            if sessions.is_empty() {
                continue;
            }
            let folds = i == 3;
            let open = !folds || self.show_earlier || !query.is_empty();
            list = list.child(
                h_flex()
                    .id(SharedString::from(format!("group-{i}")))
                    .px_2()
                    .pt_4()
                    .pb_1()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{name} · {}", sessions.len()))
                    .when(folds, |el| {
                        el.cursor_pointer()
                            .child(
                                Icon::new(if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .xsmall(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_earlier = !this.show_earlier;
                                cx.notify();
                            }))
                    }),
            );
            if open {
                for s in sessions {
                    list = list.child(self.render_thread_row(s, cx));
                }
            }
        }

        v_flex()
            .size_full()
            .border_l_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_none()
                    .h(px(HEADER))
                    .px_3()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .pl_1()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Threads"),
                    )
                    .child(
                        Button::new("new-thread")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("Start a thread yourself")
                            .disabled(self.project.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.new_thread(cx))),
                    )
                    .child(self.hide_button(cx)),
            )
            .child(
                div().flex_none().px_3().pt_3().child(
                    Input::new(&self.thread_search)
                        .small()
                        .prefix(Icon::new(IconName::Search).xsmall()),
                ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(div().size_full().overflow_y_scrollbar().child(list)),
            )
            .into_any_element()
    }

    fn render_thread_row(&self, s: &SessionSummary, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let id = s.id.clone();
        let unread = self.unread.contains(&s.id);
        let (second, color) = match (&s.waiting, s.state) {
            (Some(q), _) => (Some(format!("Asks: {q}")), theme.warning),
            (_, SessionState::Crashed) => (
                Some("Stopped unexpectedly. Write to it to continue.".into()),
                theme.danger,
            ),
            _ => (
                s.preview.clone().or_else(|| s.first_message.clone()),
                theme.muted_foreground,
            ),
        };
        h_flex()
            .id(SharedString::from(format!("session-{}", s.id)))
            .items_start()
            .p_2()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .hover(|el| el.bg(theme.list_hover))
            .child(div().pt(px(2.)).child(self.state_icon(s, cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .when(unread, |el| el.font_weight(FontWeight::SEMIBOLD))
                                    .child(self.session_title(s)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(ago(s.modified)),
                            ),
                    )
                    .when_some(second, |el, text| {
                        el.child(
                            div()
                                .w_full()
                                .truncate()
                                .text_color(color)
                                .child(text.replace('\n', " ")),
                        )
                    }),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.open_thread(id.clone(), cx)))
            .into_any_element()
    }

    fn render_thread(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let summary = self
            .pane(Side::Thread)
            .session
            .as_ref()
            .and_then(|id| self.summary(id))
            .cloned();
        let header = h_flex()
            .flex_none()
            .h(px(HEADER))
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("back")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .tooltip("All threads")
                    .on_click(cx.listener(|this, _, _, cx| this.show_threads(cx))),
            )
            .children(summary.as_ref().map(|s| self.state_icon(s, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(match &summary {
                        Some(s) => self.session_title(s),
                        None => "New thread".into(),
                    }),
            )
            .when_some(summary.filter(|s| s.branch.is_some()), |el, s| {
                let branch = s.branch.unwrap_or_default();
                el.child(
                    Button::new("changes")
                        .small()
                        .ghost()
                        .label("Changes")
                        .icon(IconName::FileText)
                        .tooltip(branch)
                        .loading(self.finishing)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_changes(s.id.clone(), window, cx)
                        })),
                )
            })
            .child(self.hide_button(cx));
        let body = self.render_pane(Side::Thread, window, cx);
        v_flex()
            .size_full()
            .border_l_1()
            .border_color(theme.border)
            .child(header)
            .child(body)
            .into_any_element()
    }
}
