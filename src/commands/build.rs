//! Run trusted builds on disposable branches of a dedicated build machine.
use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use sha2::{Digest, Sha256};
use smol_cloud::{
    blocking::{Client, StreamCancel, StreamEvent, MAX_FILE_BYTES},
    types::{Command, CreateMachine, Network, Resources, Source, VolumeMount},
};
use std::{
    io::{Read, Seek, Write},
    process::Command as Process,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Args)]
#[command(group(clap::ArgGroup::new("source").required(true).args(["image", "from"])))]
pub struct BuildCmd {
    /// Prepare a reusable Mighty-backed machine from an image with Git and sh
    #[arg(long)]
    image: Option<String>,
    /// Run on a disposable branch of a trusted prepared machine (mach-...)
    #[arg(long)]
    from: Option<String>,
    /// Fetch a generated file to the same repo-relative path after success
    #[arg(long)]
    output: Option<String>,
    /// Command to run at the repository root (local --from includes tracked edits)
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
    let out = Process::new("git")
        .current_dir(dir)
        .env_remove("SMOL_CLOUD_TOKEN")
        .args(args)
        .output()
        .context("run Git")?;
    ensure!(
        out.status.success(),
        "git {} failed: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn repo_key(origin: &str) -> Result<String> {
    let url = origin.trim_end_matches('/').trim_end_matches(".git");
    let identity = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"));
    ensure!(!url.is_empty(), "missing Git origin");
    let id = identity
        .map(|s| format!("github.com/{}", s.to_ascii_lowercase()))
        .unwrap_or_else(|| url.to_owned());
    Ok(format!("{:x}", Sha256::digest(id)))
}

struct Checkout {
    repo: String,
    sha: String,
    pack: Vec<u8>,
    patch: Vec<u8>,
}

impl Checkout {
    fn capture(dir: &std::path::Path, edits: bool, base: Option<&str>) -> Result<Self> {
        // Use the checkout's configured identity. "remote get-url" expands
        // machine-local insteadOf rules (SSH, local mirrors, credential helpers).
        let repo = repo_key(&git(
            dir,
            &["config", "--local", "--get", "remote.origin.url"],
        )?)?;
        let sha = git(dir, &["rev-parse", "--verify", "HEAD"])?;
        ensure!(
            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "requires a SHA-1 Git checkout"
        );
        // Read the working tree relative to HEAD without changing the user's index.
        let mut diff = tempfile::tempfile()?;
        let status = Process::new("git")
            .current_dir(dir)
            .env_remove("SMOL_CLOUD_TOKEN")
            .args([
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--no-renames",
                "--binary",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--no-relative",
                &sha,
                "--",
            ])
            .stdout(diff.try_clone()?)
            .status()?;
        ensure!(status.success(), "could not read tracked edits");
        ensure!(
            diff.metadata()?.len() <= MAX_FILE_BYTES,
            "tracked edits exceed upload limit"
        );
        let mut patch = Vec::new();
        diff.rewind()?;
        diff.read_to_end(&mut patch)?;
        ensure!(
            edits || patch.is_empty(),
            "prepare and CI builds require clean tracked files"
        );
        if base == Some(&sha) {
            return Ok(Self {
                repo,
                sha,
                patch,
                pack: Vec::new(),
            });
        }
        // Explicit object list. Traversing from the commit would also send deleted
        // files and history. The guest gets a one-commit shallow checkout.
        let tree = git(dir, &["rev-parse", &format!("{sha}^{{tree}}")])?;
        let objects = git(
            dir,
            &[
                "ls-tree",
                "-r",
                "-t",
                "--full-tree",
                "--format=%(objecttype) %(objectname)",
                &sha,
            ],
        )?;
        let mut input = tempfile::tempfile()?;
        writeln!(input, "{sha}\n{tree}")?;
        for line in objects.lines() {
            let (kind, oid) = line.split_once(' ').context("invalid Git tree")?;
            ensure!(
                kind == "tree" || kind == "blob",
                "submodules are not supported by smol build"
            );
            writeln!(input, "{oid}")?;
        }
        input.rewind()?;
        let mut file = tempfile::tempfile()?;
        ensure!(
            Process::new("git")
                .current_dir(dir)
                .env_remove("SMOL_CLOUD_TOKEN")
                .args(["pack-objects", "--stdout"])
                .stdin(input)
                .stdout(file.try_clone()?)
                .status()?
                .success(),
            "could not pack Git checkout"
        );
        ensure!(
            file.metadata()?.len() <= MAX_FILE_BYTES,
            "compressed checkout exceeds the cloud upload limit of {} MiB",
            MAX_FILE_BYTES >> 20
        );
        file.rewind()?;
        let mut pack = Vec::new();
        file.read_to_end(&mut pack)?;
        Ok(Self {
            repo,
            sha,
            pack,
            patch,
        })
    }
}

const CHECKOUT: &str = r#"set -eu
mkdir -p /smol-build
cd /smol-build
git init -q
if [ "$2" = pack ]; then
    git index-pack --stdin < /tmp/source.pack >/dev/null
    rm /tmp/source.pack
fi
printf '%s\n' "$1" > .git/shallow
git checkout -qf --detach "$1"
git clean -qffd
if [ "$3" = patch ]; then
    git apply --whitespace=nowarn /tmp/source.patch
    rm /tmp/source.patch
fi
if [ "$4" != "." ]; then
    if git ls-files --error-unmatch -- ":(literal)$4" >/dev/null 2>&1; then
        echo "refusing a tracked output" >&2
        exit 1
    fi
    rm -f -- "$4"
fi
shift 4
exec "$@"
"#;

// Keep the blocking caller alive long enough to delete its remote resources.
// Interrupting the event stream also wakes a completely silent build.
fn watch_interrupts(cancel: StreamCancel) -> Result<tokio::runtime::Runtime> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let _guard = runtime.enter();
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        runtime.spawn(async move {
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
            }
            cancel.cancel();
        });
    }
    #[cfg(not(unix))]
    runtime.spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel.cancel();
        }
    });
    Ok(runtime)
}

