use super::*;
use crate::imports::Message as Import;

fn source(dir: &Path) -> PathBuf {
    // The engine connection refuses symlinks, including macOS's /var alias.
    let path = dir.canonicalize().unwrap().join("state.db");
    std::fs::File::create_new(&path).unwrap();
    let db = mercury_engine::db::open(dir).unwrap();
    db.execute("ATTACH DATABASE ?1 AS fixture", [path.to_str().unwrap()])
        .unwrap();
    db.execute_batch("
        CREATE TABLE fixture.sessions(id TEXT PRIMARY KEY, source TEXT, title TEXT, started_at REAL);
        CREATE TABLE fixture.messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
        INSERT INTO fixture.sessions VALUES ('a','cli','First',1), ('b','desktop','Second',2);
        INSERT INTO fixture.messages VALUES (1,'a','user','One'), (2,'b','user','Two');
    ").unwrap();
    path
}

fn panel(app: &Mercury) -> Element<'_, Message> {
    app.imports
        .view(app.project.as_ref(), app.import_blocker())
        .map(Message::Import)
}

#[tokio::test]
async fn buttons_copy_the_filter_then_the_rest_of_the_same_snapshot() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    std::fs::rename(&path, dir.path().join("moved.db")).unwrap();
    window.app.running = true;
    assert!(click_label(panel(&window.app), "Import all").is_empty());
    window.app.running = false;
    window.dispatch(Message::Import(Import::Search("No match".into())));
    assert!(click_label(panel(&window.app), "Import matching").is_empty());
    window.dispatch(Message::Import(Import::Search("First".into())));
    for (label, count) in [("Import matching", 1), ("Import all", 2)] {
        let actions = click_label(panel(&window.app), label);
        assert!(!actions.is_empty());
        for action in actions {
            window.dispatch(action);
        }
        assert!(window.app.imports.busy());
        assert!(click_label(panel(&window.app), label).is_empty());
        window.until(|app| !app.imports.busy()).await;
        assert_eq!(window.app.sessions.len(), count);
        window.dispatch(Message::Import(Import::Search(String::new())));
    }
    let labels = element_texts(panel(&window.app));
    assert!(
        labels
            .iter()
            .any(|s| s == "1 imported · 1 already imported · 0 failed")
    );
    assert!(!labels.iter().any(|s| s == "Open imported chat"));

    for action in click_label(panel(&window.app), "Import") {
        window.dispatch(action);
    }
    window.until(|app| !app.imports.busy()).await;
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|s| s == "Open imported chat")
    );
    assert_eq!(window.app.sessions.len(), 2);
    window.app.sessions.clear();
    window.dispatch(Message::Import(Import::Search(String::new())));
    assert!(window.app.sessions.is_empty(), "editing a filter must not republish the catalog");
}

#[tokio::test]
async fn switching_routes_blocks_queued_imports_but_settles_an_active_copy() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.dispatch(Message::Import(Import::PathChanged(
        path.display().to_string(),
    )));
    window.dispatch(Message::Import(Import::Load));
    window.until(|app| !app.imports.busy()).await;
    let single = click_label(panel(&window.app), "Import");
    let bulk = click_label(panel(&window.app), "Import all");
    assert!(!single.is_empty() && !bulk.is_empty());

    window.app.connections.config.mode = connections::Mode::Remote;
    for label in ["Import", "Import all"] {
        assert!(click_label(panel(&window.app), label).is_empty());
    }
    for action in single.into_iter().chain(bulk) {
        window.dispatch(action);
        assert!(!window.app.imports.busy());
    }
    assert!(
        window
            .app
            .library
            .as_ref()
            .unwrap()
            .sessions(None)
            .unwrap()
            .is_empty()
    );

    window.app.connections.config.mode = connections::Mode::Local;
    for action in click_label(panel(&window.app), "Import all") {
        window.dispatch(action);
    }
    assert!(window.app.imports.busy());
    window.app.connections.config.mode = connections::Mode::Remote;
    window.app.has_archived_sessions = true;
    window.until(|app| !app.imports.busy()).await;
    assert!(window.app.has_archived_sessions, "a local copy cannot refresh the remote catalog");
    assert_eq!(
        window
            .app
            .library
            .as_ref()
            .unwrap()
            .sessions(None)
            .unwrap()
            .len(),
        2
    );
    assert!(window.app.sessions.is_empty());
    assert!(
        element_texts(panel(&window.app))
            .iter()
            .any(|s| s == "2 imported · 0 already imported · 0 failed")
    );
}

#[cfg(windows)]
#[tokio::test]
async fn composer_expands_the_windows_profile_without_a_unix_home() {
    let profile = tempfile::tempdir().unwrap();
    source(profile.path());
    if !in_profile_with(&[
        ("USERPROFILE", profile.path().to_str().unwrap()),
        ("HOME", ""),
    ]) {
        return;
    }
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.send("import all sessions from ~/state.db");
    window.until(|app| !app.imports.busy()).await;
    assert_eq!(window.app.sessions.len(), 2);
}

#[tokio::test]
async fn explicit_composer_import_uses_the_local_library_without_a_provider() {
    if !in_isolated_profile() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = source(dir.path());
    let prompt = format!("import all sessions from {}", path.display());
    let (app, _boot) = Mercury::new();
    let mut window = Window::from_app(app);
    window.app.connections.config.mode = connections::Mode::Remote;
    window.send(&prompt);
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.connections.config.mode = connections::Mode::Local;
    window.app.running = true;
    window.dispatch(Message::Submit(chat_view::Delivery::Queue));
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.running = false;
    let file = path.to_str().unwrap();
    window.app.slash.history_busy = Some(window.app.run_id);
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    assert_eq!(window.app.composer.text().trim(), prompt);
    assert!(!window.app.imports.busy());
    window.app.slash.history_busy = None;
    window.app.draft_files.pending = 1;
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    window.send(&prompt);
    assert!(!window.app.imports.busy());
    assert_eq!(window.app.composer.text().trim(), prompt);
    window.app.draft_files.pending = 0;
    window.dispatch(Message::Submit(chat_view::Delivery::Queue));
    assert_eq!(window.app.screen, Screen::Import);
    assert!(window.app.imports.busy());
    assert_eq!(window.app.import_from_composer(file).units(), 0);
    window.until(|app| !app.imports.busy()).await;
    assert_eq!(window.app.sessions.len(), 2);
    assert!(window.app.composer.text().trim().is_empty());
    assert!(window.app.history.turns.is_empty() && !window.app.running);
}
