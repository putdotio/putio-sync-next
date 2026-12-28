#![forbid(unsafe_code)]

use rune::{
    App, AppSpec, Color, Cx, El, Icon, Key, KeyEvent, TextStyle, Tx, col, el, icon, row, text, tok,
};

const SIZE: (f32, f32) = (448.0, 348.0);
const DOWNLOAD: Icon = Icon {
    name: "download",
    view: 24.0,
    body: r#"<path d="M12 3v12m-5-5 5 5 5-5M4 16v4h16v-4" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
const FOLDER: Icon = Icon {
    name: "folder",
    view: 24.0,
    body: r#"<path d="M2 6q0-2 2-2h6l3 3h7q2 0 2 2v9q0 2-2 2H4q-2 0-2-2ZM2 10h20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linejoin="round"/>"#,
};
const MOVIE: Icon = Icon {
    name: "movie",
    view: 24.0,
    body: r#"<rect x="2" y="4" width="20" height="16" rx="3" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M10 8l6 4-6 4Z" fill="currentColor"/>"#,
};

#[derive(Default, Clone, Copy, Debug, PartialEq)]
enum Page {
    #[default]
    Welcome,
    Confirm,
    Activity,
    Tray,
    Stop,
}

#[derive(Default)]
struct Preview {
    page: Page,
    paused: bool,
    disconnected: bool,
    dark: Option<bool>,
    stop_requested: bool,
}

impl Preview {
    fn show(&mut self, page: Page, tx: &mut Tx) {
        self.page = page;
        tx.focus(
            match page {
                Page::Welcome => "choose",
                Page::Confirm => "start",
                Page::Activity => "transport",
                Page::Tray => "open",
                Page::Stop => "cancel",
            },
            true,
        );
    }

    fn status(&self) -> &'static str {
        if self.disconnected {
            "Drive disconnected"
        } else if self.paused {
            "Downloads paused"
        } else {
            "Downloading 2 files"
        }
    }
}

fn action(
    key: &'static str,
    label: &'static str,
    press: impl Fn(&mut Preview, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .focus_ring(2.0, 2.0, Color::srgb(0x438afa))
        .press_on_return()
        .h(30.0)
        .px(12.0)
        .center_y()
        .radius(7.0)
        .on_press(press)
}

fn button(
    t: tok::Theme,
    key: &'static str,
    label: &'static str,
    press: impl Fn(&mut Preview, &mut Tx) + 'static,
) -> El {
    action(key, label, press)
        .center()
        .fill(t.card)
        .border(1.0, t.card_border)
        .hover(t.hover)
        .child(
            text(label)
                .font(tok::type_::TITLE)
                .color(t.text)
                .a11y_hidden(),
        )
}

fn primary(
    t: tok::Theme,
    key: &'static str,
    label: &'static str,
    press: fn(&mut Preview, &mut Tx),
) -> El {
    action(key, label, press)
        .center()
        .fill(t.text)
        .hover(t.text.alpha(0.85))
        .child(
            text(label)
                .font(tok::type_::TITLE)
                .color(t.bg)
                .a11y_hidden(),
        )
}

fn heading(t: tok::Theme, title: &'static str, detail: &'static str) -> El {
    col()
        .gap(4.0)
        .child(
            text(title)
                .role("status")
                .font(TextStyle::new(20.0, 650.0))
                .color(t.text),
        )
        .child(text(detail).font(tok::type_::BODY).color(t.text_secondary))
}

fn folder(t: tok::Theme, label: &'static str, path: &'static str) -> El {
    row()
        .center_y()
        .h(48.0)
        .px(14.0)
        .gap(10.0)
        .child(icon(&FOLDER, 19.0).color(t.text_secondary))
        .child(
            text(label)
                .w(112.0)
                .font(tok::type_::BODY)
                .color(t.text_secondary),
        )
        .child(text(path).font(tok::type_::TITLE).color(t.text))
}

fn panel(t: tok::Theme) -> El {
    col().fill(t.card).border(1.0, t.card_border).radius(11.0)
}

fn setup(t: tok::Theme, confirm: bool) -> El {
    let (title, detail, note) = if confirm {
        (
            "Confirm folders",
            "2 files  ·  2.2 GB to download",
            "Local changes won’t upload to put.io.",
        )
    } else {
        (
            "Download from put.io",
            "Keep a copy of Films on this computer.",
            "Download only. New files in Films download automatically.",
        )
    };
    let actions = if confirm {
        row()
            .center_y()
            .justify_between()
            .child(button(t, "back", "Back", |s, tx| s.show(Page::Welcome, tx)))
            .child(primary(t, "start", "Start downloads", |s, tx| {
                s.show(Page::Activity, tx)
            }))
    } else {
        row()
            .child(el().grow(1.0))
            .child(primary(t, "choose", "Use these folders", |s, tx| {
                s.show(Page::Confirm, tx)
            }))
    };
    col()
        .grow(1.0)
        .justify_between()
        .child(heading(t, title, detail))
        .child(
            panel(t)
                .child(folder(t, "From put.io", "Films"))
                .child(el().h(1.0).fill(t.separator))
                .child(folder(t, "To this computer", "Downloads/Films")),
        )
        .child(text(note).font(tok::type_::LABEL).color(t.text_secondary))
        .child(actions)
}

fn file(t: tok::Theme, name: &'static str, size: &'static str, progress: f32, tint: Color) -> El {
    row()
        .center_y()
        .gap(12.0)
        .h(72.0)
        .px(14.0)
        .child(icon(&MOVIE, 22.0).color(t.text_secondary))
        .child(
            col()
                .grow(1.0)
                .gap(7.0)
                .child(
                    row()
                        .justify_between()
                        .center_y()
                        .child(text(name).font(tok::type_::TITLE).color(t.text))
                        .child(text(size).font(tok::type_::LABEL).color(t.text_secondary)),
                )
                .child(
                    el().h(5.0)
                        .radius(3.0)
                        .fill(t.control_track)
                        .child(el().w_frac(progress).h(5.0).radius(3.0).fill(tint)),
                ),
        )
}

fn transport_label(s: &Preview) -> &'static str {
    if s.disconnected {
        "Reconnect"
    } else if s.paused {
        "Resume"
    } else {
        "Pause"
    }
}