fn execute(
    api: &Client,
    id: &str,
    src: &Checkout,
    argv: Vec<String>,
    output: Option<&str>,
    cancel: &StreamCancel,
) -> Result<i32> {
    ensure!(!cancel.is_cancelled(), "build cancelled");
    if !src.pack.is_empty() {
        api.write_file(id, "/tmp/source.pack", &src.pack)?;
    }
    if !src.patch.is_empty() {
        api.write_file(id, "/tmp/source.patch", &src.patch)?;
    }
    let mut command = vec![
        "sh".into(),
        "-c".into(),
        CHECKOUT.into(),
        "smol-build".into(),
        src.sha.clone(),
        if src.pack.is_empty() { "reuse" } else { "pack" }.into(),
        if src.patch.is_empty() {
            "clean"
        } else {
            "patch"
        }
        .into(),
        output.unwrap_or(".").into(),
    ];
    command.extend(argv);
    ensure!(!cancel.is_cancelled(), "build cancelled");
    for event in api.exec_stream_cancellable(
        id,
        &Command {
            command,
            timeout_seconds: Some(3600),
            ..Default::default()
        },
        cancel,
    )? {
        ensure!(!cancel.is_cancelled(), "build cancelled");
        match event {
            StreamEvent::Stdout(s) => std::io::stdout().write_all(s.as_bytes())?,
            StreamEvent::Stderr(s) => std::io::stderr().write_all(s.as_bytes())?,
            StreamEvent::Error(e) => bail!("{e}"),
            StreamEvent::Exit(rc) => {
                if let (0, Some(path)) = (rc, output) {
                    retrieve(api, id, path, cancel)?;
                }
                return Ok(rc);
            }
        }
    }
    ensure!(!cancel.is_cancelled(), "build cancelled");
    bail!("build stream closed without an exit code")
}

fn destination(root: &std::path::Path, path: &str) -> Result<std::path::PathBuf> {
    ensure!(
        path.split('/').all(|p| !p.is_empty()
            && p != "."
            && p != ".."
            && !p.eq_ignore_ascii_case(".git")
            && !p.ends_with(['.', ' '])
            && !p.contains(['\\', ':'])
            && !p.chars().any(char::is_control)),
        "expected a file relative to the repository root"
    );
    let mut dst = root.to_owned();
    for part in path.split('/') {
        dst.push(part);
        match dst.symlink_metadata() {
            Ok(meta) => ensure!(!meta.is_symlink(), "output path crosses a symlink"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.into()),
        }
    }
    let dst = root.join(path);
    if dst.exists() {
        ensure!(
            dst.is_file()
                && Process::new("git")
                    .current_dir(root)
                    .env_remove("SMOL_CLOUD_TOKEN")
                    .args(["check-ignore", "-q", "--", path])
                    .status()?
                    .success(),
            "only ignored build outputs can be replaced"
        );
    }
    Ok(dst)
}

