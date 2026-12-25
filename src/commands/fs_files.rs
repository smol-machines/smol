//! Copy, list and delete files in a filesystem without keeping it mounted.
//!
//! Each command mounts the filesystem on a private folder, works there and
//! unmounts. Files can come from another computer or an agent, so a link inside
//! the filesystem must never lead one of these commands outside of it.
use super::common::format_bytes;
use anyhow::{anyhow, bail, Context, Result};
use smol_cloud::{
    blocking::Client,
    filesystem::{self, Mount, MountMode},
    ErrorKind,
};
use std::{
    fs,
    io::{self, IsTerminal},
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Mutex,
    },
    time::{Duration, Instant},
};

/// Clean files kept while a command runs. Edits past it upload as they are made.
const CACHE: &str = "2GiB";

/// Files copied at once. A Mac mount makes every change durable before it
/// answers, and changes made together share that wait.
const PARALLEL: usize = 32;

/// Set by Ctrl-C, so a copy stops and still unmounts. A second one kills.
static STOP: AtomicBool = AtomicBool::new(false);

fn stop_on_interrupt() {
    #[cfg(unix)]
    {
        extern "C" fn stop(signal: libc::c_int) {
            STOP.store(true, Ordering::Relaxed);
            // SAFETY: signal is async-signal-safe.
            unsafe { libc::signal(signal, libc::SIG_DFL) };
        }
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores an atomic and resets itself.
            unsafe { libc::signal(signal, stop as *const () as libc::sighandler_t) };
        }
    }
}
fn stopped() -> io::Result<()> {
    if STOP.load(Ordering::Relaxed) {
        return Err(io::Error::other("stopped before everything was copied"));
    }
    Ok(())
}

/// `NAME` or `NAME:/PATH`.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub name: String,
    /// Relative to the filesystem's root. Empty means the root itself.
    path: PathBuf,
    /// The path was written with a trailing slash, so it names a folder.
    folder: bool,
    /// A path was given, even if only `/`.
    pub has_path: bool,
}

impl std::str::FromStr for Target {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let (name, path) = match s.split_once(':') {
            Some((name, path)) => (name, Some(path)),
            None => (s, None),
        };
        filesystem::validate(name)
            .map_err(|e| format!("'{name}' is not a filesystem name. {e}"))?;
        let mut clean = PathBuf::new();
        for part in Path::new(path.unwrap_or_default()).components() {
            match part {
                Component::Normal(part) => clean.push(part),
                Component::RootDir | Component::CurDir => {}
                _ => return Err(format!("'{s}' must be a path inside the filesystem")),
            }
        }
        Ok(Self {
            name: name.into(),
            path: clean,
            folder: path.is_some_and(|p| p.is_empty() || p.ends_with('/')),
            has_path: path.is_some(),
        })
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.path.as_os_str().is_empty() {
            return f.write_str(&self.name);
        }
        write!(f, "{}:/{}", self.name, self.path.display())
    }
}

/// Why the service refused the mount, as far as it told us.
#[derive(Default)]
struct Refusal {
    held: bool,
    empty: bool,
    error: Option<smol_cloud::Error>,
}