fn transport(s: &mut Preview, _: &mut Tx) {
    if s.disconnected {
        s.disconnected = false;
    } else {
        s.paused = !s.paused;
    }
}

fn activity(t: tok::Theme, s: &Preview) -> El {
    let (detail, tint) = if s.disconnected {
        (
            "Reconnect the drive with Downloads/Films.",
            Color::srgb(0xd58a22),
        )
    } else if s.paused {
        ("Films  →  Downloads/Films", t.text_secondary)
    } else {
        ("Films  →  Downloads/Films", Color::srgb(0x3784e8))
    };
    let mut footer = row()
        .center_y()
        .gap(8.0)
        .child(button(t, "tray", "Tray menu", |s, tx| {
            s.show(Page::Tray, tx)
        }))
        .child(el().grow(1.0));
    if !s.disconnected {
        footer = footer.child(button(t, "disconnect", "Disconnect drive", |s, tx| {
            s.disconnected = true;
            tx.focus("transport", true);
        }));
    }
    col()
        .grow(1.0)
        .justify_between()
        .child(
            row()
                .center_y()
                .justify_between()
                .child(heading(t, s.status(), detail))
                .child(button(t, "transport", transport_label(s), transport)),
        )
        .child(
            panel(t)
                .child(file(t, "Northbound.mkv", "952 MB of 1.4 GB", 0.68, tint))
                .child(el().h(1.0).fill(t.separator))
                .child(file(t, "Low Tide.mp4", "184 MB of 800 MB", 0.23, tint)),
        )
        .child(footer)
}

fn tray(t: tok::Theme, s: &Preview) -> El {
    let item = |key, label, press: fn(&mut Preview, &mut Tx)| {
        action(key, label, press).hover(t.hover).h(34.0).child(
            text(label)
                .font(tok::type_::BODY)
                .color(t.text)
                .a11y_hidden(),
        )
    };
    col()
        .grow(1.0)
        .justify_between()
        .child(heading(t, "Tray menu", s.status()))
        .child(
            panel(t)
                .px(8.0)
                .py(8.0)
                .gap(4.0)
                .child(item("open", "Show Activity", |s, tx| {
                    s.show(Page::Activity, tx)
                }))
                .child(item("transport", transport_label(s), transport))
                .child(el().h(1.0).fill(t.separator))
                .child(item("quit", "Quit Desktop", |_, tx| tx.quit()))
                .child(item("stop", "Stop Syncing & Quit…", |s, tx| {
                    s.show(Page::Stop, tx)
                })),
        )
        .child(
            text("Quit Desktop leaves Sync running in the background.")
                .font(tok::type_::LABEL)
                .color(t.text_secondary),
        )
}

