use super::{Activity, Palette, Window, button, label};
use rune::{Color, El, TextEdit, TextStyle, Tx, col, el, row, text_input};
use sync_client::{Command, Pair, Snapshot};

// The daemon's default is also the upper bound, in KiB/s.
const DEFAULT: u32 = 1_048_576;

#[derive(Default)]
pub(crate) struct Network {
    source: Option<(u64, u64)>,
    folder: Option<String>,
    inherit: bool,
    value: TextEdit,
    pub(crate) saving: bool,
    pub(crate) offline: bool,
    receipt: Option<(u64, u32)>,
    stale: bool,
    failed: bool,
}

impl Network {
    pub(crate) fn open(&self) -> bool {
        self.source.is_some()
    }

    fn limit(&self) -> Option<u32> {
        let text = self.value.text.as_str();
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        text.parse().ok().filter(|v| (1..=DEFAULT).contains(v))
    }

    pub(crate) fn title(&self) -> Option<&'static str> {
        self.source?;
        Some(if self.offline {
            "Waiting for Sync"
        } else if self.stale {
            "Settings changed"
        } else if self.folder.is_some() {
            "Folder Limit"
        } else {
            "Network"
        })
    }

    pub(crate) fn lost_selection(&mut self) {
        if self.folder.is_some() {
            self.source = None;
        }
    }

    pub(crate) fn observe(&mut self, next: &Activity) {
        let Some((owner, version)) = self.source else {
            return;
        };
        match next {
            Activity::Folders {
                account, revision, ..
            } if *account == owner => {
                if !self.saving && *revision != version {
                    self.stale = true;
                }
            }
            // A queued reply still belongs to this editor, even after sign-out.
            _ => self.source = None,
        }
    }

    pub(crate) fn confirm(
        &mut self,
        next: &Activity,
        reply: std::io::Result<Snapshot>,
        tx: &mut Tx,
    ) {
        self.saving = false;
        self.receipt = reply
            .ok()
            .map(|saved| (saved.revision, saved.download_limit_kib));
        if *next != Activity::Offline {
            self.check_receipt(next, tx);
        } else {
            self.failed = self.receipt.is_none();
        }
    }

    pub(crate) fn reconnected(&mut self, next: &Activity, tx: &mut Tx) {
        if self.receipt.is_some() {
            self.check_receipt(next, tx);
        }
    }

    fn check_receipt(&mut self, next: &Activity, tx: &mut Tx) {
        let receipt = self.receipt.take();
        let Activity::Folders {
            revision,
            limit,
            pairs,
            ..
        } = next
        else {
            self.failed = true;
            return;
        };
        if !self.open() {
            return;
        }
        let confirmed = match &self.folder {
            None => self.limit() == Some(*limit),
            Some(name) => pairs
                .iter()
                .any(|p| p.name == *name && p.download_limit_kib == self.limit()),
        };
        if receipt == Some((*revision, *limit)) && confirmed {
            *self = Self::default();
            tx.blur();
        } else {
            self.observe(next);
            self.failed = true;
        }
    }
}

impl Window {
    pub(crate) fn open_network(&mut self, tx: &mut Tx) {
        if self.pending || self.network.open() {
            return;
        }
        let Activity::Folders {
            account,
            revision,
            limit,
            ..
        } = &self.activity
        else {
            return;
        };
        self.network = Network {
            source: Some((*account, *revision)),
            value: TextEdit::new(limit.to_string()),
            ..Network::default()
        };
        tx.blur();
        tx.set_title("put.io Sync · Network");
    }

    fn edit_folder(&mut self, tx: &mut Tx) {
        let Activity::Folders {
            account,
            revision,
            limit,
            pairs,
            ..
        } = &self.activity
        else {
            return;
        };
        if self.pending
            || self.network.offline
            || self.network.stale
            || self.network.folder.is_some()
            || self.network.limit() != Some(*limit)
            || self.network.source != Some((*account, *revision))
        {
            return;
        }
        let pair = &pairs[self.index];
        self.network.folder = Some(pair.name.clone());
        self.network.inherit = pair.download_limit_kib.is_none();
        self.network.value = TextEdit::new(
            pair.download_limit_kib
                .map(|k| k.to_string())
                .unwrap_or_default(),
        );
        self.network.failed = false;
        tx.blur();
        self.update_title(tx);
    }

