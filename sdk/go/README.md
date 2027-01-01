# smol (Go SDK)

Embed isolated microVMs directly in your Go program. The same `Machine` API
drives local microVMs, booted in-process by the embedded smolvm engine with no
server to run, and machines on Smol Cloud.

```go
import smol "github.com/smol-machines/smol/sdk/go"

m, err := smol.Create(ctx, smol.MachineConfig{
	Resources: smol.ResourceSpec{CPUs: 2, MemoryMB: 1024, Network: smol.Bool(true)},
}, nil)
if err != nil {
	return err
}
defer m.Delete(context.Background())

r, err := m.Run(ctx, "python:3.12-alpine", []string{"python", "-c", "print(2 ** 10)"}, nil)
fmt.Print(r.Stdout) // 1024
```

Cloud is the same code with a different target:

```go
m, err := smol.Create(ctx, smol.MachineConfig{Image: "alpine:3.20"},
	&smol.ConnectOptions{Target: smol.TargetCloud})
```

## Install

```bash
go get github.com/smol-machines/smol/sdk/go
```

Requires Go 1.25 or newer. Local machines support Apple Silicon Macs, Linux x86_64/arm64 with KVM and glibc 2.34+, and Windows x64 with Windows Hypervisor Platform enabled. On Windows, enable Developer Mode or run the first boot as administrator so the guest filesystem can create symbolic links. The cloud target works on
any platform Go builds for.