fn view(s: &Preview, cx: &mut Cx<Preview>) -> El {
    let headless = rune::is_headless();
    if headless {
        cx.reduced_motion(true);
    }
    let dark = s.dark.unwrap_or_else(|| !headless && cx.system_dark());
    let t = tok::theme(dark);
    let content = match s.page {
        Page::Welcome | Page::Confirm => setup(t, s.page == Page::Confirm).key("setup"),
        Page::Activity => activity(t, s).key("activity"),
        Page::Tray => tray(t, s).key("menu"),
        Page::Stop => col()
            .key("stop-prompt")
            .grow(1.0)
            .center()
            .gap(24.0)
            .child(heading(
                t,
                "Stop syncing and quit?",
                "Downloads stay stopped until you start Sync again.",
            ))
            .child(
                row()
                    .gap(10.0)
                    .child(button(t, "cancel", "Cancel", |s, tx| {
                        s.show(Page::Tray, tx)
                    }))
                    .child(button(t, "confirm-stop", "Stop Syncing & Quit", |s, tx| {
                        s.stop_requested = true;
                        tx.quit();
                    })),
            ),
    };
    let title = match s.page {
        Page::Welcome | Page::Confirm => "Setup",
        Page::Activity => "Activity",
        Page::Tray | Page::Stop => "Tray",
    };
    col()
        .fill(t.bg)
        .child(
            row()
                .window_drag()
                .h(48.0)
                .center_y()
                .px(18.0)
                .gap(8.0)
                .child(
                    el().w(23.0)
                        .h(23.0)
                        .radius(6.0)
                        .center()
                        .fill(Color::srgb(0xffd641))
                        .child(icon(&DOWNLOAD, 17.0).color(Color::BLACK)),
                )
                .child(text("put.io Sync").font(tok::type_::TITLE).color(t.text))
                .child(text(title).font(tok::type_::BODY).color(t.text_secondary))
                .child(el().grow(1.0))
                .child(
                    text("Preview")
                        .font(tok::type_::LABEL)
                        .color(t.text_secondary),
                )
                .child(button(
                    t,
                    "theme",
                    if dark { "Light" } else { "Dark" },
                    move |s, _| s.dark = Some(!dark),
                )),
        )
        .child(el().h(1.0).fill(t.separator))
        .child(col().grow(1.0).px(22.0).py(22.0).child(content))
}

fn app() -> App<Preview> {
    App::new(AppSpec {
        min_size: Some(SIZE),
        on_key: Some(|s: &mut Preview, event: &KeyEvent, tx: &mut Tx| {
            match event.key {
                Key::Command('q') => tx.quit(),
                Key::Escape => match s.page {
                    Page::Confirm => s.show(Page::Welcome, tx),
                    Page::Tray => s.show(Page::Activity, tx),
                    Page::Stop => s.show(Page::Tray, tx),
                    _ => return false,
                },
                _ => return false,
            }
            true
        }),
        ..AppSpec::new("put.io Sync Preview", SIZE, Preview::default, view)
    })
}

fn main() {
    app().run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use Key::{Enter, Escape, Tab};
    use rune::{A11yAuditOptions, Env, Runtime, Shell};

    fn keys(rt: &mut Runtime<Preview>, sequence: &[Key]) {
        for key in sequence {
            rt.key(KeyEvent::from(key.clone()));
            rt.frame(1.0 / 60.0);
            let issues = rt.a11y_audit_with(&A11yAuditOptions::all());
            assert!(issues.is_empty(), "{:?}: {issues:?}", rt.state.page);
        }
    }

    fn activity(dark: bool) -> Runtime<Preview> {
        let mut rt = app().headless_runtime(SIZE, Env::new(dark, 1.0));
        rt.frame(0.0);
        keys(&mut rt, &[Tab, Tab, Enter]);
        assert_eq!(rt.state.page, Page::Confirm);
        keys(&mut rt, &[Escape]);
        assert_eq!(rt.state.page, Page::Welcome);
        keys(&mut rt, &[Enter, Enter]);
        assert_eq!(rt.state.page, Page::Activity);
        rt
    }

    #[test]
    fn reconnect_respects_pause_and_tray_can_resume() {
        let mut rt = activity(true);
        keys(&mut rt, &[Enter, Tab, Tab, Enter]);
        assert!(rt.state.disconnected);
        keys(&mut rt, &[Enter]);
        assert!(!rt.state.disconnected);
        assert!(rt.state.paused);
        keys(&mut rt, &[Tab, Enter, Tab, Enter]);
        assert_eq!(rt.state.page, Page::Tray);
        assert!(!rt.state.paused);
        keys(&mut rt, &[Escape]);
        assert_eq!(rt.state.page, Page::Activity);
    }

    #[test]
    fn only_confirmed_stop_requests_a_stop() {
        for stop in [false, true] {
            let mut rt = activity(false);
            keys(&mut rt, &[Tab, Enter, Tab, Tab, Tab, Enter]);
            assert_eq!(rt.state.page, Page::Stop);
            assert_eq!(rt.take_shell_request(), None);
            keys(&mut rt, &[Enter]);
            assert_eq!(rt.state.page, Page::Tray);
            assert_eq!(rt.take_shell_request(), None);
            assert!(!rt.state.stop_requested);
            keys(&mut rt, &[Tab, Tab]);
            if stop {
                keys(&mut rt, &[Tab, Enter, Tab]);
            }
            keys(&mut rt, &[Enter]);
            assert_eq!(rt.take_shell_request(), Some(Shell::Quit));
            assert_eq!(rt.state.stop_requested, stop);
        }
    }
}