/// Mount `name` on a private folder, run `work` there and unmount. `None` when
/// a reader finds a filesystem that nothing was ever written to.
fn with_mount<T: Send>(
    cloud: &Client,
    name: &str,
    mode: MountMode,
    work: impl FnOnce(&Path) -> Result<T> + Send,
) -> Result<Option<T>> {
    stop_on_interrupt();
    let mut refusal = Refusal::default();
    let mut broker = |msg: Option<serde_json::Value>| {
        let action = msg.as_ref().map(|m| m["action"].clone());
        // A writer that is closing gives the filesystem up itself.
        let session = action.is_some_and(|a| a != "release");
        match cloud.mount_message(name, mode, msg) {
            // The first request claims a free filesystem and nothing more. Going
            // on would take write access from whoever has it, so stop there.
            Ok(state) if session && mode == MountMode::Writer && state["writer"] == false => {
                refusal.held = true;
                None
            }
            Ok(state) if session && mode == MountMode::Reader && state["revision"] == 0 => {
                refusal.empty = true;
                None
            }
            Ok(state) => Some(state),
            Err(e) => {
                refusal.error = Some(e);
                None
            }
        }
    };
    // Kept, not dropped as a TempDir: its cleanup deletes what is inside, which
    // is the filesystem itself if the unmount failed.
    let dir = tempfile::Builder::new()
        .prefix("smol-fs-")
        .tempdir()?
        .keep();
    let mounted = Mount::attach_with_mode(None, name, &dir, CACHE, mode, &mut broker);
    let mut mount = match mounted {
        Ok(mount) => mount,
        Err(e) => {
            let _ = fs::remove_dir(&dir);
            return match refusal {
                Refusal { empty: true, .. } => Ok(None),
                Refusal { held: true, .. } => bail!(
                    "{name} is open for writing somewhere else. Copy the files into the folder \
                     where it is mounted, or unmount it there first."
                ),
                Refusal { error: Some(e), .. } if e.kind() == ErrorKind::NotFound => {
                    bail!("There is no filesystem named {name}. Run smol fs ls to see yours.")
                }
                Refusal { error: Some(e), .. } => Err(e.into()),
                _ => Err(e.into()),
            };
        }
    };
    let result = std::thread::scope(|scope| {
        let (done, finished) = mpsc::channel();
        let dir = &dir;
        scope.spawn(move || {
            let result = work(dir);
            // Publishes what was copied. Also after an error, so the mount never stays.
            let closed = close(dir);
            let _ = done.send(match (result, closed) {
                (Err(e), _) => Err(e),
                (Ok(_), Err(e)) => Err(anyhow!(e).context(format!(
                    "The changes could not be saved to {name}. It is still mounted at {}",
                    dir.display()
                ))),
                (Ok(value), Ok(_)) => Ok(value),
            });
        });
        let mut alive = true;
        loop {
            match finished.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("The copy stopped early."),
                Err(mpsc::RecvTimeoutError::Timeout) if alive => {
                    alive = mount.service(&mut broker).unwrap_or(false);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    });
    let _ = fs::remove_dir(&dir);
    if refusal.held {
        bail!(
            "Another computer took over writing to {name} before the copy finished. Run it again."
        );
    }
    result.map(Some)
}

/// Upload what is left and unmount. The mount answers within two minutes, which
/// a slow connection can exceed, so ask again for as long as bytes are moving.
fn close(dir: &Path) -> smol_cloud::Result<String> {
    let left = || -> Option<u64> {
        let status = filesystem::control("status", dir).ok()?;
        let field = |name| status.split_whitespace().find_map(|f| f.strip_prefix(name));
        field("dirty_bytes=")?.parse().ok()
    };
    let mut before = left();
    let waiting = io::stderr().is_terminal() && before.is_some_and(|b| b > 32 << 20);
    if waiting {
        let left = format_bytes(before.unwrap_or_default());
        eprint!("Uploading the last {left}...");
    }
    let result = loop {
        let result = filesystem::control("unmount", dir);
        let now = left();
        if result.is_ok() || now.is_none() || now >= before {
            break result;
        }
        before = now;
    };
    if waiting {
        eprint!("\r{:40}\r", "");
    }
    result
}

/// macOS tags what a program creates, and on a mount the tag becomes a file of
/// its own (`._NAME`). Delete the ones that hold nothing but that tag.
#[cfg(target_os = "macos")]
fn drop_tags(dir: &Path) -> io::Result<()> {
    const TAG: &[u8] = b"com.apple.provenance\0";
    // Offsets in an AppleDouble file: its number of attributes, then the first one's name.
    let only_tag = |b: &[u8]| {
        b.starts_with(&[0, 5, 0x16, 7]) && b.get(118..120) == Some(&[0, 1]) && {
            b.get(131..131 + TAG.len()) == Some(TAG)
        }
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b"._")
            && entry.metadata()?.len() <= 4096
            && only_tag(&fs::read(entry.path())?)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// `path` with every link resolved, which must still be inside `root`.
fn inside(root: &Path, path: &Path) -> Result<PathBuf> {
    let real = path
        .canonicalize()
        .with_context(|| shown(root, path).display().to_string())?;
    if !real.starts_with(root) {
        bail!(
            "{} is a link that leads outside the folder.",
            shown(root, path).display()
        );
    }
    Ok(real)
}
fn shown<'a>(root: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(root).unwrap_or(path)
}

/// The folder at `root/path`, created where missing and never through a link
/// that leads outside `root`.
fn folder_at(root: &Path, path: &Path) -> Result<PathBuf> {
    let mut dir = root.to_path_buf();
    for part in path.components() {
        let next = dir.join(part);
        match fs::create_dir(&next) {
            Ok(()) => dir = next,
            Err(e) if fs::symlink_metadata(&next).is_err() => {
                return Err(e).with_context(|| shown(root, &next).display().to_string())
            }
            Err(_) => dir = inside(root, &next)?,
        }
        if !dir.is_dir() {
            bail!("{} is a file, not a folder.", shown(root, &dir).display());
        }
    }
    Ok(dir)
}

#[derive(Default)]
struct Copied {
    files: usize,
    bytes: u64,
}

/// Copy a file, a link or a folder's contents to `root/path`. Files that are
/// already there are replaced and everything else is left alone.
fn copy(from: &Path, root: &Path, path: &Path) -> Result<Copied> {
    let meta = fs::symlink_metadata(from).with_context(|| from.display().to_string())?;
    let mut files = Vec::new();
    let mut folders = Vec::new();
    #[cfg(target_os = "macos")]
    let mut touched = Vec::new();
    if meta.is_dir() {
        let mut pending = vec![(from.to_path_buf(), path.to_path_buf(), meta)];
        while let Some((source, target, meta)) = pending.pop() {
            stopped()?;
            let dir = folder_at(root, &target)?;
            #[cfg(target_os = "macos")]
            touched.push(dir.clone());
            for entry in fs::read_dir(&source).with_context(|| source.display().to_string())? {
                let entry = entry?;
                let meta = entry.metadata()?;
                if meta.is_dir() {
                    pending.push((entry.path(), target.join(entry.file_name()), meta));
                } else {
                    files.push((entry.path(), dir.join(entry.file_name()), meta));
                }
            }
            // The root of the copy keeps the mode it has: it is not part of the contents.
            if target != path {
                folders.push((dir, meta));
            }
        }
    } else {
        let name = path.file_name().context("Name the file to write")?;
        let dir = folder_at(root, path.parent().unwrap_or(Path::new("")))?;
        files.push((from.to_path_buf(), dir.join(name), meta));
    }

    let total: u64 = files.iter().map(|(_, _, m)| m.len()).sum();
    let next = AtomicUsize::new(0);
    let bytes = AtomicU64::new(0);
    let failed = Mutex::new(None);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..files.len().min(PARALLEL))
            .map(|_| {
                scope.spawn(|| {
                    while failed.lock().unwrap().is_none() {
                        let Some((from, to, meta)) =
                            files.get(next.fetch_add(1, Ordering::Relaxed))
                        else {
                            break;
                        };
                        if let Err(e) = stopped().and_then(|()| copy_one(from, to, meta, &bytes)) {
                            let e =
                                anyhow!(e).context(format!("Could not copy {}", from.display()));
                            failed.lock().unwrap().get_or_insert(e);
                        }
                    }
                })
            })
            .collect();
        let mut drawn = Instant::now();
        let mut lines = false;
        while io::stderr().is_terminal() && workers.iter().any(|w| !w.is_finished()) {
            std::thread::sleep(Duration::from_millis(50));
            if drawn.elapsed() > Duration::from_secs(1) {
                drawn = Instant::now();
                lines = true;
                let done = format_bytes(bytes.load(Ordering::Relaxed));
                eprint!("\r{done} of {}   ", format_bytes(total));
            }
        }
        if lines {
            eprint!("\r{:40}\r", "");
        }
    });
    if let Some(e) = failed.into_inner().unwrap() {
        return Err(e);
    }
    // Deepest first, and only now: a read-only folder refuses new files.
    #[cfg(unix)]
    for (dir, meta) in folders.iter().rev() {
        fs::set_permissions(dir, meta.permissions())?;
    }
    #[cfg(not(unix))]
    drop(folders);
    #[cfg(target_os = "macos")]
    {
        touched.extend(path.ancestors().skip(1).map(|p| root.join(p)));
        for dir in &touched {
            drop_tags(dir)?;
        }
    }
    Ok(Copied {
        files: files.len(),
        bytes: bytes.into_inner(),
    })
}

