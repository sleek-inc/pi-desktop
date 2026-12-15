//! Pi Desktop: hosts, projects and sessions of remote `pi --rc` supervisors.

mod app;
mod config;
mod links;
mod surface;
mod transcript;

use gpui_kit::*;

actions!(pi_desktop, [Quit]);

fn main() {
    // The relay client runs on tokio; GPUI keeps its own executor.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("pi-client")
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    // pidesktop:// links: one on the command line (Linux and Windows open the
    // app with it), more from the OS while running (macOS).
    let (links_tx, links_rx) = tokio::sync::mpsc::unbounded_channel();
    for arg in std::env::args()
        .skip(1)
        .filter(|a| a.starts_with("pidesktop://"))
    {
        let _ = links_tx.send(arg);
    }
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_open_urls(move |urls| {
        for u in urls {
            let _ = links_tx.send(u);
        }
    });
    let mut links_rx = Some(links_rx);
    app.run(move |cx| {
        gpui_kit::init(cx);
        // macOS has no Quit of its own without a menu bar.
        cx.on_action(|_: &Quit, cx| cx.quit());
        let quit_keys = if cfg!(target_os = "macos") {
            "cmd-q"
        } else {
            "ctrl-q"
        };
        cx.bind_keys([KeyBinding::new(quit_keys, Quit, None)]);
        cx.set_menus([Menu::new("Pi Desktop").items([MenuItem::action("Quit Pi Desktop", Quit)])]);
        // One window, so closing it ends the app everywhere.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1360.), px(860.)),
                cx,
            ))),
            // Room for the three columns at their narrowest.
            window_min_size: Some(size(px(860.), px(520.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Pi Desktop".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let links = links_rx.take().expect("one window");
        gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| app::AppView::new(handle.clone(), links, window, cx))
        })
        .detach_and_log_err(cx);
        cx.activate(true);
    });
    drop(runtime);
}
