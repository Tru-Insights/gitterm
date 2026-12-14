use gpui::*;
use gpui_component::Root;

pub fn run(terminal: gitterm_terminal::AgentTerminal) {
    gpui_kit::application().run(move |cx| {
        gpui_kit::init(cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1440.), px(900.)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("GitTerm · GPUI terminal".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx.new(|cx| {
                    let config = gitterm_terminal::TerminalConfig::default();
                    let backend = gitterm_terminal::Backend::agent_terminal(terminal, &config);
                    gitterm_terminal::TerminalView::new(backend, config, cx).with_url_opener(
                        |url| {
                            let url = url.to_owned();
                            std::thread::spawn(move || {
                                match std::process::Command::new("/usr/bin/open")
                                    .arg("--")
                                    .arg(&url)
                                    .status()
                                {
                                    Ok(status) if status.success() => {}
                                    result => {
                                        eprintln!(
                                            "[gitterm-terminal] URL opener failed: {result:?}"
                                        )
                                    }
                                }
                            });
                        },
                    )
                });
                let terminal = view.clone();
                cx.on_app_quit(move |cx| {
                    let closed =
                        terminal.update(cx, |view, _| view.backend_mut().close_for_shutdown());
                    if let Some(closed) = closed
                        && let Err(error) = closed
                            .recv_timeout(std::time::Duration::from_secs(10))
                            .map_err(|error| error.to_string())
                            .and_then(|result| result)
                    {
                        eprintln!("[gitterm-terminal] Closing standalone terminal: {error}");
                    }
                    std::future::ready(())
                })
                .detach();
                let focus = view.read(cx).focus_handle().clone();
                window.focus(&focus, cx);
                cx.new(|cx| Root::new(view, window, cx))
            },
        )
        .expect("open GitTerm GPUI terminal window");
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        cx.activate(true);
    });
}
