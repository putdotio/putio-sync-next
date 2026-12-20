#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

use rune::{
    App, AppHandle, AppSpec, Cx, El, FileDialogOptions, Key, KeyEvent, Tray, TrayEvent, TrayIcon,
    TrayItem, TraySpec, Tx, col, row, text, tok,
};
use url::Url;

#[cfg(test)]
mod tests;

const ID: &str = "org.example.sync-rune-probe";
const SIZE: (f32, f32) = (420.0, 400.0);

#[derive(Default)]
struct Status {
    folder: Option<PathBuf>,
    feedback: &'static str,
    stop_requested: bool,
    tray_missing: bool,
}

fn link(input: &str) -> &'static str {
    let Ok(url) = Url::parse(input.trim()) else {
        return "Paste an HTTP link or magnet";
    };
    match url.scheme() {
        "https" | "http" if url.host().is_some() => "Web link received",
        "magnet"
            if url.query_pairs().any(|(key, value)| {
                key == "xt"
                    && value.strip_prefix("urn:btih:").is_some_and(|hash| {
                        hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
            }) =>
        {
            "Magnet received"
        }
        _ => "Paste an HTTP link or magnet",
    }
}

fn files(paths: &[PathBuf]) -> &'static str {
    match paths {
        [path] if path.is_file() => "Local file received",
        _ => "Drop one local file",
    }
}

fn quit(state: &mut Status, tx: &mut Tx, stop: bool) {
    state.stop_requested = stop;
    tx.quit();
}

fn button(key: &'static str, label: &'static str, press: fn(&mut Status, &mut Tx)) -> El {
    let t = tok::theme(false);
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .focus_ring(2.0, 2.0, t.text)
        .press_on_return()
        .h(36.0)
        .center()
        .fill(t.card)
        .border(1.0, t.card_border)
        .radius(8.0)
        .hover(t.hover)
        .on_press(press)
        .child(text(label).font(tok::type_::LABEL).color(t.text))
}

fn view(state: &Status, _: &mut Cx<Status>) -> El {
    let t = tok::theme(false);
    let folder = state
        .folder
        .as_deref()
        .map(|path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| "No folder selected".into());
    col()
        .key("activity")
        .fill(t.bg)
        .px(20.0)
        .py(20.0)
        .gap(10.0)
        .on_drop_files(|s: &mut Status, paths, _| s.feedback = files(paths))
        .on_drop_text(|s: &mut Status, value, _| s.feedback = link(value))
        .child(
            text("Downloading 2 files")
                .font(tok::type_::TITLE)
                .color(t.text),
        )
        .child(text("Northbound.mkv · 952 MB of 1.4 GB").color(t.text_secondary))
        .child(text(folder).key("folder").color(t.text))
        .child(button("choose", "Choose folder", |_, tx| {
            tx.open_folder(FileDialogOptions::default(), |s: &mut Status, answer, _| {
                s.feedback = match answer {
                    Ok(Some(path)) if path.is_dir() => {
                        s.folder = Some(path);
                        "Folder selected"
                    }
                    Ok(None) => "Selection cancelled",
                    _ => "Folder unavailable",
                };
            });
        }))
        .child(button("paste", "Paste link or magnet", |_, tx| {
            tx.read_clipboard(|s: &mut Status, content, _| s.feedback = link(content.text()));
        }))
        .child(
            text(if state.feedback.is_empty() {
                "Drop a file or link here"
            } else {
                state.feedback
            })
            .key("feedback")
            .role("status")
            .color(t.text),
        )
        .child(button("close", "Close window", |_, tx| tx.close_window()))
        .child(button("quit", "Quit Desktop", |s, tx| quit(s, tx, false)))
        .child(button("stop", "Stop Syncing & Quit", |s, tx| {
            quit(s, tx, true)
        }))
}

fn app() -> App<Status> {
    App::new(AppSpec {
        on_key: Some(|s: &mut Status, ev: &KeyEvent, tx: &mut Tx| {
            match ev.key {
                Key::Command('w') => tx.close_window(),
                Key::Command('q') => quit(s, tx, false),
                _ => return false,
            }
            true
        }),
        ..AppSpec::new("Sync Rune Probe", SIZE, Status::default, view)
    })
    .on_close(|state, tx| {
        if state.tray_missing {
            tx.quit();
        }
    })
}

fn show(handle: &AppHandle<Status>, token: Option<String>) {
    if let Some(token) = token {
        handle.activate(token);
    } else {
        handle.open();
    }
    handle.update(|_, tx| tx.focus("choose", true));
}

fn dispatch(handle: &AppHandle<Status>, event: TrayEvent) {
    match event {
        TrayEvent::Activate { token } => show(handle, token),
        TrayEvent::HostChanged(shown) => {
            handle.update(move |s, _| s.tray_missing = !shown);
            if !shown {
                show(handle, None);
            }
        }
        TrayEvent::FilesDropped(paths) => {
            handle.update(move |s, _| s.feedback = files(&paths));
            show(handle, None);
        }
        TrayEvent::Menu(id) => match id.as_str() {
            "open" => show(handle, None),
            "quit" | "stop" => handle.update(move |s, tx| quit(s, tx, id == "stop")),
            _ => {}
        },
        _ => {}
    }
}

fn tray_spec() -> TraySpec {
    let icon = TrayIcon::rgba(16, 16, [35, 90, 180, 255].repeat(256)).template(true);
    TraySpec::new(ID, "Sync Rune Probe", icon)
        .accept_file_drops(cfg!(target_os = "macos"))
        .menu(vec![
            TrayItem::action("open", "Show Activity"),
            TrayItem::action("quit", "Quit Desktop"),
            TrayItem::action("stop", "Stop Syncing & Quit"),
        ])
}

fn main() {
    #[cfg(windows)]
    {
        use rune_update::win_install::{ProductSpec, run_if_asked_with_product};
        run_if_asked_with_product(
            || {
                Some(ProductSpec::new(
                    "Sync Rune Probe",
                    ID,
                    "sync-rune-probe.exe",
                    env!("CARGO_PKG_VERSION"),
                ))
            },
            || None,
        );
    }
    let app = app();
    if rune::is_headless() {
        return app.run();
    }
    let handle = app.handle();
    match Tray::new(tray_spec(), move |event| dispatch(&handle, event)) {
        Ok(tray) => {
            if tray.host_shown() == Some(false) {
                dispatch(&app.handle(), TrayEvent::HostChanged(false));
            }
            app.accessory().windowless().run();
            drop(tray);
        }
        Err(err) => {
            eprintln!("Tray unavailable: {err}");
            app.run();
        }
    }
}
