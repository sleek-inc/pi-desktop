//! Pi Desktop: hosts, projects and sessions of remote `pi --rc` supervisors.

mod app;
mod config;
mod transcript;

use gpui_kit::*;

fn main() {
    // The relay client runs on tokio; GPUI keeps its own executor.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("pi-client")
        .build()
        .expect("tokio runtime");
    let handle = runtime.handle().clone();

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1200.), px(780.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Pi Desktop".into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| app::AppView::new(handle.clone(), window, cx))
            })
            .detach_and_log_err(cx);
        });
    drop(runtime);
}
