# smolmachines — Rust SDK

Run isolated **microVMs** from Rust, either locally or on
**smol cloud** — one `Machine` API, the target chosen by `ConnectOptions`.
Locally the SDK drives the installed engine: the one inside the `smol` CLI, or a
`smolvm` binary. Mirrors the [Node SDK](../node) and
[Python SDK](../python), which wrap the same engine through NAPI and pyo3.

> **Local machines** support Apple Silicon Macs, Linux x64/arm64 with KVM and glibc 2.34+, and Windows x64 with Windows Hypervisor Platform enabled. On Windows, enable Developer Mode or run the first boot as administrator to allow guest filesystem symlinks. The cloud target works anywhere the crate builds.

```rust
use smolmachines::{Machine, Port};

let machine = Machine::builder("hello")
    .image("alpine:latest")
    .cpus(2)
    .memory_mib(1024)
    .network(true)
    .port(Port::new(8080, 80))
    .create()?;

machine.start()?;
let result = machine.exec(["uname", "-a"])?;
println!("{}", result.stdout_utf8());
machine.delete()?;
```

For a trusted local egress interceptor, pass its loopback address and token on
each launch. The SDK sends the token in the CLI child's environment, not its
command line, and keeps the binding on the current handle for later starts.
After reconnecting from another process, supply it again through
`ConnectOptions::egress_interceptor`.

```rust,no_run
# use smolmachines::{EgressInterceptor, Machine};
# fn main() -> smolmachines::Result<()> {
let binding = EgressInterceptor::new(
    "127.0.0.1:9000".parse().unwrap(),
    std::env::var("SMOLVM_INTERCEPTOR_TOKEN").unwrap(),
);
let machine = Machine::builder("protected").network(true).create()?;
machine.start_with_interceptor(&binding)?;
# Ok(())
# }
```

## Network policy

A stopped machine's egress can be replaced exactly, and read back:

```rust,no_run
# use smolmachines::{Machine, NetworkPolicy};
# fn main() -> smolmachines::Result<()> {
let machine = Machine::attach("sandbox")?;
machine.update_network(&NetworkPolicy::AllowHosts(vec![
    "pypi.org".into(),
    "*.npmjs.org".into(),
]))?;
assert!(matches!(machine.network()?, NetworkPolicy::AllowHosts(_)));
machine.update_network(&NetworkPolicy::Blocked)?; // no network device
machine.update_network(&NetworkPolicy::Open)?;    // every host
# Ok(())
# }
```

`update_network` drops whatever the machine allowed before, so a wider earlier
grant never lingers beside the new one. Local only; a cloud machine's network is
set when it is created. Needs an engine whose `machine update` has
`--reset-allow-list`.

At create time, `.network_backend(NetworkBackend::VirtioNet)` picks the backend
(`--net-backend`), `.dns(ip)` gives the guest a resolver other than the host's,
and `.ssh_agent(true)` forwards the host's SSH agent. All three are local only.

Programs that embed the engine's interactive exec in their own terminal while
this SDK manages the machine (an editor spawning `smolvm machine exec -t …` in a
pty) get the engine binary from `smolmachines::engine_cli()`, which resolves it
the same way the SDK does.

## TCP tunnels

Use `machine.tunnel(22)?` to reach a published port through a scoped loopback
listener, locally or over an authenticated cloud WebSocket:

Local tunnels use the port mappings supplied when this SDK handle created the
machine; reconnecting by name cannot recover mappings from older CLIs.

```rust,no_run
# use smolmachines::Machine;
# fn connect(machine: &Machine) -> smolmachines::Result<()> {
let tunnel = machine.tunnel(22)?;
println!("Connect your SSH client to {}", tunnel.address());
// Keep the handle alive while clients use it.
drop(tunnel); // Disconnects clients, not the machine.
# Ok(())
# }
```

For cloud services you start through exec, set `.wait_for_ports(false)` on the
builder. Creation then waits for guest exec readiness, not the published service.
The default still waits for service readiness. Local creation still requires
`machine.start()`.

## Local or cloud

The default is local. Only an **explicit** credential moves that — an `api_key`
or `SMOL_CLOUD_TOKEN` — so a `smol auth login` session on disk never silently
redirects a program that meant to run locally.

