//! The first column: the folders of each host as pinned projects.

use super::*;

/// A stable color per project, so you find it without reading.
fn tint(name: &str, theme: &gpui_kit::component::Theme) -> Hsla {
    let colors = [
        theme.blue,
        theme.green,
        theme.magenta,
        theme.yellow,
        theme.cyan,
        theme.red,
    ];
    let hash = name
        .bytes()
        .fold(7usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize));
    colors[hash % colors.len()]
}

impl AppView {
    pub(super) fn project_icon(&self, name: &str, cx: &App) -> Icon {
        Icon::new(IconName::Folder)
            .small()
            .text_color(tint(name, cx.theme()))
    }

    pub(super) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let one_host = self.hosts.len() < 2;
        let mut list = v_flex()
            .id("projects")
            .flex_1()
            .min_h_0()
            .px_2()
            .pb_2()
            .gap_0p5()
            .overflow_y_scroll();
        for h in &self.hosts {
            let name = h.name.clone().unwrap_or_else(|| h.host_id.clone());
            list = list.child(
                h_flex()
                    .px_2()
                    .pt_3()
                    .pb_1()
                    .gap_1()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().min_w_0().truncate().child(if one_host {
                        "Pinned".to_string()
                    } else {
                        name
                    }))
                    .when(!h.online, |el| {
                        el.child(div().flex_none().child("· offline"))
                    }),
            );
            for p in self.projects.get(&h.host_id).into_iter().flatten() {
                list = list.child(self.render_project(&h.host_id, p, cx));
            }
            if h.online && !self.projects.contains_key(&h.host_id) {
                list = list.child(div().px_2().child(Spinner::new().small()));
            }
        }

        let (conn, color) = match &self.conn {
            ConnState::Connected => ("Connected", theme.success),
            ConnState::Connecting => ("Connecting…", theme.warning),
            ConnState::Offline(_) => ("Offline", theme.danger),
        };
        let host = self
            .hosts
            .iter()
            .find(|h| Some(&h.host_id) == self.host.as_ref())
            .and_then(|h| h.name.clone());
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(list)
            .child(
                h_flex()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.sidebar_border)
                    .child(div().flex_none().size(px(8.)).rounded_full().bg(color))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(match (&self.conn, host) {
                                (ConnState::Connected, Some(h)) => h,
                                _ => conn.to_string(),
                            }),
                    )
                    .child(
                        Button::new("add-host")
                            .ghost()
                            .small()
                            .icon(IconName::Plus)
                            .tooltip("Pair a host")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pairing_open = true;
                                this.notice = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_project(&self, host: &str, p: &ProjectInfo, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let active = self.host.as_deref() == Some(host) && self.project.as_ref() == Some(&p.id);
        let unread = self
            .sessions
            .get(&list_key(host, &p.id))
            .is_some_and(|l| l.iter().any(|s| self.unread.contains(&s.id)));
        let dot = |color: Hsla| div().flex_none().size(px(7.)).rounded_full().bg(color);
        let (host, id) = (host.to_string(), p.id.clone());
        h_flex()
            .id(SharedString::from(format!("project-{host}-{}", p.id)))
            .px_2()
            .py_1p5()
            .gap_2()
            .rounded_md()
            .cursor_pointer()
            .when(active, |el| {
                el.bg(theme.sidebar_accent)
                    .text_color(theme.sidebar_accent_foreground)
            })
            .hover(|el| el.bg(theme.sidebar_accent))
            .child(self.project_icon(&p.name, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(unread, |el| el.font_weight(FontWeight::SEMIBOLD))
                    .child(p.name.clone()),
            )
            .map(|el| {
                if p.waiting > 0 {
                    el.child(dot(theme.warning))
                } else if p.working > 0 {
                    el.child(Spinner::new().xsmall().color(theme.muted_foreground))
                } else if unread {
                    el.child(dot(theme.primary))
                } else {
                    el
                }
            })
            .on_click(
                cx.listener(move |this, _, _, cx| {
                    this.select_project(host.clone(), id.clone(), cx)
                }),
            )
            .into_any_element()
    }
}
