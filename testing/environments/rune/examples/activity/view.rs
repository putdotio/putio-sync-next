use super::restore::Recovery;
use super::{Activity, Window, bytes, can_toggle, status};
use rune::{Color, Cx, El, Icon, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use sync_client::{ActivityFile, ActivityState, Command, Pair, State};
#[path = "network.rs"]
pub(super) mod network;
#[path = "setup.rs"]
mod setup;

// Paper: macOS / Daily use / Activity. Window controls belong to the host.
const REVEAL: Icon = Icon {
    name: "reveal",
    view: 16.0,
    body: r#"<circle cx="6.5" cy="6.5" r="5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><path d="m10 10 4.5 4.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};
const CANCEL: Icon = Icon {
    name: "cancel-download",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="6.5" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="m5.7 5.7 4.6 4.6m0-4.6-4.6 4.6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>"#,
};
const FOLDER: Icon = Icon {
    name: "folder",
    view: 256.0,
    body: r#"<path d="M216,72H131.31L104,44.69A15.88,15.88,0,0,0,92.69,40H40A16,16,0,0,0,24,56V200.62A15.41,15.41,0,0,0,39.39,216h177.5A15.13,15.13,0,0,0,232,200.89V88A16,16,0,0,0,216,72ZM40,56H92.69l16,16H40Z" fill="currentColor"/>"#,
};
const VIDEO: Icon = Icon {
    name: "file-video",
    view: 256.0,
    body: r#"<path d="M213.66,82.34l-56-56A8,8,0,0,0,152,24H56A16,16,0,0,0,40,40v72a8,8,0,0,0,16,0V40h88V88a8,8,0,0,0,8,8h48V216h-8a8,8,0,0,0,0,16h8a16,16,0,0,0,16-16V88A8,8,0,0,0,213.66,82.34ZM160,51.31,188.69,80H160ZM155.88,145a8,8,0,0,0-8.12.22l-19.95,12.46A16,16,0,0,0,112,144H48a16,16,0,0,0-16,16v48a16,16,0,0,0,16,16h64a16,16,0,0,0,15.81-13.68l19.95,12.46A8,8,0,0,0,160,216V152A8,8,0,0,0,155.88,145ZM112,208H48V160h64v48Zm32-6.43-16-10V176.43l16-10Z" fill="currentColor"/>"#,
};
const DOCUMENT: Icon = Icon {
    name: "file-text",
    view: 256.0,
    body: r#"<path d="M213.66,82.34l-56-56A8,8,0,0,0,152,24H56A16,16,0,0,0,40,40V216a16,16,0,0,0,16,16H200a16,16,0,0,0,16-16V88A8,8,0,0,0,213.66,82.34ZM160,51.31,188.69,80H160ZM200,216H56V40h88V88a8,8,0,0,0,8,8h48V216Zm-32-80a8,8,0,0,1-8,8H96a8,8,0,0,1,0-16h64A8,8,0,0,1,168,136Zm0,32a8,8,0,0,1-8,8H96a8,8,0,0,1,0-16h64A8,8,0,0,1,168,168Z" fill="currentColor"/>"#,
};
const PAUSE: Icon = Icon {
    name: "pause",
    view: 12.0,
    body: r#"<rect x="2" y="1" width="3" height="10" rx="1" fill="currentColor"/><rect x="7" y="1" width="3" height="10" rx="1" fill="currentColor"/>"#,
};
const PLAY: Icon = Icon {
    name: "resume",
    view: 12.0,
    body: r#"<path d="M2 1L11 6L2 11Z" fill="currentColor"/>"#,
};
const WARNING: Icon = Icon {
    name: "drive-disconnected",
    view: 26.0,
    body: r##"<path d="M11.2 4Q13 1 14.8 4L24 20Q25 23 22 23H4Q1 23 2 20Z" fill="#FDCE45"/><path d="M13 9v6M13 18.5v.2" fill="none" stroke="#422E01" stroke-width="2.4" stroke-linecap="round"/>"##,
};

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Filter {
    All,
    Progress,
    Issues,
}

struct Palette {
    reveal: Color,
    chrome: Color,
    surface: Color,
    foreground: Color,
    secondary: Color,
    control: Color,
    segment: Color,
    track: Color,
    divider: Color,
    edge: Color,
    link: Color,
}

impl Palette {
    fn new(dark: bool) -> Self {
        let pick = |light, night| Color::srgb(if dark { night } else { light });
        Self {
            reveal: pick(0x72727a, 0xe2e4eb),
            chrome: pick(0xf5f5f7, 0x29292b),
            surface: pick(0xffffff, 0x1f1f21),
            foreground: pick(0x1d1d1f, 0xf6f6f8),
            secondary: pick(0x626267, 0xc2c2ca),
            control: pick(0xffffff, 0x565659),
            segment: pick(0xdfdfe2, 0x19191b),
            track: pick(0xe2e4eb, 0x47474b),
            divider: pick(0xe7e7ea, 0x3c3c3e),
            edge: pick(0xd6d6d8, 0x454547),
            link: pick(0x0067ce, 0x5eafff),
        }
    }
}

fn label(value: impl Into<String>, size: f32, weight: f32, color: Color) -> El {
    text(value.into())
        .font(TextStyle::new(size, weight))
        .color(color)
        .truncate()
}

fn button(
    key: &'static str,
    name: &'static str,
    press: impl Fn(&mut Window, &mut Tx) + 'static,
) -> El {
    row()
        .key(key)
        .role("button")
        .label(name)
        .focusable(true)
        .focus_ring(2.0, 2.0, Color::srgb(0x007aff))
        .press_on_return()
        .center()
        .on_press(press)
}

fn toolbar(s: &Window, t: &Palette, pair: &Pair, account: u64, revision: u64, single: bool) -> El {
    let mut tabs = row().radius(8.0).px(2.0).py(2.0).fill(t.segment);
    for (filter, name) in [
        (Filter::All, "All"),
        (Filter::Progress, "In Progress"),
        (Filter::Issues, "Issues"),
    ] {
        let mut tab = button(name, name, move |w, tx| w.select_filter(filter, tx))
            .px(14.0)
            .h(22.0)
            .radius(6.0)
            .child(label(name, 13.0, 400.0, t.foreground).a11y_hidden());
        if s.filter == filter {
            tab = tab.fill(t.control);
        }
        tabs = tabs.child(tab);
    }
    let mut bar = row()
        .key("filters")
        .px(18.0)
        .center_y()
        .child(tabs)
        .child(el().grow(1.0));
    if can_toggle(pair) && s.commands.is_some() {
        let paused = !pair.paused;
        let name = pair.name.clone();
        let title = if s.pending && !s.recovery.reading() {
            "Saving…"
        } else {
            match (paused, single) {
                (true, true) => "Pause Syncing",
                (false, true) => "Resume Syncing",
                (true, false) => "Pause Folder",
                (false, false) => "Resume Folder",
            }
        };
        let ink = if s.recovery.reading() {
            t.foreground.alpha(0.4)
        } else {
            t.foreground
        };
        bar = bar.child(
            button("pause", title, move |w, _| {
                if !w.pending
                    && let Some(sender) = &w.commands
                {
                    w.pending = sender
                        .try_send(Command::Pause {
                            account,
                            revision,
                            name: name.clone(),
                            paused,
                        })
                        .is_ok();
                    w.failed = !w.pending;
                }
            })
            // Disabling during Save drops keyboard focus before Resume.
            .disabled(s.recovery.reading())
            .gap(6.0)
            .px(11.0)
            .h(24.0)
            .radius(7.0)
            .fill(t.control)
            .border(0.5, t.edge)
            .child(icon(if paused { &PAUSE } else { &PLAY }, 12.0).color(ink))
            .child(label(title, 13.0, 400.0, ink).a11y_hidden()),
        );
    }
    bar
}

fn row_title(t: &Palette, name: &str) -> El {
    label(name, 13.0, 510.0, t.foreground).h(17.0)
}

fn item(
    t: &Palette,
    symbol: &'static Icon,
    title: El,
    subtitle: &str,
    detail: &str,
    progress: Option<f32>,
    control: Option<El>,
) -> El {
    let mut body = col().gap(4.0).py(12.0).child(title);
    if let Some(value) = progress {
        body = body.child(
            el().key("progress").h(4.0).radius(2.0).fill(t.track).child(
                el().w_frac(value.clamp(0.0, 1.0))
                    .h(4.0)
                    .radius(2.0)
                    .fill(Color::srgb(0x007aff)),
            ),
        );
    }
    body = body.child(
        row()
            .key("detail")
            .h(16.0)
            .gap(10.0)
            .child(label(subtitle, 12.0, 400.0, t.secondary).grow(1.0))
            .child(label(detail, 12.0, 400.0, t.secondary)),
    );
    row()
        .px(19.0)
        .gap(14.0)
        .center_y()
        .child(icon(symbol, 26.0).color(if symbol.name == "folder" {
            Color::srgb(0xedb425)
        } else {
            t.secondary
        }))
        .child(
            col()
                .grow(1.0)
                .child(body)
                .child(el().h(1.0).fill(t.divider)),
        )
        .child(control.unwrap_or_else(|| el().w(16.0)))
}

fn fraction(received: u64, total: u64) -> Option<f32> {
    if total == 0 {
        return None;
    }
    Some(received as f32 / total as f32)
}

fn file_icon(path: &std::path::Path) -> &'static Icon {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    match extension.as_str() {
        "mkv" | "mov" | "mp4" | "m4v" | "avi" | "webm" => &VIDEO,
        _ => &DOCUMENT,
    }
}