```rust
use smolmachines::{ConnectOptions, Machine};

// Local: the SDK drives smolvm on this host.
let local = Machine::builder("here").image("alpine:latest").create()?;

// Cloud: the control plane runs it. create_with also starts the machine and
// waits for its agent, so it is ready to work when this returns.
let remote = Machine::builder("there")
    .image("alpine:latest")
    .auto_stop_seconds(300)
    .create_with(&ConnectOptions::cloud())?;

println!("{}", remote.exec(["uname", "-a"])?.stdout_utf8());
println!("{} µ$ so far", remote.usage()?.cost.total_micros);
```

smol cloud runs both **arm64 and amd64**, and `.arch()` picks one. Leaving it
unset lets the control plane place the machine wherever it has room, which is
usually what you want — set it when something downstream cares:

```rust
let machine = Machine::builder("on-arm")
    .image("alpine:latest")
    .arch("arm64")
    .create_with(&ConnectOptions::cloud())?;
```

Publishing a port changes when a cloud machine is considered ready: readiness
then waits for something to accept a connection on it. Publish a port nothing
serves and the machine never becomes ready, so prefer no ports on a machine you
only exec into.

A checkpoint is the usual reason to care: a capture only restores on the
architecture it was taken on, and `captured.cloud().arch` reports which that
was. Locally there is only the host's architecture, so asking for a different
one is an error rather than a silent no-op.

The two targets are not one machine at a different address, and the SDK does not
pretend otherwise:

| | local | cloud |
|---|---|---|
| `exec`, `exec_stream`, files, `branch`, `checkpoint` | ✅ | ✅ |
| host mounts, `run(image, …)`, `pull_image`, `list_images`, `sync` | ✅ | ❌ |
| `usage`, `delete_with_usage`, `share`, `unshare`, `checkpoints`, `list_cloud_machines` | ❌ | ✅ |
| `pid` | the VM's child process | `None` — it runs on someone else's node |

Asking for the wrong one returns `ErrorKind::NotSupported` naming the target it
needs, rather than failing obscurely later. Two config mistakes are caught up
front for the same reason: a cloud machine needs an image (there is no local
rootfs to fall back on), and cannot take host bind-mounts (there is no host
filesystem to bind), so a config carrying either is rejected instead of quietly
producing a machine missing its data.

`checkpoint` returns a `Checkpoint` enum, because a capture is a different
object on each target: locally a file you chose the path for, whose interesting
part is what it cost; on the cloud a durable object the control plane holds,
whose interesting part is how to get it back.

## The local engine

*Local target only — a cloud machine runs on someone else's node.*

Local machines are run by a `smolvm` engine process, not by linking the engine
into your own. That is deliberate: crates.io resolves every dependency, and the
engine crate is not published, so linking it would make this SDK impossible to
publish. Fetching the released engine instead is what npm and PyPI do for their
SDKs — they ship per-platform binaries — and it keeps `cargo add smolmachines`
sufficient on its own.

If you ship your own engine assets, point them out once before the first
machine:

```rust
use smolmachines::{configure_runtime_assets, RuntimeAssets};

// Borrow an installed smolvm of this SDK's version, if one is on PATH.
if let Some(assets) = RuntimeAssets::from_path_lookup() {
    configure_runtime_assets(assets)?;
}
```

