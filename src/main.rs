use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::*;

use candela_desktop::services::instance::{self, Acquire};
use candela_desktop::services::paths::Paths;
use candela_desktop::services::tray::{self, Shared, State, TrayCommand};
use candela_desktop::services::update as update_service;
use candela_desktop::ui::process_store::ProcessStore;
use candela_desktop::ui::shell::Shell;
use candela_desktop::ui::store::DashboardStore;
use candela_desktop::ui::update_store::UpdateStore;

fn window_options() -> WindowOptions {
    WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some("Candela".into()),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(120.0), px(120.0)),
            size(px(1280.0), px(820.0)),
        ))),
        window_min_size: Some(size(px(900.0), px(600.0))),
        ..Default::default()
    }
}

/// Raises the window, or opens one around the same app-scoped state.
///
/// Closing the window leaves the process running with a tray icon, so both the
/// tray and a second launch land here with no window to raise. The state is
/// shared, not rebuilt: a reopened window shows the poll that kept running, not a
/// cold start.
fn activate_or_open(
    cx: &mut App,
    store: &Entity<DashboardStore>,
    processes: &Entity<ProcessStore>,
    updates: &Entity<UpdateStore>,
) {
    store.update(cx, |store, cx| store.set_visible(true, cx));
    processes.update(cx, |processes, cx| processes.set_visible(true, cx));

    if let Some(handle) = cx.windows().first().copied() {
        let _ = handle.update(cx, |_, window, cx| {
            window.activate_window();
            cx.activate(true);
        });
        return;
    }

    let store = store.clone();
    let processes = processes.clone();
    let updates = updates.clone();
    match gpui_kit::open_window(window_options(), cx, |window, cx| {
        cx.new(|cx| Shell::with_shared(window, store, processes, updates, cx))
    }) {
        Ok(_) => cx.activate(true),
        Err(error) => eprintln!("candela: could not reopen the window: {error}"),
    }
}

