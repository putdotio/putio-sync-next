use super::*;
use rune::{
    A11yAuditOptions, Env, FileDialogKind, LoginItemOptions, LoginItemStatus, Runtime, Shell,
    clipboard, credentials::Credentials, login_item,
};

fn status() -> Runtime<Status> {
    let mut rt = app().headless_runtime(SIZE, Env::new(false, 1.0));
    rt.frame(0.0);
    rt
}

fn press(rt: &mut Runtime<Status>, key: Key) {
    rt.key(KeyEvent::from(key));
    rt.frame(1.0 / 60.0);
}

#[test]
fn keyboard_and_accessibility() {
    let mut rt = status();
    let issues = rt.a11y_audit_with(&A11yAuditOptions::all());
    assert!(issues.is_empty(), "{issues:?}");
    for (key, label) in [
        ("choose", "Choose folder"),
        ("paste", "Paste link or magnet"),
        ("close", "Close window"),
        ("quit", "Quit Desktop"),
        ("stop", "Stop Syncing & Quit"),
    ] {
        rt.find_by_role("button", label).unwrap();
        press(&mut rt, Key::Tab);
        assert_eq!(rt.presented_focus_key(), Some(key));
    }
    press(&mut rt, Key::Enter);
    assert_eq!(rt.take_shell_request(), Some(Shell::Quit));
    assert!(rt.state.stop_requested);
}

#[test]
fn picker_preserves_selection_on_cancel_and_missing_folder() {
    let mut rt = status();
    let folder = std::env::current_dir().unwrap().join("src");
    press(&mut rt, Key::Tab);
    for (answer, message) in [
        (Some(folder.clone()), "Folder selected"),
        (None, "Selection cancelled"),
        (Some(folder.join("absent")), "Folder unavailable"),
    ] {
        press(&mut rt, Key::Enter);
        assert_eq!(rt.file_dialog().unwrap().0, FileDialogKind::Folder);
        rt.resolve_file_dialog(answer).unwrap();
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.folder.as_ref(), Some(&folder));
        assert_eq!(rt.state.feedback, message);
    }
}

#[test]
fn window_drop_and_explicit_paste() {
    let mut rt = status();
    let board = clipboard::memory();
    rt.use_clipboard(&board);
    let at = Some(rt.find("feedback").unwrap());
    rt.drop_files(vec!["Cargo.toml".into()], at);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.feedback, "Local file received");
    rt.drop_files(vec!["src".into()], at);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.feedback, "Drop one local file");
    press(&mut rt, Key::Tab);
    press(&mut rt, Key::Tab);
    for (input, expected) in [
        ("https://example.org/northbound", "Web link received"),
        (
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "Magnet received",
        ),
        ("magnet:?xt=bad", "Paste an HTTP link or magnet"),
        ("file:///etc/hosts", "Paste an HTTP link or magnet"),
    ] {
        rt.state.feedback = "";
        rt.drop_text(input, at);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.feedback, expected);
        rt.state.feedback = "";
        board.set_text(input);
        assert_eq!(rt.presented_focus_key(), Some("paste"));
        press(&mut rt, Key::Enter);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.feedback, expected);
    }
}

#[test]
fn close_and_quit_do_not_request_a_stop() {
    for (key, request) in [('w', Shell::Close), ('q', Shell::Quit)] {
        let mut rt = status();
        press(&mut rt, Key::Command(key));
        assert_eq!(rt.take_shell_request(), Some(request));
        assert!(!rt.state.stop_requested);
    }
}

#[test]
fn losing_the_tray_leaves_a_way_to_exit() {
    let app = app().windowless();
    let handle = app.handle();
    let mut rt = app.headless_runtime(SIZE, Env::new(false, 1.0));
    rt.frame(0.0);
    dispatch(&handle, TrayEvent::HostChanged(false));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.presented_focus_key(), Some("choose"));
    rt.request_close();
    assert_eq!(rt.take_shell_request(), Some(Shell::Quit));
    assert!(!rt.state.stop_requested);
}

#[test]
fn tray_callbacks() {
    assert_eq!(tray_spec().accept_file_drops, cfg!(target_os = "macos"));
    for action in ["quit", "stop"] {
        let app = app().accessory().windowless();
        assert!(!app.opens_at_launch());
        let handle = app.handle();
        let mut rt = app.headless_runtime(SIZE, Env::new(false, 1.0));
        rt.frame(0.0);
        assert_eq!(rt.presented_focus_key(), None);
        dispatch(&handle, TrayEvent::Menu("open".into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.presented_focus_key(), Some("choose"));
        dispatch(&handle, TrayEvent::FilesDropped(vec!["Cargo.toml".into()]));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.feedback, "Local file received");
        dispatch(&handle, TrayEvent::Menu(action.into()));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.take_shell_request(), Some(Shell::Quit));
        assert_eq!(rt.state.stop_requested, action == "stop");
    }
}

#[test]
fn memory_backends_only() {
    assert_eq!(std::env::var("RUNE_LOGIN_ITEM").as_deref(), Ok("memory"));
    assert_eq!(std::env::var("RUNE_CREDENTIALS").as_deref(), Ok("memory"));
    let _rt = status();
    let store = Credentials::system();
    assert!(!store.is_persistent());
    assert!(store.read(ID).unwrap().is_none());
    store.write(ID, "fixture", b"dummy").unwrap();
    assert_eq!(store.read(ID).unwrap().unwrap().secret(), b"dummy");
    assert!(store.delete(ID).unwrap());
    assert!(store.read(ID).unwrap().is_none());
    let options = LoginItemOptions::new().app_id(ID);
    assert_eq!(login_item::status_with(&options), LoginItemStatus::Disabled);
    login_item::enable_with(&options).unwrap();
    assert_eq!(login_item::status_with(&options), LoginItemStatus::Enabled);
    login_item::disable_with(&options).unwrap();
    assert_eq!(login_item::status_with(&options), LoginItemStatus::Disabled);
}