fn file_row(
    t: &Palette,
    file: &ActivityFile,
    estimate: Option<String>,
    reveal_failed: bool,
    pending: bool,
    account: u64,
    revision: u64,
) -> El {
    let symbol = file_icon(&file.path);
    let name = file.path.to_string_lossy();
    let cancel = file.cancel.clone().map(|token| {
        let ink = if pending {
            t.reveal.alpha(0.4)
        } else {
            t.reveal
        };
        let pair = file.pair.clone();
        button("cancel-download", "Cancel download", move |w, tx| {
            if w.pending || w.repeated_file_action(tx) {
                return;
            }
            let Activity::Folders {
                account: active,
                revision: current,
                pairs,
                files,
                ..
            } = &w.activity
            else {
                return;
            };
            if *active != account
                || *current != revision
                || pairs[w.index].name != pair
                || !files
                    .iter()
                    .any(|f| f.pair == pair && f.cancel.as_ref() == Some(&token))
            {
                return;
            }
            w.last_file_action = Some(std::time::Instant::now());
            w.pending = w.commands.as_ref().is_some_and(|sender| {
                sender
                    .try_send(Command::CancelDownload {
                        account,
                        revision,
                        name: pair.clone(),
                        token: token.clone(),
                    })
                    .is_ok()
            });
            w.failed = !w.pending;
            if w.pending {
                // The next download may move under this control after a refresh.
                tx.blur();
            }
        })
        .label(format!("Cancel download of {name}"))
        .disabled(pending)
        .w(16.0)
        .h(26.0)
        .child(icon(&CANCEL, 16.0).color(ink).a11y_hidden())
    });
    match file.state {
        ActivityState::Downloading { received, total } => {
            let amount = format!("{} of {}", bytes(received), bytes(total));
            item(
                t,
                symbol,
                row_title(t, &name),
                &amount,
                estimate.as_deref().unwrap_or("Downloading"),
                fraction(received, total),
                cancel,
            )
        }
        ActivityState::Waiting { total } => item(
            t,
            symbol,
            row_title(t, &name),
            "Waiting to download",
            &bytes(total),
            None,
            cancel,
        ),
        ActivityState::Downloaded => {
            let target = file.clone();
            let reveal = button("reveal", "Reveal", move |w, _| w.reveal(&target))
                .w(16.0)
                .label(format!("Reveal {name} in folder"))
                .h(26.0)
                .child(icon(&REVEAL, 16.0).color(t.reveal).a11y_hidden());
            let detail = if reveal_failed {
                "Couldn’t reveal file. Check the sync folder."
            } else {
                "Downloaded"
            };
            item(
                t,
                symbol,
                row_title(t, &name),
                detail,
                "",
                None,
                Some(reveal),
            )
        }
    }
}

