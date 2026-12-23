//! Local history import for operators and agents. No gateway or model is started.
use super::existing_dir;
use anyhow::{Context, Result, bail, ensure};
use mercury_library::{BatchImportReport, Library, UpstreamHistory};
use std::path::{Component, Path, PathBuf};

const HELP: &str =
    "Usage: mercury-gateway import-sessions --all PATH [--data-dir DIR] [--project ID] [--json]

  --all PATH      Copy every conversation from the selected state.db. Keep existing copies.
  --data-dir DIR  Select a local Mercury profile (defaults to the current profile).
  --project ID    Attach new copies to an existing project (defaults to no project).
  --json          Print counts, warnings and the first failure as JSON.

A partial import exits with an error. Retry the same command to skip completed copies.";

#[derive(Default)]
struct Options {
    source: Option<PathBuf>,
    root: Option<PathBuf>,
    project: Option<String>,
    json: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Options>> {
    let mut options = Options::default();
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .filter(|s| !s.trim().is_empty() && !s.starts_with('-'))
                .with_context(|| format!("{arg} requires a value"))
        };
        match arg.as_str() {
            "--all" if options.source.is_none() => options.source = Some(value()?.into()),
            "--data-dir" if options.root.is_none() => options.root = Some(value()?.into()),
            "--project" if options.project.is_none() => options.project = Some(value()?),
            "--json" => options.json = true,
            "-h" | "--help" => return Ok(None),
            _ => bail!("Unknown or repeated import-sessions option. Use --help"),
        }
    }
    Ok(Some(options))
}

fn check_destination(history: &UpstreamHistory, root: &Path) -> Result<()> {
    // Creating a missing directory can make `missing/..` resolve to an existing
    // profile. Refuse ambiguous roots before Library::open creates anything.
    ensure!(
        root.try_exists()? || !root.components().any(|part| part == Component::ParentDir),
        "Use a resolved destination directory without missing components before '..'"
    );
    // SQLite can touch a sidecar even on the first open of a new database.
    let sources = history.source_files()?;
    for name in mercury_engine::db::LIVE_DATABASE_FILES {
        let destination = root.join(name);
        if !destination.try_exists()? {
            continue;
        }
        for source in &sources {
            ensure!(
                !same_file::is_same_file(source, &destination)
                    .context("Could not compare the source and destination database files")?,
                "The history and its sidecars must be separate from the destination profile's {name}"
            );
        }
    }
    Ok(())
}

fn execute(options: Options) -> Result<BatchImportReport> {
    let source = options
        .source
        .context("Supply --all PATH to select a history file")?;
    let history = UpstreamHistory::open(&source)?;
    let conversations = history.conversations()?;
    let tips = conversations
        .iter()
        .filter_map(|chat| chat.last().map(|tip| tip.id.as_str()));
    let root = match options.root {
        Some(root) => root,
        None => existing_dir()?,
    };
    check_destination(&history, &root)?;
    let library = Library::open(root)?;
    if let Some(id) = &options.project {
        ensure!(
            library.projects()?.iter().any(|p| &p.id == id),
            "Unknown destination project"
        );
    }
    Ok(library.import_upstream_batch(&history, tips, options.project.as_deref()))
}