fn retrieve(api: &Client, id: &str, path: &str, cancel: &StreamCancel) -> Result<()> {
    let info = api.exec(
        id,
        &Command {
            command: vec![
                "sh".into(),
                "-ec".into(),
                r#"test -f "$1" && test ! -L "$1" || exit 1
test "$(wc -c < "$1")" -le "$2"
if test -x "$1"; then echo executable; else echo data; fi
sha256sum < "$1""#
                    .into(),
                "output".into(),
                format!("/smol-build/{path}"),
                MAX_FILE_BYTES.to_string(),
            ],
            ..Default::default()
        },
        Duration::from_secs(30),
    )?;
    ensure!(
        info.exit_code == Some(0),
        "missing, invalid or oversized build output {path}"
    );
    let metadata = String::from_utf8(info.stdout_bytes())?;
    let mut fields = metadata.split_whitespace();
    let executable = fields.next() == Some("executable");
    let digest = fields.next().context("missing output digest")?;
    ensure!(!cancel.is_cancelled(), "build cancelled");
    let bytes = api.read_file(id, &format!("/smol-build/{path}"))?;
    ensure!(
        hex::encode(Sha256::digest(&bytes)) == digest,
        "output checksum mismatch"
    );
    let root = std::env::current_dir()?;
    let dst = destination(&root, path)?;
    let parent = dst.parent().context("invalid output path")?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(&bytes)?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    ensure!(!cancel.is_cancelled(), "build cancelled");
    if dst.exists() {
        file.persist(dst)?;
    } else {
        file.persist_noclobber(dst)?;
    }
    eprintln!("Downloaded {path} ({} bytes)", bytes.len());
    Ok(())
}

fn remove(api: &Client, id: &str) -> Result<()> {
    api.delete(id)
        .with_context(|| format!("cleanup failed for machine {id}"))
}

fn prepare(
    api: &Client,
    name: &str,
    image: String,
    src: &Checkout,
    argv: Vec<String>,
    output: Option<&str>,
    cancel: &StreamCancel,
) -> Result<i32> {
    let disk = api.create_machine_volume(name, 20)?;
    eprintln!("Build volume {}", disk.id);
    let mut machine = None;
    let result = (|| -> Result<i32> {
        ensure!(!cancel.is_cancelled(), "build cancelled");
        let m = api.create_machine(&CreateMachine {
            name: Some(name.into()),
            source: Some(Source {
                source_type: "image".into(),
                reference: Some(image),
                arch: Some("amd64".into()),
            }),
            resources: Some(Resources {
                cpus: Some(2),
                memory_mb: Some(4096),
                disk_gb: Some(20),
                ..Default::default()
            }),
            network: Some(Network {
                mode: Some("open".into()),
                cidrs: Default::default(),
                hosts: Default::default(),
            }),
            mounts: vec![VolumeMount {
                volume: disk.name,
                mount_path: "/".into(),
                readonly: false,
            }],
            labels: [
                ("smol-build-repo".into(), src.repo.clone()),
                ("smol-build-sha".into(), src.sha.clone()),
            ]
            .into(),
            branchable: true,
            ..Default::default()
        })?;
        eprintln!("Preparing {}", m.id);
        machine = Some(m.id.clone());
        ensure!(!cancel.is_cancelled(), "build cancelled");
        api.start_branchable_ready(&m.id)?;
        let rc = execute(api, &m.id, src, argv, output, cancel)?;
        ensure!(!cancel.is_cancelled(), "build cancelled");
        if rc == 0 {
            // Freeze only after success. Exercise the same branch path CI uses.
            let probe = api.branch(&m.id, &format!("{name}-check"), &[], false, true)?;
            remove(api, &probe.id)?;
            ensure!(!cancel.is_cancelled(), "build cancelled");
            eprintln!(
                "Prepared {}. Reuse with smol build --from {} -- <command>",
                m.id, m.id
            );
        }
        Ok(rc)
    })();
    if !matches!(result, Ok(0)) {
        if let Some(id) = machine {
            remove(api, &id)?;
        }
        api.delete_machine_volume(&disk.id)
            .with_context(|| format!("cleanup failed for volume {}", disk.id))?;
    }
    result
}

