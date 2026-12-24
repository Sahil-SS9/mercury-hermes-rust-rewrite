//! Local delivery of protocol links to the first running desktop process.
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
#[cfg(unix)]
use cap_std::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, Permissions, PermissionsExt};
use fs2::FileExt;
use std::{
    fs,
    io::{self, Read, Write},
    path::Path,
};

const QUEUE: &str = "mercury-handoffs";
const LOCK: &str = "mercury-handoff.lock";
const MAX_LINK: usize = 4096;

pub(super) struct HandoffLock(fs::File);

impl Drop for HandoffLock {
    fn drop(&mut self) {
        // A duplicate descriptor can keep the file open after this guard is dropped.
        let _ = FileExt::unlock(&self.0);
    }
}

fn profile(root: &Path) -> io::Result<Dir> {
    fs::create_dir_all(root)?;
    Dir::open_ambient_dir(root, cap_std::ambient_authority())
}

// Never follow a link or change permissions on a second name for another file.
fn check_file(info: &Metadata) -> io::Result<()> {
    if !info.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    if info.nlink() != 1 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn check_identity(before: &Metadata, opened: &Metadata) -> io::Result<()> {
    #[cfg(unix)]
    if (before.dev(), before.ino()) != (opened.dev(), opened.ino()) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    if before.file_type() != opened.file_type() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(())
}

fn private_file() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options
}

fn existing_file(dir: &Dir, path: &Path, write: bool) -> io::Result<File> {
    let before = dir.symlink_metadata(path)?;
    check_file(&before)?;
    let file = dir.open_with(path, OpenOptions::new().read(true).write(write))?;
    let opened = file.metadata()?;
    check_file(&opened)?;
    check_identity(&before, &opened)?;
    Ok(file)
}

pub(super) fn acquire(root: &Path) -> Option<HandoffLock> {
    let dir = profile(root).ok()?;
    let file = dir
        .open_with(LOCK, private_file().read(true))
        .or_else(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => existing_file(&dir, Path::new(LOCK), true),
            _ => Err(error),
        })
        .ok()?;
    let file = file.into_std();
    file.try_lock_exclusive().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .ok()?;
    }
    Some(HandoffLock(file))
}

// The desktop checks this folder even when the queue is empty. Only a legacy
// mode needs a metadata write. The high bits describe the kind of file.
#[cfg(unix)]
fn queue_needs_repair(mode: u32) -> bool {
    mode & 0o777 != 0o700
}

fn open_queue(root: &Path, create: bool) -> io::Result<Dir> {
    let parent = if create {
        let parent = profile(root)?;
        let mut builder = cap_std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        parent.create_dir_with(QUEUE, &builder)?;
        parent
    } else {
        Dir::open_ambient_dir(root, cap_std::ambient_authority())?
    };
    let before = parent.symlink_metadata(QUEUE)?;
    if !before.is_dir() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let queue = parent.open_dir(QUEUE)?;
    let opened = queue.dir_metadata()?;
    check_identity(&before, &opened)?;
    #[cfg(unix)]
    if queue_needs_repair(opened.permissions().mode()) {
        queue.set_permissions(".", Permissions::from_mode(0o700))?;
    }
    Ok(queue)
}

pub(super) const LAUNCH: &str = "mercury://launch";

/// Only the authority identifies a launch request. Never forward its path or query.
pub(super) fn canonical_link(uri: &str) -> Option<&str> {
    if let Some((scheme, rest)) = uri.split_once("://")
        && scheme.eq_ignore_ascii_case("mercury")
        && rest.split(['/', '?', '#']).next()?.eq_ignore_ascii_case("launch")
    {
        return Some(LAUNCH);
    }
    (uri.len() <= MAX_LINK && uri.starts_with("mercury://gateway-sign-in?")).then_some(uri)
}

pub(super) fn argument_link(args: impl Iterator<Item = String>) -> Option<String> {
    let mut sign_in = None;
    for arg in args {
        match canonical_link(&arg) {
            Some(LAUNCH) => return Some(LAUNCH.to_owned()),
            Some(_) if sign_in.is_none() => sign_in = Some(arg),
            _ => {}
        }
    }
    sign_in
}

/// The browser sign-in link this launch was opened with. A launch request outranks it.
pub(super) fn sign_in_argument(args: impl Iterator<Item = String>) -> String {
    argument_link(args).filter(|link| link != LAUNCH).unwrap_or_default()
}