pub(super) fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let Some(options) = parse(args)? else {
        println!("{HELP}");
        return Ok(());
    };
    let json = options.json;
    let report = execute(options)?;
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!(
            "{} imported, {} already imported, {} failed",
            report.imported, report.already_imported, report.failed
        );
        for warning in report.warnings {
            println!("{warning}");
        }
        if let Some(error) = report.first_failure {
            eprintln!("First failure: {error:?}");
        }
    }
    ensure!(
        report.failed == 0,
        "Some conversations could not be imported"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn arguments(args: &[&str]) -> impl Iterator<Item = String> {
        args.iter().map(|s| s.to_string())
    }

    #[test]
    fn requires_an_explicit_source_and_rejects_ambiguous_arguments() {
        assert!(parse(arguments(&["--help"])).unwrap().is_none());
        assert!(execute(parse(arguments(&[])).unwrap().unwrap()).is_err());
        for args in [
            &["--all"][..],
            &["--all", "--json"],
            &["--all", "a", "--all", "b"],
            &["--project", ""],
            &["--data-dir", "--all", "a"],
            &["--unknown"],
        ] {
            assert!(parse(arguments(args)).is_err());
        }
    }

    fn write_history(source: &Path) {
        Connection::open(source)
            .unwrap()
            .execute_batch(
                "
            CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL);
            CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
            INSERT INTO sessions VALUES ('a','cli',1);
            INSERT INTO messages VALUES (1,'a','user','example');
        ",
            )
            .unwrap();
    }

    fn import(path: &Path, destination: &Path) -> Result<BatchImportReport> {
        execute(Options {
            source: Some(path.to_owned()),
            root: Some(destination.to_owned()),
            ..Options::default()
        })
    }

    #[test]
    fn the_destination_cannot_alias_or_modify_the_history_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let source = root.join(mercury_engine::db::FILE);
        write_history(&source);
        let original = std::fs::read(&source).unwrap();
        let alias = root.join("alias.db");
        std::fs::hard_link(&source, &alias).unwrap();
        let child = root.join("child");
        std::fs::create_dir(&child).unwrap();
        for (path, destination) in [
            (&source, root.to_owned()),
            (&alias, root.to_owned()),
            (&source, child.join("..")),
            (&source, root.join("missing").join("..")),
        ] {
            let error = import(path, &destination)
                .err()
                .expect("must reject aliases");
            assert!(error.to_string().contains("destination"), "{error:#}");
            assert_eq!(std::fs::read(&source).unwrap(), original);
            assert!(!root.join("sessions").exists());
            assert!(!root.join("missing").exists());
        }

        let destination = root.join("separate");
        let report = import(&source, &destination).unwrap();
        assert_eq!((report.imported, report.failed), (1, 0));
        assert_eq!(
            Library::open(destination)
                .unwrap()
                .sessions(None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }

    #[test]
    fn a_new_destination_protects_existing_sidecars_and_their_aliases() {
        for name in [
            "mercury.db-wal",
            "mercury.db-shm",
            "mercury.db-journal",
            "mercury.db.setup",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let sidecar = root.join(name);
            write_history(&sidecar);
            let original = std::fs::read(&sidecar).unwrap();
            let alias = root.join("state.db");
            std::fs::hard_link(&sidecar, &alias).unwrap();
            for source in [&sidecar, &alias] {
                let error = import(source, root)
                    .err()
                    .expect("must reject a live database file");
                assert!(error.to_string().contains(name), "{error:#}");
                assert_eq!(std::fs::read(&sidecar).unwrap(), original, "{name}");
                assert_eq!(std::fs::read(&alias).unwrap(), original);
                assert!(!root.join(mercury_engine::db::FILE).exists());
            }
        }
    }

    #[test]
    fn a_committed_session_in_the_source_wal_survives_a_destination_alias() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let writer = Connection::open(root.join("live.db")).unwrap();
        writer
            .execute_batch(
                "
            PRAGMA journal_mode=WAL;
            PRAGMA wal_autocheckpoint=0;
            CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL);
            CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
            PRAGMA wal_checkpoint(TRUNCATE);
            BEGIN;
            INSERT INTO sessions VALUES ('wal-only','cli',1);
            INSERT INTO messages VALUES (1,'wal-only','user','committed in WAL');
            COMMIT;
        ",
            )
            .unwrap();

        // Copy before closing the writer, which would checkpoint the pending pages.
        let source = root.join("state.db");
        let wal = root.join("state.db-wal");
        std::fs::copy(root.join("live.db"), &source).unwrap();
        assert!(
            UpstreamHistory::open(&source)
                .unwrap()
                .sessions()
                .unwrap()
                .is_empty()
        );
        std::fs::copy(root.join("live.db-wal"), &wal).unwrap();
        drop(writer);
        let main_bytes = std::fs::read(&source).unwrap();
        let wal_bytes = std::fs::read(&wal).unwrap();
        let alias = root.join("mercury.db-shm");
        std::fs::hard_link(&wal, &alias).unwrap();

        let error = import(&source, root)
            .err()
            .expect("must reject the WAL alias");
        assert!(error.to_string().contains("mercury.db-shm"), "{error:#}");
        assert!(!root.join(mercury_engine::db::FILE).exists());
        assert_eq!(std::fs::read(&source).unwrap(), main_bytes);
        assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes);
        assert_eq!(std::fs::read(&alias).unwrap(), wal_bytes);
        let reopened = UpstreamHistory::open(&source).unwrap();
        assert_eq!(
            reopened.read_session("wal-only").unwrap().messages[0].content,
            "committed in WAL"
        );
        let report = import(&source, &root.join("separate")).unwrap();
        assert_eq!((report.imported, report.failed), (1, 0));
        assert_eq!(std::fs::read(&wal).unwrap(), wal_bytes);
    }

    #[test]
    fn source_shared_memory_and_inactive_journal_are_protected_too() {
        for suffix in ["-shm", "-journal"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let source = root.join("history");
            write_history(&source);
            let companion = root.join(format!("history{suffix}"));
            let original = [0_u8; 32];
            std::fs::write(&companion, original).unwrap();
            std::fs::hard_link(&companion, root.join("mercury.db-wal")).unwrap();
            let error = import(&source, root)
                .err()
                .expect("must reject a sidecar alias");
            assert!(error.to_string().contains("mercury.db-wal"), "{error:#}");
            assert_eq!(std::fs::read(&companion).unwrap(), original);
            assert!(!root.join(mercury_engine::db::FILE).exists());
        }
    }

    #[test]
    fn unrelated_database_names_are_valid_import_sources() {
        for name in [
            "mercury.db-wal.backup",
            "other.db-journal",
            "mercury.db-copy",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join(name);
            write_history(&source);
            let original = std::fs::read(&source).unwrap();
            let report = import(&source, temp.path()).unwrap();
            assert_eq!((report.imported, report.failed), (1, 0), "{name}");
            assert_eq!(std::fs::read(&source).unwrap(), original);
        }
    }

    #[test]
    fn local_import_reports_partial_failure_and_retries_without_duplicates() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("old profile.db");
        let root = temp.path().join("destination");
        let library = Library::open(&root).unwrap();
        let project = library.add_project(temp.path()).unwrap();
        Connection::open(&source).unwrap().execute_batch("
            CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL);
            CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);
            INSERT INTO sessions VALUES ('bad','cli',3), ('good','desktop',2), ('worker','subagent',1);
            INSERT INTO messages VALUES (1,'bad',NULL,'missing role'), (2,'good','user','private prompt');
        ").unwrap();
        let args = [
            "--all",
            source.to_str().unwrap(),
            "--data-dir",
            root.to_str().unwrap(),
            "--project",
            &project.id,
            "--json",
        ];
        let options = parse(arguments(&args)).unwrap().unwrap();
        assert!(options.json);
        let report = execute(options).unwrap();
        assert_eq!(
            (report.imported, report.already_imported, report.failed),
            (1, 0, 1)
        );
        assert!(report.first_failure.as_deref().unwrap().contains("bad"));
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("private prompt")
        );
        assert!(run(arguments(&args)).is_err());
        assert_eq!(library.sessions(Some(&project.id)).unwrap().len(), 1);
        assert_eq!(library.sessions(None).unwrap().len(), 1);
    }
}