fn copy_one(from: &Path, to: &Path, meta: &fs::Metadata, bytes: &AtomicU64) -> io::Result<()> {
    // Replaced rather than rewritten: opening what is there would follow a link,
    // and fails on a read-only file such as a git object.
    match fs::symlink_metadata(to) {
        Ok(old) if old.is_dir() => {
            return Err(io::Error::other("a folder with this name is in the way"))
        }
        Ok(_) => fs::remove_file(to)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if meta.is_symlink() {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(fs::read_link(from)?, to);
        #[cfg(not(unix))]
        return Err(io::Error::other("links cannot be copied on Windows"));
    }
    if !meta.is_file() {
        return Err(io::Error::other(
            "only files, folders and links can be copied",
        ));
    }
    // Not fs::copy: on macOS it also copies attributes, as extra `._` files.
    let mut source = fs::File::open(from)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(meta.permissions().mode() & 0o777);
    }
    let mut target = options.open(to)?;
    let mut buffer = vec![0; 256 * 1024];
    loop {
        stopped()?;
        let read = io::Read::read(&mut source, &mut buffer)?;
        if read == 0 {
            break;
        }
        io::Write::write_all(&mut target, &buffer[..read])?;
        bytes.fetch_add(read as u64, Ordering::Relaxed);
    }
    // Only what the umask withheld: a change of mode costs as much as the file.
    #[cfg(unix)]
    if target.metadata()?.permissions() != meta.permissions() {
        target.set_permissions(meta.permissions())?;
    }
    if let Ok(modified) = meta.modified() {
        target.set_modified(modified)?;
    }
    Ok(())
}

