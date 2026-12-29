use super::super::onboarding::Page;
use super::{Activity, FOLDER, Palette, VIDEO, Window, button, bytes, label};
use rune::{Color, El, FileDialogOptions, ScrollSpec, TextStyle, Tx, col, el, icon, row, text};
use sync_client::{Addition, Skipped};

const HERE: &str = if cfg!(target_os = "macos") {
    "this Mac"
} else {
    "this computer"
};

fn action(
    t: &Palette,
    key: &'static str,
    title: &'static str,
    primary: bool,
    press: impl Fn(&mut Window, &mut Tx) + 'static,
) -> El {
    let mut control = button(key, title, press).h(26.0).px(15.0).radius(7.0);
    let ink = if primary {
        control = control.fill(Color::srgb(0x007aff));
        Color::srgb(0xffffff)
    } else {
        control = control.fill(t.control).border(0.5, t.edge);
        t.foreground
    };
    control.child(label(title, 13.0, 510.0, ink).a11y_hidden())
}

fn heading(t: &Palette, title: &str, hint: &str) -> El {
    col()
        .center()
        .gap(10.0)
        .child(label(title, 24.0, 700.0, t.foreground).h(30.0))
        .child(label(hint, 13.0, 400.0, t.secondary).h(18.0))
}

fn line(t: &Palette, title: &str, detail: &str, video: bool) -> El {
    row()
        .h(62.0)
        .center_y()
        .gap(12.0)
        .child(icon(if video { &VIDEO } else { &FOLDER }, 22.0).color(t.foreground))
        .child(
            col()
                .grow(1.0)
                .child(label(title, 13.0, 590.0, t.foreground).h(18.0))
                .child(label(detail, 12.0, 400.0, t.secondary).elide_head().h(18.0)),
        )
}

fn choices(t: &Palette, s: &Window) -> El {
    let draft = &s.draft;
    let remote = draft
        .remote
        .as_ref()
        .map(|(_, path)| path.display().to_string())
        .unwrap_or_else(|| "Choose a folder".into());
    let local = draft
        .local
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "Choose a folder".into());
    let mut first = line(t, "On put.io", &remote, false);
    let mut second = line(t, &format!("On {HERE}"), &local, false);
    if !s.pending {
        first = first.child(action(t, "remote", "Choose…", false, |w, _| {
            w.browse(0, None)
        }));
        second = second.child(action(t, "local", "Choose…", false, |w, tx| {
            let Activity::Empty { account, .. } = w.activity else {
                return;
            };
            tx.open_folder(
                FileDialogOptions::default(),
                move |w: &mut Window, answer, _| {
                    if !matches!(w.activity, Activity::Empty { account: current, .. } if current == account)
                        || w.pending
                        || !matches!(w.draft.page, Page::Choose)
                    {
                        return;
                    }
                    match answer {
                        Ok(Some(path)) if path.is_absolute() => {
                            w.draft.local = Some(path);
                            w.draft.error = None;
                        }
                        Ok(None) => (),
                        _ => w.draft.error = Some("Couldn’t open the folder picker.".into()),
                    }
                },
            );
        }));
    }
    col()
        .gap(20.0)
        .child(heading(
            t,
            "Choose two folders",
            &format!("Pick a folder on put.io and a destination on {HERE}."),
        ))
        .child(
            col()
                .fill(t.surface)
                .px(14.0)
                .radius(10.0)
                .child(first)
                .child(el().h(1.0).fill(t.divider))
                .child(second),
        )
}

fn confirm(t: &Palette, add: &Addition) -> El {
    let amount = add.download;
    let unit = if amount.files == 1 { "file" } else { "files" };
    let mut body = col()
        .gap(10.0)
        .child(heading(
            t,
            "Ready to download?",
            "Sync downloads new files automatically.",
        ))
        .child(row().center().child(label(
            format!("Changes on {HERE} stay on {HERE}."),
            13.0,
            400.0,
            t.secondary,
        )))
        .child(el().h(1.0))
        .child(
            col()
                .fill(t.surface)
                .px(14.0)
                .radius(10.0)
                .child(
                    row()
                        .center_y()
                        .gap(12.0)
                        .py(13.0)
                        .child(icon(&FOLDER, 22.0).color(t.foreground))
                        .child(
                            col()
                                .grow(1.0)
                                .child(
                                    text(format!(
                                        "{} → {}",
                                        add.remote_path.display(),
                                        add.local.display()
                                    ))
                                    .wrap_anywhere()
                                    .font(TextStyle::new(13.0, 590.0))
                                    .color(t.foreground),
                                )
                                .child(
                                    label(
                                        format!("From put.io to {HERE}"),
                                        12.0,
                                        400.0,
                                        t.secondary,
                                    )
                                    .h(18.0),
                                ),
                        ),
                )
                .child(el().h(1.0).fill(t.divider))
                .child(line(
                    t,
                    &format!("{} {unit} · {}", amount.files, bytes(amount.bytes)),
                    &format!("{} available on {HERE}", bytes(add.free)),
                    true,
                )),
        );
    let mut notes = Vec::new();
    if !add.fits {
        notes.push("There isn’t enough space. Choose another destination.".to_owned());
    }
    if add.create {
        notes.push("Sync will create the destination folder.".to_owned());
    }
    if add.present.files != 0 {
        notes.push(format!(
            "Already here: {}. Sync will check these files first and keep local changes.",
            add.present.files
        ));
    }
    for (reason, count) in &add.skipped {
        let why = match reason {
            Skipped::Conflict => "another item is in the way",
            Skipped::Name => "the name can’t be used here",
            Skipped::NoChecksum => "waiting for put.io to check the file",
            Skipped::Deleted => "previously deleted here",
            Skipped::CancelledUpdate => "update cancelled",
            Skipped::Excluded => "excluded by settings",
        };
        notes.push(format!("Skipped {count}: {why}."));
    }
    notes.extend(add.warnings.iter().cloned());
    for note in notes {
        body = body.child(
            text(note)
                .font(TextStyle::new(12.0, 400.0))
                .color(t.secondary)
                .wrap_anywhere(),
        );
    }
    body
}

