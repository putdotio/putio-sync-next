use super::super::onboarding::Page;
use super::super::signin::SignIn;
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

// The 256-point mark from Paper's first-run artboard.
const MARK: rune::Icon = rune::Icon {
    name: "putio",
    view: 256.0,
    body: r##"<rect width="256" height="256" rx="56" fill="#323232"/>
    <path fill-rule="evenodd" d="M59 94.25H62.76V79.25H66.519V71.75H70.279V68H74.039V64.25H77.799V56.75H85.318V53H89.078V49.25H96.597V45.5H104.117V41.75L145.474 41.75V45.5H152.993V49.25H160.513V53H168.032V56.75H171.792V60.5H175.552V64.25H179.311V71.75H183.071V79.25H186.831V86.75H190.591V124.25H186.831V135.5H183.071V143H179.311V146.75H175.552V150.5H171.792V154.25H168.032V158H164.273V161.75H156.753V165.5H149.234V169.25H134.195V173H96.597V176.75H92.838V195.5H89.078V199.25H85.318V203H66.519V199.25H62.76V195.5H59L59 94.25ZM100.356 94.25V86.75H104.116V83H111.635V79.25H119.155V75.5H130.434V79.25H141.713V83H145.473V86.75H149.233V94.25H152.993V116.75H149.233V120.5H145.473V124.25H141.713V128H137.954V131.75H111.635V128H107.876V124.25H104.116V120.5H100.356V113H96.596V94.25H100.356Z" fill="#FFFFFF"/>
    <path d="M115.396 90.5H107.877V98H104.117V109.25H107.877V116.75H111.637V109.25H115.396V101.75H119.156V98H126.675V94.25H134.195V90.5H137.955V86.75H126.675V83H122.916V86.75H115.396V90.5Z" fill="#FDCE45"/>
    <path d="M201.871 94.25H198.111V128H194.352V139.25H190.592V146.75H186.832V150.5H183.072V154.25H179.313V158H175.553V161.75H171.793V165.5H168.033V169.25H160.514V173H152.994V176.75H137.956V180.5H100.358L100.358 199.25H96.598V203H92.839V206.75H89.079V210.5H77.8V214.25H81.559V218H100.358V214.25H104.118V210.5H107.878V191.75H111.637V188H149.235V184.25H164.274V180.5H171.793V176.75H179.313V173H183.072V169.25H186.832V165.5H190.592V161.75H194.352V158H198.111V150.5H201.871V139.25H205.631V101.75H201.871V94.25Z" fill="#FDCE45"/>"##,
};

pub(super) fn sign_in(s: &Window, t: &Palette) -> El {
    let mut left = el();
    let mut right = el();
    let cancel = || action(t, "cancel", "Cancel", false, |w, tx| w.cancel_link(tx));
    let (title, first, second) = match &s.sign_in {
        SignIn::CancellingRequest => (
            "Cancelling sign-in…",
            "Waiting for the code request to finish.",
            "Sync will discard the code.",
        ),
        SignIn::FinishingCheck => (
            "Checking approval…",
            "An approval already in progress may still sign you in.",
            "Sync won’t check again.",
        ),
        SignIn::Requesting => {
            left = cancel();
            ("Getting a link code…", "Waiting for put.io.", "")
        }
        SignIn::Linking {
            link,
            browser_failed,
            ..
        } => {
            left = cancel();
            right = action(t, "link", "Open put.io/link", true, |w, tx| {
                w.sign_in.open_link(|url| tx.open_url(url));
            });
            let (first, second) = if *browser_failed {
                (
                    "Couldn’t open your browser.",
                    "Go to put.io/link in your browser and enter this code.",
                )
            } else {
                (
                    "Enter this code at put.io/link in your browser.",
                    "Keep this window open while you sign in.",
                )
            };
            (link.code.as_str(), first, second)
        }
        page => {
            if !s.pending {
                right = action(t, "login", "Sign In…", true, |w, _| w.start_link());
            }
            match page {
                SignIn::RetryLater => (
                    "Try again shortly",
                    "Wait a couple of seconds before requesting a new code.",
                    "",
                ),
                SignIn::Expired => ("Link expired", "Sign in again to get a new code.", ""),
                SignIn::Failed => (
                    "Couldn’t sign in",
                    "Check your connection and unlock your credential store,",
                    "then try signing in again.",
                ),
                _ => (
                    "Welcome to put.io sync",
                    "Keep a local copy of your files. Sign in through your browser,",
                    "then choose what to download.",
                ),
            }
        }
    };
    let body = col()
        .center()
        .grow(1.0)
        .gap(10.0)
        .child(icon(&MARK, 76.0))
        .child(el().h(0.0))
        .child(
            label(title, 24.0, 700.0, t.foreground)
                .h(30.0)
                .role("status"),
        )
        .child(
            col()
                .center()
                .child(label(first, 13.0, 400.0, t.secondary).h(18.0))
                .child(label(second, 13.0, 400.0, t.secondary).h(18.0)),
        );
    col()
        .fill(t.chrome)
        .child(el().window_drag().h(42.0))
        .child(body)
        .child(navigation(t, 0, left, right))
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
        navigation(t, step, left, right)
    };
    col()
        .fill(t.chrome)
        .child(el().window_drag().h(42.0))
        .child(body.child(el().grow(1.0)))
        .child(footer)
}

fn navigation(t: &Palette, step: usize, left: El, right: El) -> El {
    let mut dots = row().gap(6.0);
    for i in 0..4 {
        dots = dots.child(el().w(6.0).h(6.0).radius(3.0).fill(if i == step {
            Color::srgb(0x007aff)
        } else {
            t.edge
        }));
    }
    row()
        .key("navigation")
        .center_y()
        .h(58.0)
        .px(22.0)
        .child(row().grow(1.0).w(0.0).child(left))
        .child(dots)
        .child(row().grow(1.0).w(0.0).child(el().grow(1.0)).child(right))
}