fn report(copied: &Copied, to: &str, started: Instant) {
    println!(
        "Copied {} {} ({}) to {to} in {:.1}s",
        copied.files,
        if copied.files == 1 { "file" } else { "files" },
        format_bytes(copied.bytes),
        started.elapsed().as_secs_f64()
    );
}

/// Where a file lands: inside `to` when that is a folder, otherwise at `to`.
fn landing(from: &Path, to: &Path, folder: bool) -> Result<PathBuf> {
    if !folder {
        return Ok(to.to_path_buf());
    }
    Ok(to.join(from.file_name().context("Name a file or a folder")?))
}

pub fn put(cloud: &Client, from: &Path, to: &Target) -> Result<()> {
    // Resolved up front: a missing source should not create a filesystem.
    let from = from
        .canonicalize()
        .with_context(|| from.display().to_string())?;
    let started = Instant::now();
    match cloud.create_filesystem_volume(&to.name, true) {
        Ok(()) => println!("Created {}", to.name),
        Err(e) if e.kind() == ErrorKind::Conflict => {}
        Err(e) => return Err(e.into()),
    }
    let copied = with_mount(cloud, &to.name, MountMode::Writer, |dir| {
        let root = dir.canonicalize()?;
        let path = if from.is_dir() {
            to.path.clone()
        } else {
            let folder = to.folder || root.join(&to.path).is_dir();
            landing(&from, &to.path, folder)?
        };
        copy(&from, &root, &path)
    })?
    .unwrap_or_default();
    report(&copied, &to.to_string(), started);
    Ok(())
}