pub(super) fn send(root: &Path, uri: &str) -> Result<(), String> {
    let uri = canonical_link(uri).ok_or("Invalid Mercury link.")?;
    enqueue(root, uri).map_err(|e| e.to_string())
}

fn enqueue(root: &Path, uri: &str) -> io::Result<()> {
    let queue = open_queue(root, true)?;
    let id = uuid::Uuid::new_v4();
    let temporary = format!("{id}.tmp");
    let mut file = queue.open_with(&temporary, &private_file())?;
    let written = file.write_all(uri.as_bytes());
    drop(file);
    if let Err(error) = written.and_then(|()| queue.rename(&temporary, &queue, format!("{id}.uri")))
    {
        let _ = queue.remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

pub(super) fn receive(root: &Path) -> Option<String> {
    let queue = open_queue(root, false).ok()?;
    for entry in queue.entries().ok()?.flatten() {
        let name = entry.file_name();
        let path = Path::new(&name);
        if path.extension().and_then(|s| s.to_str()) != Some("uri") {
            continue;
        }
        let Ok(file) = existing_file(&queue, path, false) else {
            continue;
        };
        let mut value = String::new();
        let read = file.take(MAX_LINK as u64 + 1).read_to_string(&mut value);
        if queue.remove_file(path).is_ok()
            && read.is_ok()
            && value.len() <= MAX_LINK
            && let Some(link) = canonical_link(&value)
        {
            return Some(link.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn the_first_sign_in_link_is_kept_unless_a_launch_request_comes_too() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>().into_iter();
        let first = "mercury://gateway-sign-in?request=first";
        let second = "mercury://gateway-sign-in?request=second";
        assert_eq!(argument_link(args(&["mercury", first, second])).as_deref(), Some(first));
        assert_eq!(sign_in_argument(args(&["mercury", first, second])), first);
        assert_eq!(sign_in_argument(args(&["mercury", first, LAUNCH])), "");
        assert_eq!(sign_in_argument(args(&["mercury"])), "");
    }

    #[test]
    fn launch_handoffs_discard_everything_after_the_host() {
        let profile = tempfile::tempdir().unwrap();
        assert_eq!(argument_link(["mercury://gateway-sign-in?request=existing", "mercury://launch/?ignored"].map(str::to_owned).into_iter()).as_deref(), Some(LAUNCH));
        for uri in [LAUNCH, "mercury://launch/", "MERCURY://LAUNCH?route=chat", "mercury://launch/%#settings"] {
            send(profile.path(), uri).unwrap();
            assert_eq!(receive(profile.path()).as_deref(), Some(LAUNCH));
            assert!(receive(profile.path()).is_none());
        }
        for uri in ["mercury://launcher", "mercury://open/launch", "other://launch", "mercury://launch@example.com"] {
            assert!(send(profile.path(), uri).is_err());
        }
    }

    #[tokio::test]
    async fn launch_restores_the_existing_window_after_boot_without_changing_the_chat() {
        use crate::{Mercury, Message, Screen};
        use iced::futures::StreamExt;
        if !crate::interaction_tests::in_isolated_profile() { return; }
        let (mut app, _) = Mercury::new();
        app.screen = Screen::Starmap;
        let root = app.library.as_ref().unwrap().root().to_owned();
        let main = app.webview.window.unwrap();
        send(&root, "mercury://launch/%?chat=new").unwrap();
        assert!(iced_runtime::task::into_stream(app.update_inner(Message::HandoffTick)).is_none());
        let _ = app.update(Message::WindowId(Some(main)));
        let _ = app.update(Message::WindowId(Some(iced::window::Id::unique())));
        send(&root, "mercury://launch/another/chat").unwrap();
        let mut actions = iced_runtime::task::into_stream(app.update_inner(Message::HandoffTick)).unwrap();
        let (mut restored, mut focused) = (false, false);
        while let Some(iced_runtime::Action::Window(action)) = actions.next().await {
            match action {
                iced_runtime::window::Action::Minimize(id, false) if id == main => restored = true,
                iced_runtime::window::Action::GainFocus(id) if id == main => focused = true,
                _ => {}
            }
        }
        assert!(restored && focused);
        assert_eq!(app.screen, Screen::Starmap);
    }

    #[test]
    fn running_instance_receives_link_once() {
        let root = tempfile::tempdir().unwrap();
        let guard = acquire(root.path()).unwrap();
        assert!(acquire(root.path()).is_none());
        let link = "mercury://gateway-sign-in?gateway=https%3A%2F%2Fexample.com&request=abcdefgh";
        send(root.path(), link).unwrap();
        assert_eq!(receive(root.path()).as_deref(), Some(link));
        assert!(receive(root.path()).is_none());
        let duplicate = guard.0.try_clone().unwrap();
        drop(guard);
        assert!(acquire(root.path()).is_some());
        drop(duplicate);
    }

    #[cfg(unix)]
    #[test]
    fn desktop_handoff_files_are_private_even_after_an_upgrade() {
        use std::os::unix::fs::PermissionsExt;

        assert!(queue_needs_repair(0o40755));
        assert!(queue_needs_repair(0o40710));
        assert!(!queue_needs_repair(0o40700));
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let queue = root.join("mercury-handoffs");
        let lock = root.join("mercury-handoff.lock");
        let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;
        let uri = "mercury://gateway-sign-in?request=local-fixture";
        for existing in [false, true] {
            if existing {
                fs::set_permissions(&queue, fs::Permissions::from_mode(0o755)).unwrap();
                fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
            }
            let _guard = acquire(root).unwrap();
            assert_eq!(mode(&lock), 0o600);
            send(root, uri).unwrap();
            assert_eq!(mode(&queue), 0o700);
            let mut entries = fs::read_dir(&queue).unwrap();
            let item = entries.next().unwrap().unwrap().path();
            assert_eq!(mode(&item), 0o600);
            assert!(entries.next().is_none());
            assert_eq!(receive(root).as_deref(), Some(uri));
            assert!(receive(root).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn desktop_handoffs_do_not_use_links_to_other_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        let outside = tempfile::tempdir().unwrap();
        let other = outside.path().join("keep.uri");
        fs::write(&other, LAUNCH).unwrap();
        fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
        let mode = || other.metadata().unwrap().permissions().mode() & 0o777;
        let queue = root.join("mercury-handoffs");
        symlink(outside.path(), &queue).unwrap();
        assert!(send(root, LAUNCH).is_err());
        assert!(receive(root).is_none());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 1);
        fs::remove_file(&queue).unwrap();
        fs::create_dir(&queue).unwrap();
        symlink(&other, queue.join("linked.uri")).unwrap();
        fs::hard_link(&other, queue.join("copied.uri")).unwrap();
        assert!(receive(root).is_none());

        let lock = root.join("mercury-handoff.lock");
        symlink(&other, &lock).unwrap();
        assert!(acquire(root).is_none());
        fs::remove_file(&lock).unwrap();
        fs::hard_link(&other, &lock).unwrap();
        assert!(acquire(root).is_none());
        assert_eq!(mode(), 0o644);
        assert_eq!(fs::read_to_string(&other).unwrap(), LAUNCH);
    }

    #[test]
    fn unfinished_and_oversized_links_do_not_reach_the_window() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path();
        assert!(receive(root).is_none());
        let queue = root.join("mercury-handoffs");
        assert!(!queue.exists());
        let mut link = String::from("mercury://gateway-sign-in?request=");
        link.push_str(&"x".repeat(4096 - link.len()));
        send(root, &link).unwrap();
        assert_eq!(receive(root).as_deref(), Some(link.as_str()));
        link.push('x');
        assert!(send(root, &link).is_err());
        fs::write(queue.join("long.uri"), &link).unwrap();
        fs::write(queue.join("bad.uri"), [0xff]).unwrap();
        fs::write(queue.join("pending.tmp"), LAUNCH).unwrap();
        fs::create_dir(queue.join("folder.uri")).unwrap();
        assert!(receive(root).is_none());
        assert!(!queue.join("long.uri").exists());
        assert!(!queue.join("bad.uri").exists());
        assert!(queue.join("folder.uri").is_dir());
        assert_eq!(fs::read_to_string(queue.join("pending.tmp")).unwrap(), LAUNCH);
    }

    #[cfg(unix)]
    #[test]
    fn an_entry_replaced_before_open_does_not_keep_its_identity() {
        let profile = tempfile::tempdir().unwrap();
        let dir = super::profile(profile.path()).unwrap();
        fs::write(profile.path().join("a"), LAUNCH).unwrap();
        fs::write(profile.path().join("b"), LAUNCH).unwrap();
        let first = dir.symlink_metadata("a").unwrap();
        let other = dir.open("b").unwrap().metadata().unwrap();
        assert!(super::check_identity(&first, &other).is_err());
        assert!(super::check_identity(&first, &first).is_ok());
    }
}