fn main() {
    let paths = Paths::from_env();

    // `--tray-only` starts with the icon and no window, which is what starting at
    // login should do. It also exercises the path a closed window leaves behind.
    let tray_only = std::env::args().any(|arg| arg == "--tray-only");

    let (show_tx, show_rx) = async_channel::unbounded::<()>();
    let primary: Option<instance::Primary> =
        match instance::acquire_with_notifier(&paths, move || {
            let _ = show_tx.try_send(());
        }) {
            Ok(Acquire::Primary(primary)) => Some(primary),
            Ok(Acquire::Secondary) => {
                if !instance::request_show(&paths).unwrap_or(false) {
                    eprintln!("candela: another instance is running but did not answer");
                }
                return;
            }
            Err(error) => {
                // An unusable runtime directory must not stop the app from starting.
                eprintln!("candela: {error}");
                None
            }
        };

    let state: Shared = Arc::new(Mutex::new(State::default()));

    // Started before the GPUI loop on purpose: from inside it, the item's D-Bus
    // connection opened but never owned its name, so no panel could see the icon.
    #[cfg(not(target_os = "macos"))]
    let tray = {
        let started = tray::start(state.clone()).ok();
        if started.is_none() {
            eprintln!("candela: no tray on this desktop");
        }
        started
    };

    // Closing the window must leave the app in the tray, so it cannot quit when
    // the last window goes. GPUI's Linux default is the opposite: quit on last
    // window closed. With no tray there would be no way back to a running app, so
    // in that case keep the default and let the close quit.
    //
    // macOS needs its status item after the app loop starts, so whether the tray
    // exists is not known here; macOS also defaults to Explicit, which is what a
    // menu-bar app wants.
    #[cfg(not(target_os = "macos"))]
    let quit_mode = if tray.is_some() {
        QuitMode::Explicit
    } else {
        QuitMode::LastWindowClosed
    };
    #[cfg(target_os = "macos")]
    let quit_mode = QuitMode::Explicit;

    // `AllAssets`, not `Assets`: the latter embeds a 106-icon default bundle and
    // answers `None` for everything else, which draws a blank space with no
    // warning. This app uses sidebar icons outside that bundle.
    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .with_quit_mode(quit_mode)
        .run(move |cx| {
            gpui_kit::init(cx);
            candela_desktop::ui::shell::init(cx);

            // On macOS the status item has to be created on the main thread once
            // the app loop is up, which is here.
            #[cfg(target_os = "macos")]
            let tray = match tray::start(state.clone()) {
                Ok(tray) => Some(tray),
                Err(error) => {
                    eprintln!("candela: {error}");
                    None
                }
            };
            #[cfg(not(target_os = "macos"))]
            let tray = tray;

            // Application scope on purpose: the tray has to report and control
            // these runtimes after its window is closed.
            let store = cx.new(DashboardStore::new);
            store.update(cx, |store, cx| store.start(cx));

            let processes = Shell::process_store(&store, cx);
            processes.update(cx, |processes, cx| {
                processes.detect(cx);
                processes.start_polling(cx);
            });

            let updates = cx.new(UpdateStore::new);
            updates.update(cx, |updates, cx| updates.check(cx));

            // A tray-only start with no tray would leave nothing to click, so the
            // window opens instead of hiding the whole app.
            if tray_only && tray.is_some() {
                store.update(cx, |store, cx| store.set_visible(false, cx));
                processes.update(cx, |processes, cx| processes.set_visible(false, cx));
                eprintln!("candela: started without a window; the tray shows it");
            } else {
                activate_or_open(cx, &store, &processes, &updates);
            }

            let visibility_store = store.clone();
            let visibility_processes = processes.clone();
            cx.on_window_closed(move |cx, _| {
                if cx.windows().is_empty() {
                    visibility_store.update(cx, |store, cx| store.set_visible(false, cx));
                    visibility_processes.update(cx, |processes, cx| {
                        processes.set_visible(false, cx);
                    });
                }
            })
            .detach();

            if let Some(primary) = primary {
                let show_store = store.clone();
                let show_processes = processes.clone();
                let show_updates = updates.clone();
                cx.spawn(async move |cx| {
                    while show_rx.recv().await.is_ok() {
                        if primary.take_show_requests() > 0 {
                            cx.update(|cx| {
                                activate_or_open(cx, &show_store, &show_processes, &show_updates)
                            });
                        }
                    }
                })
                .detach();
            }

            if let Some(tray) = tray.map(Rc::new) {
                // Fill the menu immediately so a tray-only start has entries right away,
                // then keep it synced reactively as runtime or update state changes.
                tray.set_state(tray_state(&processes, &updates, cx));

                let tray_for_processes = tray.clone();
                let updates_for_processes = updates.clone();
                cx.observe(&processes, move |processes, cx| {
                    let state = State {
                        rows: processes.read(cx).rows().into_iter().cloned().collect(),
                        update: updates_for_processes
                            .read(cx)
                            .available()
                            .map(str::to_owned),
                    };
                    tray_for_processes.set_state(state);
                })
                .detach();

                let tray_for_updates = tray.clone();
                let processes_for_updates = processes.clone();
                cx.observe(&updates, move |updates, cx| {
                    let state = State {
                        rows: processes_for_updates
                            .read(cx)
                            .rows()
                            .into_iter()
                            .cloned()
                            .collect(),
                        update: updates.read(cx).available().map(str::to_owned),
                    };
                    tray_for_updates.set_state(state);
                })
                .detach();

                let tray_commands = tray.commands.clone();
                let cmd_store = store.clone();
                let cmd_processes = processes.clone();
                let cmd_updates = updates.clone();
                cx.spawn(async move |cx| {
                    let _tray = tray;
                    while let Ok(command) = tray_commands.recv().await {
                        match command {
                            TrayCommand::Show => cx.update(|cx| {
                                activate_or_open(cx, &cmd_store, &cmd_processes, &cmd_updates)
                            }),
                            TrayCommand::StartAll => {
                                cmd_processes.update(cx, |processes, cx| processes.start_all(cx));
                            }
                            TrayCommand::StopAll => {
                                cmd_processes.update(cx, |processes, cx| processes.stop_all(cx));
                            }
                            TrayCommand::Update => {
                                if update_service::install_channel().can_self_upgrade() {
                                    cmd_processes
                                        .update(cx, |processes, cx| processes.stop_all(cx));
                                    cx.spawn(async move |cx| {
                                        // Let the runtimes shut down before brew
                                        // replaces the files they run from.
                                        cx.background_executor()
                                            .timer(Duration::from_millis(600))
                                            .await;
                                        let paths = Paths::from_env();
                                        let outcome = cx
                                            .background_executor()
                                            .spawn(
                                                async move { update_service::upgrade_cask(&paths) },
                                            )
                                            .await;
                                        match outcome {
                                            Ok(()) => eprintln!(
                                                "candela: upgraded; restart to run the new version"
                                            ),
                                            Err(error) => {
                                                eprintln!("candela: update failed: {error}")
                                            }
                                        }
                                    })
                                    .detach();
                                } else {
                                    eprintln!(
                                        "candela: an update is available. {}",
                                        update_service::install_channel().instructions()
                                    );
                                }
                            }
                            TrayCommand::Quit => {
                                // Stop the runtimes before leaving, as the
                                // Flutter tray did: a proxy left running
                                // would outlive the window that shows it.
                                cmd_processes.update(cx, |processes, cx| processes.stop_all(cx));
                                cx.background_executor()
                                    .timer(Duration::from_millis(600))
                                    .await;
                                cx.update(|cx| cx.quit());
                                return;
                            }
                        }
                    }
                })
                .detach();
            }
        });
}

fn tray_state(processes: &Entity<ProcessStore>, updates: &Entity<UpdateStore>, cx: &App) -> State {
    State {
        rows: processes.read(cx).rows().into_iter().cloned().collect(),
        update: updates.read(cx).available().map(str::to_owned),
    }
}