pub fn get(cloud: &Client, from: &Target, to: Option<&Path>) -> Result<()> {
    let started = Instant::now();
    let done = with_mount(cloud, &from.name, MountMode::Reader, |dir| {
        let root = dir.canonicalize()?;
        let source = inside(&root, &root.join(&from.path))?;
        let target = if source.is_dir() {
            let name = from.path.file_name().unwrap_or(from.name.as_ref());
            to.map_or_else(|| PathBuf::from(name), Path::to_path_buf)
        } else {
            // Named after what was asked for, which can be a link to the file.
            let to = to.unwrap_or(Path::new("."));
            let folder = to.is_dir() || to.to_string_lossy().ends_with(std::path::is_separator);
            landing(&from.path, to, folder)?
        };
        let (base, path) = if source.is_dir() {
            (target.as_path(), Path::new(""))
        } else {
            let name = target.file_name().context("Name the file to write")?;
            let parent = target.parent().filter(|p| !p.as_os_str().is_empty());
            (parent.unwrap_or(Path::new(".")), Path::new(name))
        };
        fs::create_dir_all(base).with_context(|| base.display().to_string())?;
        let copied = copy(&source, &base.canonicalize()?, path)?;
        Ok((copied, target))
    })?;
    match done {
        Some((copied, target)) => report(&copied, &target.display().to_string(), started),
        None => println!("{} is empty.", from.name),
    }
    Ok(())
}

pub fn ls(cloud: &Client, target: &Target) -> Result<()> {
    let rows = with_mount(cloud, &target.name, MountMode::Reader, |dir| {
        let root = dir.canonicalize()?;
        let path = inside(&root, &root.join(&target.path))?;
        let mut rows = Vec::new();
        if path.is_dir() {
            for entry in fs::read_dir(&path)? {
                let entry = entry?;
                rows.push(row(
                    &entry.file_name().to_string_lossy(),
                    &entry.metadata()?,
                ));
            }
        } else {
            let name = target.path.file_name().unwrap_or_default();
            rows.push(row(&name.to_string_lossy(), &fs::metadata(&path)?));
        }
        rows.sort_by(|a, b| a.2.cmp(&b.2));
        Ok(rows)
    })?
    .unwrap_or_default();
    if rows.is_empty() {
        println!("{target} is empty.");
        return Ok(());
    }
    println!("{:>10}  {:<16}  NAME", "SIZE", "MODIFIED");
    for (size, modified, name) in rows {
        println!("{size:>10}  {modified:<16}  {name}");
    }
    Ok(())
}