A program that ships its own engine names the paths itself. See
[Runtime assets](#runtime-assets).

## Install

```sh
cargo add smolmachines
```

That is the whole install. The crate links no engine and carries no binaries,
so it builds anywhere Rust does.

**Cloud machines need nothing else.** For **local** machines the SDK needs an
engine, and finds one in this order: `SMOLVM`; the engine inside an installed
`smol` CLI (on `PATH`, `~/.smol`, `~/.local/bin`) whose version matches this
crate; an installed `smolvm` of that version; and failing those it fetches the
matching engine release once and caches it (checksum-verified against
the release's published `checksums.sha256`). Nothing is downloaded unless you
actually ask for a local machine, and the engine is pinned to this crate's own
version so the two cannot drift.

An installed `smol` is preferred because it carries the engine: the SDK runs it
as `smol _engine machine …`, so a machine you started from the CLI and a branch
the SDK asks for come from one install, not two binaries of the same version.
A `smol` older than that passthrough, or of another version, is passed over.
To see which engine was chosen and why, enable the `log` facade at `debug` for
the `smolmachines` target.

| variable | effect |
|---|---|
| `SMOLVM` | use this binary and look no further |
| `SMOLVM_BOOT_BINARY` | ignored on purpose — it ties a VM's life to its parent, and every CLI call here is short-lived |
| `SMOLMACHINES_CACHE_DIR` | where fetched engines live (default: your cache dir) |
| `SMOLMACHINES_ENGINE_VERSION` | fetch a different engine version |
| `SMOLMACHINES_NO_DOWNLOAD=1` | never fetch; fail instead |

The control-plane wire types and client live in
[`smol-cloud`](https://crates.io/crates/smol-cloud), shared with the `smol` CLI
so the two clients of one API cannot drift. It is re-exported as
`smolmachines::smol_cloud` if you need the raw API.

## Branching

A machine created `branchable` and started with `start_branchable` can be
branched. A branch shares the source's live guest RAM and disks
copy-on-write, so it costs a fraction of a boot and starts from the exact state
the source was in, warm caches included.

```rust
use smolmachines::{BranchOptions, Machine};

let source = Machine::builder("source")
    .image("alpine:latest")
    .branchable(true)
    .create()?;
source.start_branchable()?;
source.exec(["sh", "-c", "echo warm > /tmp/state"])?;

// One branch.
let child = source.branch("child")?;

// Or many, booted in bounded waves. Transactional: if one fails, none survive.
let names: Vec<String> = (0..16).map(|i| format!("worker-{i}")).collect();
let workers = source.branch_batch(names, BranchOptions::new().parallel(8))?;
```

## Resizing

Add CPUs, RAM or disk to a running local machine without rebooting it. Sizes
are totals; RAM and disks only grow.

```rust,no_run
# fn main() -> smolmachines::Result<()> {
use smolmachines::{Machine, Resize};

let machine = Machine::attach("agent")?;
let resources = machine.resize(&Resize::new().cpus(4).memory_mib(4096))?;
println!("{} CPUs, {} MiB", resources.cpus, resources.memory_mib);
# Ok(())
# }
```

## Checkpoints

For a managed save under the same machine identity, use `machine.pause()?` and
`machine.resume()?`. Pause waits for durable storage before stopping; resume
restores processes, RAM and disks rather than booting a fresh guest. Use a
branchable machine. Local saves need the machine's data directory; cloud saves
use object storage. Existing network connections may need to reconnect.

A checkpoint is a portable capture of a running machine. Point every capture of
a machine at the same store and all but the first are incremental: unchanged
chunks are reused rather than written again, which is what makes a warm capture
cheap enough to take often.

```rust
use smolmachines::{CheckpointOptions, Machine};
use std::path::Path;

let captured = machine.checkpoint_with(
    Some(Path::new("state.smolcheckpoint")),
    CheckpointOptions::new().store_dir("/var/lib/checkpoints"),
)?;
let result = captured.local().expect("a local machine captures locally");
println!("{} MiB written, {} MiB reused", result.size_bytes >> 20, result.reused_bytes >> 20);

let restored = Machine::restore_checkpoint("restored", "state.smolcheckpoint")?;
restored.start()?;
```

`result.source_pause` is the only part the workload notices; `result.elapsed`
covers the whole capture.

On the cloud, pass `None` instead: the control plane stores the capture and
`captured.cloud()` carries its id, size and download URL. Restoring goes by that
id, not a path — the artifact never touches your disk:

```rust
let captured = machine.checkpoint(None)?;
let stored = captured.cloud().expect("a cloud machine captures to the cloud");

let restored = Machine::restore_cloud_checkpoint("revived", &stored.id, &ConnectOptions::cloud())?;
println!("{}", restored.exec(["cat", "/tmp/note"])?.stdout_utf8());
```

Unlike the local restore, this starts the machine and waits for it, and deletes
it if it cannot become ready — a cloud machine that exists but never came up is
an orphan that bills.

## Streaming output

`exec` waits for the command and hands back everything it wrote. When output
matters as it arrives, `exec_stream` yields each chunk instead, as a plain
iterator:

```rust
use smolmachines::{ExecEvent, ExecOptions};

for event in machine.exec_stream(["sh", "-c", "make 2>&1"], ExecOptions::new())? {
    match event {
        ExecEvent::Stdout(chunk) => print!("{}", String::from_utf8_lossy(&chunk)),
        ExecEvent::Stderr(chunk) => eprint!("{}", String::from_utf8_lossy(&chunk)),
        ExecEvent::Exit(code) => println!("exited {code}"),
        ExecEvent::Error(message) => eprintln!("stream failed: {message}"),
    }
}
```

A terminal or an open stdin go through the same stream: `ExecOptions::new().tty(true)`
gives the command a pseudo-terminal, `.stdin(true)` keeps stdin writable through
`stream.stdin()`. Both are local only. `machine.export_pack(path, PackOptions::new())`
writes a stopped machine's disks as a `.smolmachine`, and
`Machine::builder(..).allow_host_pattern("*.example.com")` admits exact host
patterns through the egress filter, and `BranchOptions::new().label("k", "v")`
sets a label on a branch over the ones it inherits.

`machine.copy_out("/storage/out.tar", "out.tar")` copies a guest file straight
to a host path without holding it in memory, and `machine.data_dir()` returns
the host directory the engine keeps the machine's files in. Both are local only.

`machine.copy_in("./project", "/work")` copies a host file or directory into the guest the same
way (a directory recursively, like `cp -r`, with an engine of 1.34 or later). Local only; on the
cloud, `write_file` per file.

`stream.kill()` (or a `KillHandle` from `stream.kill_handle()`, usable from
another thread) kills the command and ends the stream. Dropping the stream
without killing it leaves the command running in the guest, like dropping a
`std::process::Child`.

`ExecOptions::user("nobody")` runs a command as another user on an image
machine; a bare VM refuses it rather than running it as root. On the cloud the
SDK first checks that the control plane applies the user, and returns
`NotSupported` before running anything if it would not.

`smolmachines::local_availability()` says whether this host can run local
machines at all (a supported platform, a usable `/dev/kvm`, Windows Hypervisor Platform, or
Hypervisor.framework) without booting or downloading anything.

## Mounts

A local source is bind-mounted from the host. An `s3://` source is fetched by
the in-guest agent instead, and is routed to the engine's remote volumes
automatically, so both are declared the same way:

```rust
use smolmachines::Mount;

Machine::builder("build")
    .mount(Mount::new("/home/me/project", "/workspace"))
    .mount(Mount::new("/usr/share/data", "/data").read_only())
    .mount(Mount::new("s3://bucket/models", "/models").read_only())
    // Copied into guest-local storage at start; `sync()` copies changes back.
    .mount(Mount::new("/home/me/cache", "/cache").staged())
    .create()?;
```

## Credentials

Bind a credential to the hosts it is for. The guest variable holds a
placeholder, and the real value is substituted only in the headers of HTTPS
requests to those hosts:

```rust
use smolmachines::{Credential, Machine};

let machine = Machine::builder("notes")
    .image("alpine:3.20")
    .credential(
        Credential::new("notion", "NOTION_API_KEY", ["api.notion.com", "files.notion.com"])
            .value(std::env::var("NOTION_API_KEY")?),
    )
    .create()?;
```

- Hosts are exact names; list each subdomain.
- Locally the value reaches only the engine processes the SDK runs. Without
  `.value(...)`, this process's own variable is read at each start.
  `.methods(["GET", "HEAD"])` limits a read-only token.
- On the cloud, a credential with a value is stored for your account under its
  name; one without refers to a credential already stored there.

Change a machine's bindings or values later, even while it runs; the next
request to a bound host uses them, with no restart:

```rust,no_run
# use smolmachines::{Credential, Machine};
# fn main() -> smolmachines::Result<()> {
# let machine = Machine::connect("agent")?;
machine.set_credentials(&[
    Credential::new("notion", "NOTION_API_KEY", ["api.notion.com"]),
    Credential::new("github", "GITHUB_TOKEN", ["api.github.com"]).value("ghp_..."),
])?;
machine.update_credential_values([("notion", "secret_rotated")])?;
# Ok(())
# }
```

`set_credentials` replaces the whole set: a binding left out is removed.
Locally it needs engine 1.36.1 or newer, and methods stay as set at create.
On the cloud a value belongs to your account's credential of that name, so
updating it reaches every machine bound to it.

## Filesystems and volumes (cloud)

A filesystem holds files that many machines and computers can read and write at
the same time. Each one sees what the others write a few seconds later.

```rust
use smolmachines::{ConnectOptions, Filesystem, FilesystemMount, Machine};

let cloud = ConnectOptions::cloud();
Filesystem::create(&cloud, "project")?;
let m = Machine::builder("dev")
    .image("rust:1.90")
    .filesystem(FilesystemMount::new("project", "/work"))
    .create_with(&cloud)?;
```

Add `.read_only()` where files should only be read. A machine with a filesystem
needs open network access and cannot be branched or paused. `smol fs` opens the same
files on your computer.

A volume is a disk for one machine at a time, such as a database's. It is kept when
the machine is deleted.

```rust
use smolmachines::{Volume, VolumeMount};

Volume::create(&cloud, "pgdata", 20)?;
let db = Machine::builder("db")
    .image("postgres:17")
    .volume(VolumeMount::new("pgdata", "/var/lib/postgresql"))
    .create_with(&cloud)?;
```

## Cache disks (cloud)

A cache disk is a disk image many machines start from, each through its own
copy-on-write layer. Publish a stopped machine's cache as the next version.

```rust,no_run
use smolmachines::{CacheDisk, ConnectOptions, Machine};
# fn main() -> smolmachines::Result<()> {
let cloud = ConnectOptions::cloud();
CacheDisk::create(&cloud, "deps", None, None)?;                   // v0: empty
let m = Machine::builder("dev").image("node:22").cache_disk("deps").create_with(&cloud)?;
m.exec(["sh", "-c", "cd /cache && npm install"])?;
m.stop()?;
m.publish_cache_disk()?;                                          // v1
# Ok(()) }
```

One checkpoint can resume with many caches. Create the base machine with an
empty cache as a slot, which attaches it unmounted, and checkpoint it warm.
Each restore then mounts its own cache there, no larger than the slot and at
the slot's mount path:

```rust,no_run
use smolmachines::{CacheDiskRef, ConnectOptions, Machine};
# fn main() -> smolmachines::Result<()> {
let cloud = ConnectOptions::cloud();
let base = Machine::builder("base").image("node:22").cache_slot("slot-20g").create_with(&cloud)?;
let ckpt = base.checkpoint(None)?;
let id = &ckpt.cloud().expect("a cloud checkpoint").id;
let project = CacheDiskRef { cache: "project-a".into(), ..Default::default() };
let a = Machine::restore_cloud_checkpoint_with_cache_disk("project-a", id, project, &cloud)?;
# Ok(()) }
```

## Blocking

Every call blocks. The engine is synchronous, so an async caller should run
these on a blocking pool with `tokio::task::spawn_blocking` or equivalent. That
is exactly what the Node and Python SDKs do internally; here the choice is left
to the caller rather than made for them.

## Errors

Every failure is a `smolmachines::Error` carrying an `ErrorKind` and the
underlying message. The kinds and their string codes match the Node and Python
SDKs, so the three agree on what a failure is called. A cloud error also keeps
the server's `x-request-id` in its message — the caller never sees response
headers, and support needs that id to find the call:

```rust
use smolmachines::ErrorKind;

match machine.start() {
    Err(error) if error.kind() == ErrorKind::KvmUnavailable => {
        eprintln!("this host has no hypervisor: {}", error.message());
    }
    other => other?,
}
```

## Runtime assets

`RuntimeAssets::from_path_lookup` covers the common case of an installed
smolvm. A program that ships its own boot binary, hypervisor libraries or guest
rootfs names the paths itself. Anything already set in the environment wins, so
an operator can override a build-time path without a recompile:

```rust
use smolmachines::{configure_runtime_assets, RuntimeAssets};

configure_runtime_assets(
    RuntimeAssets::new()
        .boot_binary("/opt/app/smolvm-boot")
        .lib_dir("/opt/app/lib")
        .agent_rootfs("/opt/app/rootfs"),
)?;
```

## Examples

```sh
cargo run --example hello       # boot, exec, tear down
cargo run --example fanout      # branch one warm machine into eight
cargo run --example checkpoint  # cold capture, warm capture, restore
cargo run --example cloud       # the same API against smol cloud
cargo run --example cloud_checkpoint  # capture a cloud machine and bring it back
cargo run --example e2e_local   # walk every local operation and report on each
cargo run --example e2e_cloud   # the same walk against smol cloud (creates billable machines)
```