fn browser(s: &Window, t: &Palette) -> El {
    let Page::Browse {
        parent,
        choices,
        next,
    } = &s.draft.page
    else {
        unreachable!()
    };
    let mut list = col().gap(6.0);
    for (id, path) in choices.iter().filter(|(id, _)| id != parent) {
        let id = *id;
        let path = path.clone();
        let name = path.display().to_string();
        list = list.child(
            row()
                .key(format!("folder-{id}"))
                .center_y()
                .gap(8.0)
                .child(
                    row()
                        .grow(1.0)
                        .center_y()
                        .gap(10.0)
                        .h(36.0)
                        .px(12.0)
                        .radius(7.0)
                        .fill(t.surface)
                        .role("button")
                        .label(name.clone())
                        .focusable(true)
                        .press_on_return()
                        .focus_ring(2.0, 2.0, Color::srgb(0x007aff))
                        .on_press(move |w: &mut Window, tx: &mut Tx| {
                            if !w.pending {
                                w.draft.remote = Some((id, path.clone()));
                                w.choose(tx);
                            }
                        })
                        .child(icon(&FOLDER, 20.0).color(t.foreground))
                        .child(label(name, 13.0, 510.0, t.foreground).grow(1.0)),
                )
                .child(action(t, "open", "Open", false, move |w, _| {
                    w.browse(id, None)
                })),
        );
    }
    if let Some((parent, after)) = *next {
        list = list.child(action(t, "more", "Next page", false, move |w, _| {
            w.browse(parent, Some(after))
        }));
    }
    if choices.iter().all(|(id, _)| id == parent) {
        list = list.child(label("No subfolders here", 13.0, 400.0, t.secondary));
    }
    if *parent == 0 && choices.iter().any(|(id, _)| *id == 0) {
        list = list.child(action(t, "all", "Choose all of put.io", false, |w, tx| {
            if !w.pending {
                w.draft.remote = Some((0, "/".into()));
                w.choose(tx);
            }
        }));
    }
    if *parent != 0 || !choices.iter().any(|(id, _)| *id == 0) {
        list = list.child(action(t, "root", "Back to put.io", false, |w, _| {
            w.browse(0, None)
        }));
    }
    col()
        .gap(16.0)
        .child(heading(
            t,
            "Choose on put.io",
            "Select a folder, or open it to see its subfolders.",
        ))
        .child(list)
}

pub(super) fn view(s: &Window, t: &Palette) -> El {
    let mut left = el();
    let mut right = el();
    let back = || action(t, "back", "Back", false, |w, tx| w.choose(tx));
    let (content, step) = match &s.draft.page {
        Page::Choose => {
            right = action(t, "continue", "Continue", true, |w, tx| {
                w.preview(tx.press_clicks() > 0)
            });
            (choices(t, s), 1)
        }
        Page::Browse { .. } => {
            left = back();
            (browser(s, t), 1)
        }
        Page::Confirm(add, _) => {
            left = back();
            if add.fits {
                right = action(t, "start", "Start Downloads", true, |w, tx| w.apply(tx));
            }
            (confirm(t, add), 3)
        }
    };
    let mut dots = row().gap(6.0);
    for i in 0..4 {
        dots = dots.child(el().w(6.0).h(6.0).radius(3.0).fill(if i == step {
            Color::srgb(0x007aff)
        } else {
            t.edge
        }));
    }
    let mut body = col()
        .grow(1.0)
        .px(48.0)
        .gap(12.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .child(el().grow(1.0))
        .child(content.key(s.draft.title()));
    if let Some(error) = &s.draft.error {
        body = body.child(
            text(error.clone())
                .key("setup-error")
                .role("status")
                .font(TextStyle::new(13.0, 400.0))
                .color(t.foreground)
                .wrap_anywhere(),
        );
    }
    let footer = if s.pending {
        row().key("busy").center().h(58.0).child(label(
            "Checking folders…",
            13.0,
            400.0,
            t.secondary,
        ))
    } else {
        row()
            .key("navigation")
            .center_y()
            .h(58.0)
            .px(22.0)
            .child(row().grow(1.0).w(0.0).child(left))
            .child(dots)
            .child(row().grow(1.0).w(0.0).child(el().grow(1.0)).child(right))
    };
    col()
        .fill(t.chrome)
        .child(el().window_drag().h(42.0))
        .child(body.child(el().grow(1.0)))
        .child(footer)
}