fn client(from: bool) -> Result<Client> {
    if std::env::var_os("GITHUB_ACTIONS").is_none() {
        return Ok(Client::resolve(None, None)?);
    }
    // An Actions runner may also have a personal CLI login. Never fall
    // back to that session when a protected secret is unavailable.
    ensure!(
        from && matches!(
            std::env::var("GITHUB_EVENT_NAME").as_deref(),
            Ok("push" | "workflow_dispatch")
        ) && std::env::var("GITHUB_REF_PROTECTED").as_deref() == Ok("true"),
        "GitHub Actions requires --from on a trusted protected push or manual run"
    );
    let token = std::env::var(smol_cloud::credentials::TOKEN_ENV).unwrap_or_default();
    ensure!(
        !token.trim().is_empty(),
        "set SMOL_CLOUD_TOKEN in the protected build step"
    );
    Ok(Client::new(smol_cloud::Credentials::new(
        smol_cloud::credentials::DEFAULT_BASE_URL,
        token,
    ))?)
}

impl BuildCmd {
    pub fn run(self) -> Result<()> {
        let name = format!(
            "build-{:x}",
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        let api = client(self.from.is_some())?;
        let root = std::env::current_dir()?;
        let output = self.output.as_deref();
        if let Some(path) = output {
            ensure!(
                git(&root, &["rev-parse", "--show-prefix"])?.is_empty(),
                "run --output from the Git root"
            );
            destination(&root, path)?;
        }
        let record = if let Some(id) = &self.from {
            ensure!(
                id.strip_prefix("mach-")
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
                "expected a prepared machine ID"
            );
            Some(api.machine_record(id)?)
        } else {
            None
        };
        let src = Checkout::capture(
            &root,
            self.from.is_some() && std::env::var_os("GITHUB_ACTIONS").is_none(),
            record
                .as_ref()
                .and_then(|r| r["labels"]["smol-build-sha"].as_str()),
        )?;
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            let repo = std::env::var("GITHUB_REPOSITORY")?;
            ensure!(
                std::env::var("GITHUB_SHA")? == src.sha
                    && repo_key(&format!("https://github.com/{repo}"))? == src.repo,
                "checkout must match the GitHub Actions repository and commit"
            );
        }
        eprintln!(
            "Building {} ({} checkout bytes, {} tracked edit bytes)",
            src.sha,
            src.pack.len(),
            src.patch.len()
        );
        let cancel = StreamCancel::new();
        let _signals = watch_interrupts(cancel.clone())?;
        let rc = if let Some(id) = self.from {
            let record = record.context("missing prepared machine")?;
            ensure!(
                record["labels"]["smol-build-repo"] == src.repo
                    && record["branchState"] == "frozen",
                "expected a frozen build for this Git origin"
            );
            let child = api.branch(&id, &name, &[], false, false)?;
            eprintln!("Building on {}", child.id);
            let result = api
                .wait_until_ready(
                    &child.id,
                    Duration::from_secs(120),
                    Duration::from_millis(250),
                )
                .map_err(anyhow::Error::from)
                .and_then(|_| execute(&api, &child.id, &src, self.command, output, &cancel));
            remove(&api, &child.id)?;
            result?
        } else {
            prepare(
                &api,
                &name,
                self.image.context("missing image")?,
                &src,
                self.command,
                output,
                &cancel,
            )?
        };
        if rc != 0 {
            std::process::exit(rc)
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn interrupt_cancels_a_quiet_build() -> Result<()> {
        // Run in a subprocess so the signal cannot affect the test runner.
        const CHILD: &str = "SMOL_TEST_BUILD_SIGNAL";
        if let Ok(sig) = std::env::var(CHILD) {
            let cancel = StreamCancel::new();
            let _signals = watch_interrupts(cancel.clone())?;
            let signal = if sig == "TERM" {
                libc::SIGTERM
            } else {
                libc::SIGINT
            };
            // SAFETY: send a handled signal only to this test process.
            ensure!(unsafe { libc::raise(signal) } == 0, "raise failed");
            for _ in 0..200 {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            bail!("signal did not cancel build")
        }
        for sig in ["TERM", "INT"] {
            let output = Process::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "commands::build::tests::interrupt_cancels_a_quiet_build",
                ])
                .env(CHILD, sig)
                .output()?;
            ensure!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "signal {sig} failed: {output:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn github_checkout_matches_developer_origin() -> Result<()> {
        let expected = repo_key("git@github.com:team/project.git")?;
        assert_eq!(expected, repo_key("ssh://git@github.com/team/project.git")?);
        assert_eq!(expected, repo_key("https://github.com/Team/Project")?);
        assert_ne!(expected, repo_key("https://github.com/other/project")?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn only_tip_objects_transfer_and_ignored_outputs_survive() -> Result<()> {
        let source = tempfile::tempdir()?;
        let dir = source.path();
        let run = |args: &[&str]| git(dir, args);
        run(&["init", "-q"])?;
        run(&[
            "remote",
            "add",
            "origin",
            "https://github.com/owner/project",
        ])?;
        let commit = || -> Result<()> {
            run(&["add", "-A"])?;
            run(&[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-qm",
                "revision",
            ])?;
            Ok(())
        };
        fs::write(dir.join("deleted"), "history")?;
        commit()?;
        let prior = run(&["rev-parse", "HEAD:deleted"])?;
        fs::remove_file(dir.join("deleted"))?;
        fs::write(dir.join(".gitignore"), "out\n")?;
        fs::write(dir.join("file"), "original")?;
        commit()?;
        fs::write(dir.join("secret"), "private")?;
        let first = Checkout::capture(dir, false, None)?;
        run(&[
            "config",
            "url.https://mirror.invalid/.insteadOf",
            "https://github.com/",
        ])?;
        assert_eq!(first.repo, Checkout::capture(dir, false, None)?.repo);
        let guest = tempfile::tempdir()?;
        let checkout = |src: &Checkout| -> Result<()> {
            fs::write(guest.path().join("input.pack"), &src.pack)?;
            fs::write(guest.path().join("input.patch"), &src.patch)?;
            let script = CHECKOUT
                .replace("/smol-build", "./work")
                .replace("/tmp/source.patch", "../input.patch")
                .replace("/tmp/source.pack", "../input.pack");
            ensure!(
                Process::new("sh")
                    .current_dir(guest.path())
                    .args([
                        "-c",
                        &script,
                        "build",
                        &src.sha,
                        if src.pack.is_empty() { "reuse" } else { "pack" },
                        if src.patch.is_empty() {
                            "clean"
                        } else {
                            "patch"
                        },
                        ".",
                        "test",
                        "a b",
                        "=",
                        "a b"
                    ])
                    .status()?
                    .success(),
                "checkout failed"
            );
            Ok(())
        };
        checkout(&first)?;
        let cwd = guest.path().join("work");
        assert!(!cwd.join("secret").exists());
        assert!(git(&cwd, &["cat-file", "-e", &prior]).is_err());
        fs::write(dir.join("file"), b"binary\x00delta")?;
        fs::write(dir.join("new"), "stage me")?;
        run(&["add", "new"])?;
        let edited = Checkout::capture(dir, true, Some(&first.sha))?;
        assert!(edited.pack.is_empty());
        checkout(&edited)?;
        assert_eq!(fs::read(cwd.join("file"))?, b"binary\x00delta");
        assert!(cwd.join("new").exists() && !cwd.join("secret").exists());
        assert_eq!(run(&["diff", "--cached", "--name-only"])?, "new");
        run(&["reset", "-q", "--", "new"])?;
        fs::remove_file(dir.join("new"))?;
        fs::write(dir.join("file"), "original")?;
        fs::write(cwd.join("out"), "warm")?;
        fs::write(cwd.join("junk"), "stale")?;
        fs::remove_file(dir.join("secret"))?;
        fs::rename(dir.join("file"), dir.join("renamed"))?;
        assert!(Checkout::capture(dir, false, None).is_err());
        commit()?;
        let second = Checkout::capture(dir, false, None)?;
        checkout(&second)?;
        assert_eq!(git(&cwd, &["rev-parse", "HEAD"])?, second.sha);
        assert!(!cwd.join("file").exists() && !cwd.join("junk").exists());
        assert_eq!(fs::read_to_string(cwd.join("out"))?, "warm");
        assert_eq!(fs::read_to_string(cwd.join("renamed"))?, "original");
        assert!(destination(&cwd, "out").is_ok());
        assert!(destination(&cwd, "renamed").is_err());
        std::os::unix::fs::symlink(dir, cwd.join("link"))?;
        for path in [
            "../outside",
            "/tmp/out",
            ".git/config",
            "link/file",
            "out/../file",
        ] {
            assert!(destination(&cwd, path).is_err());
        }
        Ok(())
    }
}