The package needs no cgo: it loads the engine with
[purego](https://github.com/ebitengine/purego), so `CGO_ENABLED=0` builds and
cross-compiles work.

### The local runtime

A Go module cannot carry per-platform binaries, so on first local use the SDK
downloads the runtime released with its version: the engine library, a
boot helper, the `libkrun` hypervisor libraries and the guest
rootfs. It checks the download against the release's
`go-runtime-checksums.sha256` and caches it, so later runs start offline. This
is the same runtime the npm and PyPI packages ship.

| Variable | Effect |
|----------|--------|
| `SMOLMACHINES_CACHE_DIR` | Cache location (default `~/Library/Caches/smolmachines` on macOS, `%LOCALAPPDATA%\smolmachines` on Windows, or `~/.cache/smolmachines` on Linux), shared with the Rust SDK. |
| `SMOLMACHINES_NO_DOWNLOAD=1` | Fail instead of downloading, for hosts that may not reach the network at run time. |
| `SMOLMACHINES_RUNTIME_DIR` | Use an unpacked runtime bundle instead, for air-gapped hosts and local builds. |

`smol.CheckLocal()` reports whether this host can run local machines, and the
error code a local `Create` would fail with if not, without booting one.

`smol.SetSeedDigestTTL(time.Hour)` lets new local machines start from an image
already on this host without asking its registry, so also offline, for that long
after the registry last resolved it. A moved tag or revoked credential is not
noticed until then. It is off by default and applies to the process.

The VM itself never runs inside your process. The engine launches each machine
in a separate `smol-vmm` helper, confined by seccomp and Landlock on Linux.

## Usage

```go
// Commands. Ending ctx kills the command and returns ctx's error.
r, err := m.Exec(ctx, []string{"sh", "-c", "echo $GREETING"},
	&smol.ExecOptions{Env: map[string]string{"GREETING": "hi"}})
if err := r.AssertSuccess(); err != nil { ... } // *smol.ExecutionError

// Streaming output. Leaving the loop early kills the command.
for ev, err := range m.ExecStream(ctx, []string{"make", "test"}, nil) {
	if err != nil {
		return err
	}
	if ev.Kind == smol.EventStdout {
		os.Stdout.Write(ev.Data)
	}
}

// Interactive sessions (local): a command that stays open while the program
// types into it and reads its output — a shell, a REPL, a test driver.
s, err := m.ExecInteractive(ctx, []string{"sh"}, &smol.InteractiveOptions{TTY: true})
if err != nil { return err }
defer s.Close()
go func() {
	_ = s.Resize(120, 40) // a TTY session's terminal
	_ = s.WriteStdin([]byte("echo hi\n"))
	_ = s.WriteStdin([]byte("exit\n")) // or end it with s.Kill()
}()
for ev, err := range s.Events() { // ends once the command exits
	if err != nil { return err }
	switch ev.Kind {
	case smol.EventStdout, smol.EventStderr:
		os.Stdout.Write(ev.Data)
	case smol.EventExit:
		fmt.Println("exited", ev.ExitCode)
	case smol.EventError:
		return errors.New(ev.Message)
	}
}

// Files.
err = m.WriteFile(ctx, "/workspace/in.txt", []byte("hello"), 0o644)
data, err := m.ReadFile(ctx, "/workspace/in.txt")

// Logs: the workload's stdout and stderr. A local machine's are kept across
// restarts, readable while it is stopped, and can be followed as they grow,
// until the loop is left or ctx ends.
text, err := m.Logs(ctx, 100)
for chunk, err := range m.LogsFollow(ctx, 100) {
	if err != nil { return err }
	os.Stdout.Write(chunk)
}

// Ports: publish a guest port on a running machine, then reach it.
p, err := m.Publish(ctx, smol.PublishOptions{Guest: 8080}) // free host port picked
res, err := m.Fetch(ctx, 8080, "/health")
err = m.Unpublish(ctx, smol.UnpublishOptions{Guest: 8080})

// Jobs (cloud): run detached, read output later, wait or cancel.
job, err := m.StartJob(ctx, []string{"make", "test"}, smol.JobOptions{Timeout: time.Hour})
final, err := job.Wait(ctx, smol.JobWaitOptions{})
out, err := job.ReadAll(ctx, "stdout")

// Branching: copy-on-write children with the source's warm RAM and disk.
src, err := smol.Create(ctx, smol.MachineConfig{Branchable: true}, nil)
child, err := src.Branch(ctx, "child-1", smol.BranchOptions{})
kids, err := src.BranchBatch(ctx, smol.BranchBatchOptions{Count: 8})

// Checkpoints.
info, err := src.Checkpoint(ctx, "./state.smolcheckpoint", smol.CheckpointOptions{})
restored, err := smol.RestoreCheckpoint(ctx, "./state.smolcheckpoint", "restored", nil,
	smol.RestoreCheckpointOptions{})
```

Errors are `*smol.Error` values with a stable `Code`, the same codes the Node
and Python SDKs use. Match them with `errors.Is`:

```go
if errors.Is(err, smol.ErrNotFound) { ... }
if errors.Is(err, smol.ErrNotSupported) { ... } // e.g. Usage() on the local target
```

### Choosing the target

`ConnectOptions.Target` picks `smol.TargetLocal` or `smol.TargetCloud`. Left
unset, the SDK uses the cloud when an API key is given (`ConnectOptions.APIKey`
or `SMOL_CLOUD_TOKEN`), and the local engine otherwise. A library embedding
the SDK should set the target explicitly. On the cloud target the key falls
back to the session `smol auth login` stored.

### Credentials

Bind a credential to the hosts it is for. The guest variable holds a
placeholder; the real value is substituted only in HTTPS requests to those
hosts, so the workload never sees it:

```go
m, err := smol.Create(ctx, smol.MachineConfig{
	Image: "alpine",
	Credentials: []smol.CredentialSpec{{
		Name: "notion", EnvVar: "NOTION_API_KEY",
		Hosts: []string{"api.notion.com"}, Value: os.Getenv("NOTION_API_KEY"),
	}},
}, nil)

// Later, even while it runs; the next request uses the change.
err = m.SetCredentials(ctx, []smol.CredentialSpec{
	{Name: "notion", EnvVar: "NOTION_API_KEY", Hosts: []string{"api.notion.com"}},
	{Name: "github", EnvVar: "GITHUB_TOKEN", Hosts: []string{"api.github.com"}, Value: token},
})
err = m.UpdateCredentialValues(ctx, map[string]string{"notion": rotatedKey})
```

- Locally the value stays in this process's memory. Without `Value`, this
  process's own `EnvVar` is read at each start. `Methods` limits a token to,
  say, `GET` and `HEAD`.
- On the cloud, a credential with a `Value` is stored for your account under
  `Name`; one without refers to a credential already stored there. A value
  belongs to the account's credential, so updating it reaches every machine
  bound to it.
- `SetCredentials` replaces the whole set: a binding left out is removed.

### Filesystems and volumes (cloud)

A filesystem holds files that many machines and computers can read and write at
the same time. Each one sees what the others write a few seconds later.

```go
err := smol.CreateFilesystem(ctx, "project", nil, smol.CreateFilesystemOptions{})
m, err := smol.Create(ctx, smol.MachineConfig{
	Image:       "golang:1.25",
	Filesystems: []smol.FilesystemMount{{Name: "project", MountPath: "/work"}},
}, nil)
```

Set `ReadOnly` where files should only be read. A machine with a filesystem needs
open network access and cannot be branched or paused. `smol fs` opens the same files
on your computer.

A volume is a disk for one machine at a time, such as a database's. It is kept when
the machine is deleted.

```go
_, err = smol.CreateVolume(ctx, "pgdata", 20, nil)
db, err := smol.Create(ctx, smol.MachineConfig{
	Image:   "postgres:17",
	Volumes: []smol.VolumeMount{{Name: "pgdata", MountPath: "/var/lib/postgresql"}},
}, nil)
```

### Machines that outlive the process (local)

A local machine is tied to the process that made it: the engine reaps its VM
moments after the process dies, and the SDK stops it on SIGINT or SIGTERM
before letting the signal through. Set `Detach` for a machine that should
survive, and pick it up later with `smol.Connect(ctx, name, nil)`. `Labels`
and `smol.List` help a restarted process find its own machines. Set
`ConnectOptions.NoSignalHandling` when your program owns shutdown.

### Blocking calls

Local engine calls block their goroutine until the engine answers; run them
concurrently with goroutines as you would any blocking I/O. `ctx` is checked
before each call, and only `Exec` and `ExecStream` are cut short when it ends.
An interactive session's `Events` blocks waiting for output and `WriteStdin`
blocks while the command has not taken earlier input; end them with `Kill`
or `Close` from another goroutine.

### Local-only and cloud-only features

`MachineConfig.Command` overrides the image entrypoint/CMD of the workload
launched at create (empty keeps the image's own), and `LogsFollow`,
`ConsoleLog` and `ExecInteractive` read and drive a local machine's own
workload, console and terminals. All are local-only and return
`ErrNotSupported` on the cloud target, as cloud-only features do locally
(`Usage`, `Metrics`, jobs, shares).

## Building from source

The engine binding is a small Rust library in `native/` that path-depends on
the smolvm engine, so the smol checkout must sit inside a smolvm checkout
(`<engine>/smol/sdk/go/native`).

```bash
cd native && cargo build --release          # → target/release/libsmol_go.{dylib,so}
```

To run the SDK against that build, unpack a released runtime bundle, replace
its `libsmol_go` with yours, and point `SMOLMACHINES_RUNTIME_DIR` at the
directory. `scripts/bundle-runtime.sh` builds a bundle from the npm platform
package's `native/` directory.

```bash
go test ./...                                  # unit + cloud-mock tests
SMOL_E2E=1 SMOLMACHINES_RUNTIME_DIR=… go test -run E2E ./...   # boots real machines
```

## License

Apache-2.0