    pub(crate) fn cancel_network(&mut self, tx: &mut Tx) {
        if self.pending {
            return;
        }
        let editor = std::mem::take(&mut self.network);
        tx.blur();
        if editor.offline {
            self.activity = Activity::Offline;
            self.recovery.invalidate();
            self.filter = super::Filter::All;
            self.reveal = None;
            self.index = 0;
            self.update_title(tx);
        } else if editor.stale
            || (self.filter == super::Filter::Issues
                && matches!(self.recovery, super::Recovery::Idle))
        {
            self.select_filter(self.filter, tx);
        } else {
            self.update_title(tx);
        }
    }

    pub(crate) fn save_network(&mut self, tx: &mut Tx) {
        let Activity::Folders {
            account,
            revision,
            limit,
            pairs,
            ..
        } = &self.activity
        else {
            return;
        };
        if self.pending
            || self.network.stale
            || self.network.offline
            || self.network.source != Some((*account, *revision))
        {
            return;
        }
        let kib = self.network.limit();
        let command = if let Some(name) = &self.network.folder {
            let pair = &pairs[self.index];
            if *name != pair.name || (kib.is_none() && !self.network.inherit) {
                return;
            }
            if kib == pair.download_limit_kib {
                self.cancel_network(tx);
                return;
            }
            Command::SetFolderLimit {
                account: *account,
                revision: *revision,
                name: name.clone(),
                kib,
            }
        } else {
            let Some(kib) = kib else { return };
            if kib == *limit {
                self.cancel_network(tx);
                return;
            }
            Command::SetLimit {
                revision: *revision,
                kib,
            }
        };
        self.pending = self
            .commands
            .as_ref()
            .is_some_and(|sender| sender.try_send(command).is_ok());
        self.network.saving = self.pending;
        self.network.failed = !self.pending;
        tx.blur();
    }
}

fn effective(shared: u32, folder: Option<u32>) -> u32 {
    shared.min(folder.unwrap_or(DEFAULT))
}

#[test]
fn a_stale_folder_edit_cannot_reach_the_worker_or_follow_a_new_binding() {
    use super::super::{Update, poll, tests::films};
    use std::sync::mpsc::sync_channel;
    let folders = |revision, remote| Activity::Folders {
        account: 7,
        revision,
        limit: 1024,
        pairs: vec![
            films(),
            Pair {
                name: "Reefs".into(),
                local: "/media/Reefs".into(),
                remote,
                ..films()
            },
        ],
        files: vec![],
        warning: None,
    };
    let (send, commands) = sync_channel(1);
    let (publish, updates) = sync_channel(1);
    let mut w = Window {
        activity: folders(1, 3),
        index: 1,
        commands: Some(send),
        updates: Some(updates),
        ..Window::default()
    };
    let mut tx = Tx::default();
    w.open_network(&mut tx);
    w.edit_folder(&mut tx);
    w.network.value = TextEdit::new("256");
    w.network.inherit = false;
    let update = |activity| {
        publish
            .send(Update {
                activity,
                sampled: std::time::Instant::now(),
                reply: None,
            })
            .unwrap()
    };
    update(folders(2, 3));
    assert!(poll(&mut w, 0.0, &mut tx));
    assert_eq!(w.network.title(), Some("Settings changed"));
    w.save_network(&mut tx);
    assert!(commands.try_recv().is_err());
    update(folders(3, 4));
    assert!(poll(&mut w, 0.0, &mut tx));
    assert!(!w.network.open());
    assert_eq!(w.index, 0);

    // A second rebind happens after the daemon accepts Save but before the next read.
    w.index = 1;
    w.open_network(&mut tx);
    w.edit_folder(&mut tx);
    w.network.value = TextEdit::new("256");
    w.network.inherit = false;
    w.save_network(&mut tx);
    assert!(matches!(
        commands.try_recv(),
        Ok(Command::SetFolderLimit {
            revision: 3,
            kib: Some(256),
            ..
        })
    ));
    publish
        .send(Update {
            activity: Activity::Offline,
            sampled: std::time::Instant::now(),
            reply: Some(Ok(Snapshot {
                account: Some(7),
                revision: 4,
                download_limit_kib: 1024,
                ..super::super::tests::snapshot()
            })),
        })
        .unwrap();
    assert!(poll(&mut w, 0.0, &mut tx));
    assert_eq!(w.network.title(), Some("Waiting for Sync"));
    update(folders(5, 5));
    assert!(poll(&mut w, 0.0, &mut tx));
    assert!(!w.network.open());
    assert_eq!(w.index, 0);
    assert!(commands.try_recv().is_err());
}

