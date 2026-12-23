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

fn check_destination(source: &Path, root: &Path) -> Result<()> {
    // Creating a missing directory can make `missing/..` resolve to an existing
    // profile. Refuse ambiguous roots before Library::open creates anything.
    ensure!(
        root.try_exists()? || !root.components().any(|part| part == Component::ParentDir),
        "Use a resolved destination directory without missing components before '..'"
    );
    let destination = root.join(mercury_engine::db::FILE);
    if destination.try_exists()? {
        ensure!(
            !same_file::is_same_file(source, &destination)
                .context("Could not compare the history file and destination database")?,
            "The history file and destination database must be different files"
        );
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
    check_destination(history.database(), &root)?;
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

    #[test]
    fn the_destination_cannot_alias_or_modify_the_history_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let source = root.join(mercury_engine::db::FILE);
        Connection::open(&source)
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
        let original = std::fs::read(&source).unwrap();
        let alias = root.join("alias.db");
        std::fs::hard_link(&source, &alias).unwrap();
        let import = |path: &Path, destination: &Path| {
            execute(Options {
                source: Some(path.to_owned()),
                root: Some(destination.to_owned()),
                ..Options::default()
            })
        };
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
