//! Run trusted builds on disposable branches of a dedicated build machine.
use anyhow::{bail, ensure, Context, Result};
use clap::Args;
use sha2::{Digest, Sha256};
use smol_cloud::{
    blocking::{Client, StreamEvent, MAX_FILE_BYTES},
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
    /// Command to execute at the root of the committed Git checkout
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
}

impl Checkout {
    fn capture(dir: &std::path::Path) -> Result<Self> {
        let repo = repo_key(&git(dir, &["remote", "get-url", "origin"])?)?;
        let sha = git(dir, &["rev-parse", "--verify", "HEAD"])?;
        ensure!(
            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "requires a SHA-1 Git checkout"
        );
        ensure!(
            Process::new("git")
                .current_dir(dir)
                .env_remove("SMOL_CLOUD_TOKEN")
                .args(["diff", "--quiet", &sha, "--"])
                .status()?
                .success(),
            "commit tracked changes before building"
        );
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
        Ok(Self { repo, sha, pack })
    }
}

const CHECKOUT: &str = r#"set -eu
mkdir -p /smol-build
cd /smol-build
git init -q
git index-pack --stdin < /tmp/source.pack >/dev/null
rm /tmp/source.pack
printf '%s\n' "$1" > .git/shallow
git checkout -qf --detach "$1"
git clean -qffd
shift
exec "$@"
"#;

fn execute(api: &Client, id: &str, src: &Checkout, argv: Vec<String>) -> Result<i32> {
    api.write_file(id, "/tmp/source.pack", &src.pack)?;
    let mut command = vec![
        "sh".into(),
        "-c".into(),
        CHECKOUT.into(),
        "smol-build".into(),
        src.sha.clone(),
    ];
    command.extend(argv);
    for event in api.exec_stream(
        id,
        &Command {
            command,
            timeout_seconds: Some(3600),
            ..Default::default()
        },
    )? {
        match event {
            StreamEvent::Stdout(s) => std::io::stdout().write_all(s.as_bytes())?,
            StreamEvent::Stderr(s) => std::io::stderr().write_all(s.as_bytes())?,
            StreamEvent::Error(e) => bail!("{e}"),
            StreamEvent::Exit(rc) => return Ok(rc),
        }
    }
    bail!("build stream closed without an exit code")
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
) -> Result<i32> {
    let disk = api.create_machine_volume(name, 20)?;
    eprintln!("Build volume {}", disk.id);
    let mut machine = None;
    let result = (|| -> Result<i32> {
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
            labels: [("smol-build-repo".into(), src.repo.clone())].into(),
            branchable: true,
            ..Default::default()
        })?;
        eprintln!("Preparing {}", m.id);
        machine = Some(m.id.clone());
        api.start_branchable_ready(&m.id)?;
        let rc = execute(api, &m.id, src, argv)?;
        if rc == 0 {
            // Freeze only after success. Exercise the same branch path CI uses.
            let probe = api.branch(&m.id, &format!("{name}-check"), &[], false, true)?;
            remove(api, &probe.id)?;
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
        let src = Checkout::capture(&std::env::current_dir()?)?;
        if std::env::var_os("GITHUB_ACTIONS").is_some() {
            let repo = std::env::var("GITHUB_REPOSITORY")?;
            ensure!(
                std::env::var("GITHUB_SHA")? == src.sha
                    && repo_key(&format!("https://github.com/{repo}"))? == src.repo,
                "checkout must match the GitHub Actions repository and commit"
            );
        }
        eprintln!(
            "Building {} ({} bytes, committed files only)",
            src.sha,
            src.pack.len()
        );
        let rc = if let Some(id) = self.from {
            ensure!(
                id.strip_prefix("mach-")
                    .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())),
                "expected a prepared machine ID"
            );
            let record = api.machine_record(&id)?;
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
                .and_then(|_| execute(&api, &child.id, &src, self.command));
            remove(&api, &child.id)?;
            result?
        } else {
            prepare(
                &api,
                &name,
                self.image.context("missing image")?,
                &src,
                self.command,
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

    #[test]
    fn github_checkout_matches_developer_origin() -> Result<()> {
        let expected = repo_key("git@github.com:team/project.git")?;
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
        let first = Checkout::capture(dir)?;
        let guest = tempfile::tempdir()?;
        let checkout = |src: &Checkout| -> Result<()> {
            fs::write(guest.path().join("input.pack"), &src.pack)?;
            let script = CHECKOUT
                .replace("/smol-build", "./work")
                .replace("/tmp/source.pack", "../input.pack");
            ensure!(
                Process::new("sh")
                    .current_dir(guest.path())
                    .args(["-c", &script, "build", &src.sha, "test", "a b", "=", "a b"])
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
        fs::write(cwd.join("out"), "warm")?;
        fs::write(cwd.join("junk"), "stale")?;
        fs::remove_file(dir.join("secret"))?;
        fs::rename(dir.join("file"), dir.join("renamed"))?;
        assert!(Checkout::capture(dir).is_err());
        commit()?;
        let second = Checkout::capture(dir)?;
        checkout(&second)?;
        assert_eq!(git(&cwd, &["rev-parse", "HEAD"])?, second.sha);
        assert!(!cwd.join("file").exists() && !cwd.join("junk").exists());
        assert_eq!(fs::read_to_string(cwd.join("out"))?, "warm");
        assert_eq!(fs::read_to_string(cwd.join("renamed"))?, "original");
        Ok(())
    }
}