#[test]
fn a_folder_receipt_requires_the_saved_override_even_under_a_lower_shared_cap() {
    use super::super::tests::{films, snapshot};
    for (saved, actual) in [
        (Some(512), Some(512)),
        (Some(512), None),
        (None, Some(512)),
        (None, None),
    ] {
        let mut editor = Network {
            source: Some((7, 1)),
            folder: Some(films().name),
            value: TextEdit::new(if saved.is_some() { "512" } else { "" }),
            inherit: saved.is_none(),
            saving: true,
            ..Network::default()
        };
        let mut tx = Tx::default();
        let receipt = Snapshot {
            account: Some(7),
            revision: 2,
            download_limit_kib: 128,
            ..snapshot()
        };
        editor.confirm(&Activity::Offline, Ok(receipt), &mut tx);
        let next = Activity::Folders {
            account: 7,
            revision: 2,
            limit: 128,
            pairs: vec![Pair {
                download_limit_kib: actual,
                ..films()
            }],
            files: vec![],
            warning: None,
        };
        editor.observe(&next);
        editor.reconnected(&next, &mut tx);
        assert_eq!(
            editor.title(),
            (saved != actual).then_some("Settings changed")
        );
    }
}

#[test]
fn reconnect_checks_the_save_receipt_without_repeating_the_write() {
    use super::super::{
        Update, poll,
        tests::{films, snapshot},
    };
    use std::sync::mpsc::sync_channel;
    let folders = |account, revision, limit| Activity::Folders {
        account,
        revision,
        limit,
        pairs: vec![films()],
        files: vec![],
        warning: None,
    };
    for (account, revision, limit, title) in [
        (7, 2, 512, None),
        (7, 3, 512, Some("Settings changed")),
        (7, 2, 128, Some("Settings changed")),
        (8, 2, 128, None),
    ] {
        let (send, commands) = sync_channel(1);
        let (publish, updates) = sync_channel(1);
        let mut w = Window {
            activity: folders(7, 1, 1024),
            commands: Some(send),
            updates: Some(updates),
            ..Window::default()
        };
        let mut tx = Tx::default();
        w.open_network(&mut tx);
        w.network.value = TextEdit::new("512");
        w.save_network(&mut tx);
        assert!(matches!(
            commands.try_recv(),
            Ok(Command::SetLimit {
                revision: 1,
                kib: 512
            })
        ));
        let update = |activity, reply| {
            publish
                .send(Update {
                    activity,
                    sampled: std::time::Instant::now(),
                    reply,
                })
                .unwrap()
        };
        let saved = Snapshot {
            account: Some(7),
            revision: 2,
            download_limit_kib: 512,
            ..snapshot()
        };
        update(Activity::Offline, Some(Ok(saved)));
        assert!(poll(&mut w, 0.0, &mut tx));
        update(Activity::Offline, None);
        assert!(poll(&mut w, 0.0, &mut tx));
        assert_eq!(w.network.title(), Some("Waiting for Sync"));
        w.save_network(&mut tx);
        update(folders(account, revision, limit), None);
        assert!(poll(&mut w, 0.0, &mut tx));
        assert_eq!(w.network.title(), title);
        assert!(!w.pending);
        assert!(commands.try_recv().is_err());
    }
}