/// Size, time and name as `ls` prints them. A folder has no size of its own.
fn row(name: &str, meta: &fs::Metadata) -> (String, String, String) {
    let modified = meta
        .modified()
        .map(|t| {
            chrono::DateTime::<chrono::Local>::from(t)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default();
    // A name can hold anything, and this is printed to a terminal.
    let name: String = name
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if meta.is_dir() {
        ("-".into(), modified, format!("{name}/"))
    } else {
        (format_bytes(meta.len()), modified, name)
    }
}

/// Delete one file, or with `folders` a folder and everything in it.
pub fn rm(cloud: &Client, target: &Target, folders: bool) -> Result<()> {
    let name = target.path.file_name().with_context(|| {
        format!(
            "Name a file or a folder. To delete the whole filesystem run: smol fs rm {} --yes",
            target.name
        )
    })?;
    with_mount(cloud, &target.name, MountMode::Writer, |dir| {
        let root = dir.canonicalize()?;
        let parent = inside(
            &root,
            &root.join(target.path.parent().unwrap_or(Path::new(""))),
        )?;
        let path = parent.join(name);
        let meta = fs::symlink_metadata(&path).with_context(|| target.to_string())?;
        if !meta.is_dir() {
            fs::remove_file(&path)?;
        } else if folders {
            fs::remove_dir_all(&path)?;
        } else {
            bail!("{target} is a folder. Pass --yes to delete it and everything in it.");
        }
        Ok(())
    })?;
    println!("Deleted {target}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(s: &str) -> Target {
        s.parse().unwrap()
    }

    #[test]
    fn a_target_is_a_name_and_a_path_inside_it() {
        assert_eq!(target("work").path, Path::new(""));
        assert!(!target("work").has_path && target("work:/").has_path);
        assert_eq!(target("work:/a/./b").path, Path::new("a/b"));
        assert_eq!(target("work:a/b"), target("work:/a/b"));
        assert!(target("work:/a/").folder && !target("work:/a").folder);
        assert_eq!(target("work:/a/b/").to_string(), "work:/a/b");
        for bad in ["", "Work", "./dir", "work:/../x", "work:/a/../../x"] {
            assert!(bad.parse::<Target>().is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_copies_with_modes_links_and_read_only_files() {
        use std::os::unix::fs::PermissionsExt;
        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        let root = to.path().canonicalize().unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        fs::create_dir_all(from.path().join("a/locked")).unwrap();
        fs::write(from.path().join("a/locked/object"), b"one").unwrap();
        fs::write(from.path().join("run"), b"#!").unwrap();
        std::os::unix::fs::symlink("run", from.path().join("link")).unwrap();
        for (path, bits) in [("run", 0o755), ("a/locked/object", 0o444)] {
            let permissions = fs::Permissions::from_mode(bits);
            fs::set_permissions(from.path().join(path), permissions).unwrap();
        }
        fs::write(root.join("kept"), b"kept").unwrap();
        // Twice: the second copy replaces the read-only file.
        for _ in 0..2 {
            let copied = copy(from.path(), &root, Path::new("")).unwrap();
            assert_eq!((copied.files, copied.bytes), (3, 5));
        }
        assert_eq!(fs::read(root.join("a/locked/object")).unwrap(), b"one");
        assert_eq!(mode(&root.join("a/locked/object")), 0o444);
        assert_eq!(mode(&root.join("run")), 0o755);
        assert_eq!(fs::read_link(root.join("link")).unwrap(), Path::new("run"));
        assert_eq!(fs::read(root.join("kept")).unwrap(), b"kept");
    }

    // An agent can leave any link in a filesystem. None may reach the files of
    // the person who copies to or from it.
    #[cfg(unix)]
    #[test]
    fn links_never_lead_a_copy_outside() {
        let outside = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        let from = tempfile::tempdir().unwrap();
        let root = to.path().canonicalize().unwrap();
        fs::write(outside.path().join("keys"), b"mine").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("dir")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("keys"), root.join("file")).unwrap();
        fs::create_dir(from.path().join("dir")).unwrap();
        fs::write(from.path().join("dir/keys"), b"theirs").unwrap();
        fs::write(from.path().join("file"), b"theirs").unwrap();

        assert!(copy(from.path(), &root, Path::new("")).is_err());
        assert!(copy(&from.path().join("file"), &root, Path::new("dir/keys")).is_err());
        assert!(inside(&root, &root.join("dir")).is_err());
        copy(&from.path().join("file"), &root, Path::new("file")).unwrap();
        assert!(!fs::symlink_metadata(root.join("file"))
            .unwrap()
            .is_symlink());
        assert_eq!(fs::read(root.join("file")).unwrap(), b"theirs");
        assert_eq!(fs::read(outside.path().join("keys")).unwrap(), b"mine");
    }
}