pub(super) fn activity(s: &Window, cx: &mut Cx<Window>) -> El {
    let t = Palette::new(!rune::is_headless() && cx.system_dark());
    if s.activity == Activity::SignedOut {
        return setup::sign_in(s, &t);
    }
    if matches!(s.activity, Activity::Empty { .. }) {
        return setup::view(s, &t);
    }
    let root = col()
        .fill(t.chrome)
        .child(row().h(46.0).center().window_drag().child(label(
            "Activity",
            13.0,
            590.0,
            t.foreground,
        )));
    let (account, revision, pairs, warning, files) = match &s.activity {
        Activity::Folders {
            account,
            revision,
            pairs,
            warning,
            files,
            ..
        } => (*account, *revision, pairs, warning, files),
        other => {
            let (message, warning) = match other {
                Activity::Stopped(warning) => ("Sync is stopped", warning.as_deref()),
                Activity::Message(message) => (*message, None),
                Activity::Offline => (super::OFFLINE, None),
                _ => unreachable!(),
            };
            let mut panel = col()
                .key("message")
                .grow(1.0)
                .center()
                .px(28.0)
                .gap(8.0)
                .fill(t.surface)
                .child(label(message, 13.0, 510.0, t.foreground).role("status"));
            if let Some(warning) = warning {
                panel = panel.child(
                    text(warning.to_owned())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(t.secondary)
                        .wrap_anywhere(),
                );
            }
            return root.child(panel);
        }
    };
    let pair = &pairs[s.index];
    if s.network.open() {
        return network::pane(s, pair, &t, !rune::is_headless() && cx.system_dark());
    }
    let mut list = col()
        .key("list")
        .grow(1.0)
        .fill(t.surface)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    let downloads = pair.downloads.unwrap_or_default();
    let active = matches!(
        pair.state,
        Some(State::Looking | State::Checking | State::Downloading | State::Waiting)
    ) && !pair.paused;
    let notice = if s.failed {
        Some("Couldn’t confirm the change. Check the current status.")
    } else {
        pair.unavailable.as_deref().or(warning.as_deref())
    };
    if s.filter != Filter::Progress && (notice.is_some() || pair.problems > 0) {
        list = list.child(
            item(
                &t,
                &WARNING,
                row_title(&t, &pair.name),
                notice.unwrap_or("Needs attention"),
                "",
                None,
                None,
            )
            .key("warning"),
        );
    }
    let mut displayed = false;
    let mut recovery_summary = None;
    if s.filter == Filter::Issues {
        match &s.recovery {
            Recovery::Ready {
                plan,
                review,
                checking,
                ..
            }
            | Recovery::Loading {
                previous: Some(plan),
                review,
                checking,
                ..
            } if (!s.pending || !plan.items.is_empty())
                && pair.unavailable.is_none()
                && pair.state != Some(State::Unavailable) =>
            {
                let ink = if s.pending { t.link.alpha(0.4) } else { t.link };
                for file in &plan.items {
                    let Some(remote) = file.remote else { continue };
                    let name = file.path.to_string_lossy();
                    let token = plan.token.clone();
                    let action = button("restore", "Restore", move |w, tx| {
                        w.restore_file(&token, remote, tx)
                    })
                    .label(format!("Restore {name}"))
                    .disabled(s.pending)
                    .h(26.0)
                    .child(label("Restore", 13.0, 510.0, ink).a11y_hidden());
                    let detail = if file.action == sync_client::Action::CancelledUpdate {
                        "Update cancelled"
                    } else {
                        "Not downloaded"
                    };
                    list = list.child(
                        item(
                            &t,
                            file_icon(&file.path),
                            text(name.into_owned())
                                .font(TextStyle::new(13.0, 510.0))
                                .color(t.foreground)
                                .wrap_anywhere()
                                .min_h(17.0),
                            detail,
                            "",
                            None,
                            Some(action),
                        )
                        .key(format!("restore:{remote}")),
                    );
                    displayed = true;
                }
                if plan.next.is_some() {
                    list = list.child(
                        button("more-files", "More files", |w, _| w.more_files())
                            .disabled(s.pending)
                            .h(34.0)
                            .child(label("More files", 13.0, 510.0, ink)),
                    );
                }
                recovery_summary = match (*review, plan.items.len(), plan.next) {
                    _ if s.pending => Some("Checking files…".into()),
                    _ if matches!(
                        s.recovery,
                        Recovery::Ready {
                            more_failed: true,
                            ..
                        }
                    ) =>
                    {
                        Some("Couldn’t load more files. Select Issues to refresh.".into())
                    }
                    (true, _, _) => Some("Check the list before restoring again.".into()),
                    _ if *checking => {
                        Some("Still checking files. Select Issues to refresh.".into())
                    }
                    (_, _, Some(_)) => Some("More files available".into()),
                    (_, 0, _) => None,
                    (_, 1, _) => Some("1 file available to restore".into()),
                    (_, n, _) => Some(format!("{n} files available to restore")),
                };
            }
            Recovery::Idle if !s.pending => (),
            Recovery::Idle
            | Recovery::Abandoned
            | Recovery::Loading { .. }
            | Recovery::Checking { .. }
            | Recovery::Restoring
            | Recovery::Failed => {
                let message = match s.recovery {
                    Recovery::Checking { retries: 0, .. } => {
                        "Still checking files. Select Issues to refresh."
                    }
                    Recovery::Failed => "Couldn’t load files. Select Issues to try again.",
                    Recovery::Restoring => "Requesting restore…",
                    _ => "Checking files…",
                };
                list = list.child(row().h(90.0).center().child(label(
                    message,
                    13.0,
                    400.0,
                    t.secondary,
                )));
                displayed = true;
            }
            _ => (),
        }
    } else {
        for (i, file) in files
            .iter()
            .enumerate()
            .filter(|(_, f)| f.pair == pair.name)
        {
            if s.filter == Filter::Progress && file.state == ActivityState::Downloaded {
                continue;
            }
            let failed = matches!(&s.reveal, Some(super::transfer::Reveal::Failed { path, .. }) if *path == file.path);
            list = list.child(
                file_row(
                    &t,
                    file,
                    s.rates.remaining(i, file),
                    failed,
                    s.pending,
                    account,
                    revision,
                )
                .key(format!("file:{}", file.path.display())),
            );
            displayed = true;
        }
    }
    if !displayed && (s.filter == Filter::All || (s.filter == Filter::Progress && active)) {
        let progress = fraction(downloads.received, downloads.total);
        let detail = if progress.is_some() {
            format!(
                "{} of {}",
                bytes(downloads.received),
                bytes(downloads.total)
            )
        } else {
            pair.files
                .map(|f| format!("{} of {} files", f.here, f.total))
                .unwrap_or_default()
        };
        list = list.child(
            item(
                &t,
                &FOLDER,
                row_title(&t, &pair.name),
                status(pair),
                &detail,
                progress,
                None,
            )
            .key("folder"),
        );
    } else if !displayed
        && (s.filter == Filter::Progress || (notice.is_none() && pair.problems == 0))
    {
        let empty = if s.filter == Filter::Progress {
            "No downloads in progress"
        } else {
            "No issues"
        };
        list = list.child(
            row()
                .h(90.0)
                .center()
                .child(label(empty, 13.0, 400.0, t.secondary)),
        );
    }
    let count = pairs.len();
    let remaining = downloads.running + downloads.waiting + downloads.held;
    let mut summary = match remaining {
        0 => status(pair).to_owned(),
        1 => "1 file remaining".to_owned(),
        n => format!("{n} files remaining"),
    };
    if let Some(detail) = recovery_summary {
        summary = detail;
    } else if let Some(speed) = s.rates.speed(files, &pair.name, downloads.running) {
        summary.push_str(&format!(" · {}/s", bytes(speed)));
    }
    let mut footer = row().key("footer").px(19.0).h(38.0).gap(14.0).center_y();
    if displayed || count > 1 {
        footer = footer
            .child(label(&pair.name, 12.0, 400.0, t.secondary))
            .child(label("·", 12.0, 400.0, t.secondary));
    }
    footer = footer.child(label(summary, 12.0, 400.0, t.secondary).grow(1.0));
    if count > 1 {
        footer = footer.child(
            button("next", "Next Folder", move |w, tx| {
                if w.pending && !w.recovery.reading() {
                    return;
                }
                w.reveal = None;
                w.index = (w.index + 1) % count;
                w.select_filter(w.filter, tx);
            })
            .child(label("Next Folder", 12.0, 400.0, t.link)),
        );
    }
    if pair.unavailable.is_none()
        && let Ok(url) = url::Url::from_directory_path(&pair.local)
    {
        footer = footer.child(
            button("open", "Open Sync Folder", move |_, _| {
                let url = url.clone();
                std::thread::spawn(move || {
                    let opener = if cfg!(target_os = "macos") {
                        "open"
                    } else {
                        "xdg-open"
                    };
                    let _ = std::process::Command::new(opener)
                        .arg(url.as_str())
                        .status();
                });
            })
            .child(label("Open Sync Folder", 12.0, 400.0, t.link)),
        );
    }
    if s.commands.is_some() {
        footer = footer.child(
            button("network", "Network", Window::open_network)
                .disabled(s.pending)
                .child(label(
                    "Network",
                    12.0,
                    400.0,
                    if s.pending { t.secondary } else { t.link },
                )),
        );
    }
    root.child(el().h(2.0))
        .child(toolbar(s, &t, pair, account, revision, count == 1))
        .child(el().h(14.0))
        .child(el().h(1.0).fill(t.edge))
        .child(list)
        .child(footer)
}