#[test]
fn a_new_account_without_folder_information_closes_the_editor() {
    let mut editor = Network {
        source: Some((7, 1)),
        value: TextEdit::new("512"),
        ..Network::default()
    };
    let next = super::super::activity(Snapshot {
        account: Some(8),
        ..super::super::tests::snapshot()
    });
    assert!(matches!(next, Activity::Message(_)));
    editor.observe(&next);
    assert!(!editor.open());
}

#[test]
fn a_folder_can_only_reduce_the_shared_limit() {
    assert_eq!(effective(512, None), 512);
    assert_eq!(effective(512, Some(256)), 256);
    assert_eq!(effective(512, Some(1024)), 512);
}

#[test]
fn only_whole_kib_per_second_in_the_service_range_are_valid() {
    let parse = |value: &str| {
        Network {
            value: TextEdit::new(value),
            ..Network::default()
        }
        .limit()
    };
    for invalid in [
        "",
        "0",
        "-1",
        "+2",
        "2.5",
        "1048577",
        "512 KiB/s",
        "4294967296",
    ] {
        assert_eq!(parse(invalid), None);
    }
    assert_eq!(parse("1"), Some(1));
    assert_eq!(parse("1048576"), Some(DEFAULT));
}

// Paper: Activity / Network · Download limit.
pub(super) fn pane(s: &Window, pair: &Pair, t: &Palette, dark: bool) -> El {
    let pick = |light, night| Color::srgb(if dark { night } else { light });
    let ink = pick(0x202023, 0xf6f6f8);
    let secondary = pick(0x59595f, 0xc2c2ca);
    let n = &s.network;
    let locked = n.stale || n.saving || n.receipt.is_some();
    let limit = n.limit();
    let folder = pair.download_limit_kib;
    let Activity::Folders { limit: current, .. } = &s.activity else {
        unreachable!()
    };
    let effective = effective(*current, folder);
    let editing = n.folder.is_some();
    let invalid = limit.is_none() && !n.inherit;
    let unchanged = if editing {
        limit == folder && !invalid
    } else {
        limit == Some(*current)
    };
    let caption = if editing {
        "Folder download limit"
    } else {
        "Shared download limit"
    };
    let line = |title: &str| {
        row()
            .h(44.0)
            .center_y()
            .gap(8.0)
            .child(label(title, 13.0, 400.0, ink).grow(1.0))
    };
    let divider = || el().h(1.0).fill(pick(0xe4e4e6, 0x505052));
    let field = text_input(&n.value, TextStyle::new(13.0, 400.0))
        .key(if editing {
            "folder-limit"
        } else {
            "shared-limit"
        })
        .label(format!("{caption} in KiB/s"))
        .placeholder(
            if n.inherit {
                current.to_string()
            } else {
                String::new()
            },
            secondary,
        )
        .single_line()
        .align(rune::Align::End)
        .align_y(rune::Align::Center)
        .w(100.0)
        .h(24.0)
        .px(7.0)
        .radius(5.0)
        .fill(pick(0xffffff, 0x29292b))
        .color(ink)
        .border(1.0, pick(0xceced2, 0x69696b))
        .focus_ring(2.0, 2.0, Color::srgb(0x007aff))
        // Keep focus here when another client changes the settings.
        .read_only(locked)
        .on_edit(|w: &mut Window| &mut w.network.value)
        .on_input_key(|w: &mut Window, event, tx| {
            if event.key == rune::Key::Escape {
                w.cancel_network(tx);
                return true;
            }
            false
        })
        .on_input_change(|w: &mut Window, _| {
            w.network.failed = false;
            w.network.inherit = false;
        })
        .on_submit(Window::save_network);
    let other = if editing {
        line("Shared download limit").child(label(format!("{current} KiB/s"), 13.0, 400.0, ink))
    } else {
        let disabled = locked || n.offline || !unchanged;
        let value = folder.map_or_else(
            || "Uses shared limit".into(),
            |k| format!("Folder limit: {k} KiB/s"),
        );
        line(&pair.name).child(
            button(
                "edit-folder-limit",
                "Edit folder limit",
                Window::edit_folder,
            )
            .label(format!("Edit folder limit for {}: {value}", pair.name))
            .h(32.0)
            .disabled(disabled)
            .child(
                label(
                    format!("{value}  ›"),
                    13.0,
                    510.0,
                    if disabled { secondary } else { t.link },
                )
                .a11y_hidden(),
            ),
        )
    };
    let rows = col()
        .radius(10.0)
        .px(12.0)
        .fill(pick(0xfdfdfe, 0x353537))
        .border(1.0, pick(0xdedee1, 0x505052))
        .child(
            line(caption)
                .child(field)
                .child(label("KiB/s", 13.0, 400.0, ink)),
        )
        .child(divider())
        .child(other)
        .child(divider())
        .child(
            line(if n.offline {
                "Last known limit"
            } else if unchanged {
                "Effective limit"
            } else {
                "Current effective limit"
            })
            .child(label(format!("{effective} KiB/s"), 13.0, 590.0, ink)),
        );
    let note = if n.offline {
        super::super::OFFLINE
    } else if n.stale {
        "Settings changed. Cancel and reopen Network to review the current limit."
    } else if n.failed {
        "Couldn’t confirm the limit. Check the current settings before trying again."
    } else if invalid {
        "Enter a whole number from 1 to 1048576 KiB/s."
    } else if n.inherit && folder.is_some() {
        "Save to use the shared limit for this folder."
    } else if n.inherit {
        "Using the shared limit. Enter a number to set a limit for this folder."
    } else if editing {
        "This limit applies only to this folder. A lower shared limit still applies."
    } else {
        "All folders share this speed. A lower folder limit still applies."
    };
    let action = |key, name, press: fn(&mut Window, &mut Tx), disabled, primary: bool| {
        let color = if primary { Color::srgb(0xffffff) } else { ink };
        button(key, name, press)
            .h(23.0)
            .px(11.0)
            .radius(6.0)
            .disabled(disabled)
            .fill(if primary && !disabled {
                Color::srgb(0x007aff)
            } else {
                t.control
            })
            .border(0.5, t.edge)
            .child(label(name, 13.0, 400.0, if disabled { secondary } else { color }).a11y_hidden())
    };
    let actions = row()
        .gap(10.0)
        .center_y()
        .child(action(
            "default",
            if editing {
                "Use Shared Limit"
            } else {
                "Restore Default"
            },
            |w, _| {
                if !w.pending && !w.network.stale && w.network.receipt.is_none() {
                    w.network.inherit = w.network.folder.is_some();
                    w.network.value = if w.network.inherit {
                        TextEdit::default()
                    } else {
                        TextEdit::new(DEFAULT.to_string())
                    };
                    w.network.failed = false;
                }
            },
            locked,
            false,
        ))
        .child(el().grow(1.0))
        .child(action(
            "cancel",
            "Cancel",
            Window::cancel_network,
            n.saving,
            false,
        ))
        .child(action(
            "save",
            if n.saving { "Saving…" } else { "Save" },
            Window::save_network,
            locked || invalid || n.offline,
            true,
        ));
    col()
        .key("network-pane")
        .fill(t.chrome)
        .px(24.0)
        .child(row().h(46.0).center().window_drag().child(label(
            if editing { "Folder Limit" } else { "Network" },
            14.0,
            590.0,
            ink,
        )))
        .child(el().h(12.0))
        .child(label(n.folder.as_deref().unwrap_or("Downloads"), 13.0, 590.0, ink).h(17.0))
        .child(el().h(7.0))
        .child(rows)
        .child(el().h(7.0))
        .child(label(note, 12.0, 400.0, secondary).role("status"))
        .child(el().grow(1.0))
        .child(actions)
        .child(el().h(22.0))
}
