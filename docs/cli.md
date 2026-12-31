# smol CLI reference

`smol` manages microVM sandboxes locally (in-process, via the bundled smolvm
engine) and on **smol cloud**. Run `smol <command> --help` for the
exact flags of any command — this page is the map.

Global behavior:
- Config lives at `~/.config/smolvm/config.toml` (override with `SMOLVM_CONFIG`);
  the file is created `0600`. Secrets (cloud API keys) are masked by `config show`.
- Logging is controlled by `RUST_LOG` (default `warn`); set `RUST_LOG=debug` for
  verbose output.
- Commands are grouped under nouns: `smol machine …` (a machine's whole
  lifecycle), `smol kubernetes …` (local Kubernetes clusters), `smol file …`
  (Smolfile), `smol pack …` (artifacts), `smol registry …` (registries),
  `smol auth …` (login), `smol cloud …` (hosted machines), and `smol rollout …`
  (fused policy generation). `smol run` (ephemeral one-shot) stays top-level.
- **Local or cloud is resolved automatically.** `smol machine …` commands find a
  machine wherever it lives — local engine or smol cloud — so `smol machine ls`
  shows both. Force one side with `--local` / `--cloud`, or with a `local/<name>`
  / `cloud/<name>` prefix (a `mach-…` id is always cloud).

## Reuse a cloud build in GitHub Actions

From a clean Git checkout with an `origin`, run a trusted build once.

```sh
smol auth login
smol build --image docker.io/library/golang:1.24-bookworm -- go test -count=1 ./...
```

On success Smol freezes the machine. Save the printed machine ID as the
Actions variable `SMOL_BUILD_BASE` and keep the volume ID for cleanup. Each
`--from` invocation gets a private writable copy, checks out the current
commit, streams output, returns the command's exit status and deletes the copy.
You can run the same command from a laptop.

```sh
smol build --from "$SMOL_BUILD_BASE" -- go test -count=1 ./...
```

### Edit locally and run a remote build

From the repository root, pick a single generated file to bring back.

```sh
smol build --from "$SMOL_BUILD_BASE" --output bin/app -- go build -o bin/app ./cmd/app
./bin/app
```

Local `--from` includes **all tracked edits**, staged and unstaged. Stage new
files first. Check for secrets in the diff before running. When HEAD matches
the prepared commit, only a binary Git patch is uploaded. A different commit
sends a complete shallow checkout plus the patch. Preparation and GitHub
Actions require clean tracked files.

The CLI verifies the checksum and installs the file at the same relative path
after a successful build. Use a Git-ignored destination for repeated builds.
The image needs `sha256sum`. Leave off `--output` to stream logs and status
without fetching files. Each file transfer is limited to 100 MiB. Builds
default to Linux amd64. For another platform, use a compatible toolchain
and target, for example `-- env GOOS=darwin GOARCH=arm64 go build -o bin/app ./cmd/app`.

### GitHub Actions

Use a runner with this CLI installed. Store `SMOL_CLOUD_TOKEN` as a secret in
a protected GitHub environment restricted to your trusted branch. Use a
dedicated account with access to the base and no unrelated machines.

```yaml
on:
  push:
    branches: [main]
permissions:
  contents: read
jobs:
  test:
    runs-on: smol
    environment: trusted-build
    steps:
      - uses: actions/checkout@v4
        with:
          persist-credentials: false
      - env:
          SMOL_BUILD_BASE: ${{ vars.SMOL_BUILD_BASE }}
          SMOL_CLOUD_TOKEN: ${{ secrets.SMOL_CLOUD_TOKEN }}
        run: smol build --from "$SMOL_BUILD_BASE" -- go test -count=1 ./...
```

- **Trust.** The entire prepared VM is inherited, including background processes,
  ignored outputs and any secrets written by the preparation command. Use trusted
  images and code only. Never run fork code against this environment. The CLI
  checks for a protected push or manual dispatch and a matching repository and
  commit. Enforce access through GitHub environment rules.
- **Inputs.** Full checkouts upload a shallow snapshot of committed files (100 MiB
  compressed maximum). Local untracked files, Git config and runner environment
  variables stay behind. Submodules and LFS hydration are unsupported. The
  Linux amd64 image needs Git and a shell. Git cleans non-ignored untracked
  files in the branch. Recreate the base when the toolchain or dependencies change.
- **Lifetime.** Requires branchable machines and Mighty volumes. The base uses
  two vCPUs, 4 GiB RAM and a 20 GB volume. The frozen base and storage can incur
  charges. Child files disappear on deletion. Ctrl-C and SIGTERM on Unix trigger
  cleanup. After a forced kill or connection loss, check `smol cloud ls` and
  `smol volume ls` for leftover resources.

When done, remove the prepared machine and then its volume.

```sh
smol cloud rm --name "$SMOL_BUILD_BASE"
smol volume rm "$VOLUME_ID" --yes
```

## Ephemeral one-shot — `smol run`

| Command | Description |
|---------|-------------|
| `smol run <image> -- <cmd…>` | Boot an **ephemeral** machine, run a command, stream output, exit with its code, then discard the machine. |

## Machine lifecycle — `smol machine …`

| Command | Description |
|---------|-------------|
| `smol machine create --name <name> --image <ref>` | Create a **persistent** machine (does not run a command). Use `--from <path.smolmachine>` to create from a packed artifact (uses its layers, no pull). Restrict egress with `--allow-cidr`/`--allow-host`/`--outbound-localhost-only` (imply `--net`). Everything from the first bare argument on, flags included, becomes the workload command, so a bare `<name>` does not name the machine. `--credential NAME=ENV_VAR@HOST[,HOST...]` lets the workload use a host secret it never sees: the guest's `ENV_VAR` holds a placeholder, which the host replaces with the real value only on HTTPS requests to those hosts ([credential substitution](https://smolmachines.com/docs/introduction/concepts/isolation-networking-credentials#credential-substitution)). `--serial DEVICE[:BAUD]` passes a host serial device in as `/dev/ttySMOL0`, `/dev/ttySMOL1` and so on, in flag order. `--no-workspace` (also on `smol run`) leaves `/workspace` to the image, with no storage-disk directory bound or linked there. |
| `smol machine start --name <name>` / `smol machine stop --name <name>` | Start / stop a persistent machine. Add `--branchable` to `start` to make it a branch source (`--forkable` remains an alias). For trusted local egress interception, set `SMOLVM_INTERCEPTOR_TOKEN` and pass `--egress-interceptor 127.0.0.1:PORT` on each start. |
| `smol machine ls` | List machines, local **and** cloud (`--json`; `--local`/`--cloud` to scope). Alias: `list`. |
| `smol machine status --name <name>` | Show one machine's status (`--json`). |
| `smol machine rm --name <name>` | Delete a machine (`--force` to skip the confirmation prompt). Alias: `delete`. |
| `smol machine exec --name <name> -- <cmd…>` | Run a command in a machine (`--stream` for live output; `-e KEY=VALUE`, `-w DIR`, `-i/-t`). Inject secrets host-side for the call with `--secret-env GUEST=HOST_VAR` / `--secret-file GUEST=/path` (never persisted). |
| `smol machine shell --name <name>` | Interactive shell into a machine. Alias: `sh`. |
| `smol machine cp <src> <dst>` | Copy files host↔guest (`name:/path` denotes a guest path). |
| `smol machine logs --name <name>` | Fetch machine logs (`--tail N`). Here `-n` is short for `--tail`, not `--name`. |
| `smol machine branch --from <source> --name <child>` | Create an independent child from a running branchable machine (copy-on-write RAM + disks). Use `--branchable` on the child to branch again; `--keep-machine-id` keeps the source's `/etc/machine-id` in the child so Nx-style caches keyed by it survive (hostname and SSH host keys are still re-minted). `fork`, `--golden`, and `--forkable` remain compatibility aliases. |
| `smol machine checkpoint --name <source> --store <store> --output <point.smolcheckpoint>` | Capture a periodic local rollback point as a self-contained directory while reusing unchanged RAM and disk chunks from the store. Omit `--store` to write one portable file. |
| `smol machine checkpoint --export-from <point> --output <file.smolcheckpoint>` | Export a stored checkpoint directory as one portable file. |
| `smol machine checkpoint-prune --store <store>` | Reclaim objects that no retained checkpoint in the store references. |
| `smol machine restore --checkpoint <point-or-file> --name <machine>` | Restore a stored directory or portable checkpoint as a running branch source. |
| `smol machine move --name <machine> [--as <cloud-name>] [--net] [--keep-local]` | Move a running local machine to Smol Cloud, processes and memory included. It pauses here at the moment it is saved; if the move fails, `smol machine resume` continues it here. `--keep-local` sends a copy and leaves it running. A Mac's machine moves to an arm64 cloud machine. It prints a link that opens the moved machine's terminal in the browser. A terminal open in the machine keeps its program running through the move, and the next plain shell opened there picks it up. Afterwards its name follows it: `smol machine exec --name <machine>` runs in the cloud, `smol machine ls` shows `moved -> cloud/<name>`, and `local/<machine>` addresses the paused copy, which `resume` brings back and `rm` removes. |
| `smol machine restore --checkpoint <file> --name <machine> --cloud [--net]` | Upload a checkpoint file taken on this computer and resume it as a cloud machine. |
| `smol cloud checkpoint upload <file>` | Upload a checkpoint file so it can be restored in the cloud by id. |
| `smol machine images --name <name>` | List a machine's cached images and storage usage (`--json`). |
| `smol machine prune --name <name>` | Reclaim a machine's disk: free unreferenced layers, or `--all` to purge the cache (`--dry-run` to preview; `--all` requires the machine stopped). |
| `smol machine update --name <name> …` | Modify a **stopped** machine: add/remove volumes/ports/env, set `--cpus`/`--mem`/`--workdir`, toggle `--net`/`--gpu`, expand `--storage`/`--overlay` (expand-only). Use `--no-egress-interceptor` to explicitly clear a prior interceptor requirement. |
| `smol machine monitor --name <name>` | Supervise a machine in the foreground with health checks (`--health-cmd`, `--interval`, `--health-retries`) and a restart policy (`--restart never\|always\|on-failure\|unless-stopped`). Pass the same interceptor address and token environment variable to rebind it on automatic restart. |
| `smol machine data-dir --name <name>` | Print the machine's on-disk data directory (scripting/debugging). |

## Kubernetes clusters (`smol kubernetes …`)

Each cluster is k3s in one local machine named `smol-k8s-<name>`
([docs](https://smolmachines.com/docs/local/smol-cli-reference#smol-kubernetes)).

| Command | Description |
|---------|-------------|
| `smol kubernetes create <name>` | Create and start a cluster, printing it as JSON once it is ready. Size it with `--cpus`, `--memory-mib` and `--storage-gib` (2, 3072 and 8 by default). |
| `smol kubernetes kubectl <name> <args…>` | Run the cluster's bundled `kubectl` inside the machine, so file paths refer to the guest. |
| `smol kubernetes kubeconfig <name> --output <file>` | Write a private kubeconfig to a new file without changing your host's `kubectl` contexts. |
| `smol kubernetes import-images <name> <archive>` | Stream a host Docker or OCI image archive into a running cluster, without a registry. |
| `smol kubernetes stop <name>` / `start <name>` | Stop compute, keeping the cluster's data / start it again. |
| `smol kubernetes delete <name> --yes` | Permanently delete the cluster and its persistent volumes. |
| `smol kubernetes list` / `status <name>` / `logs <name>` | Clusters and their readiness as JSON, and recent server logs. |

## Smolfile (declarative) — `smol file …`

| Command | Description |
|---------|-------------|
| `smol file init` | Scaffold a `Smolfile` in the current directory. |
| `smol file up` / `smol file down` | Bring the `Smolfile`-defined machine up / down. A Smolfile's `volumes` are read-only unless marked `:rw`, must sit inside the Smolfile's directory (share another with `--allow-mount PATH`), and are shown for approval the first time and whenever they change (`--yes` approves without asking). |

## Fused policy rollouts — `smol rollout …`

These commands administer the framework-aware rollout service on a CUDA node.
They use the loopback node API at `http://127.0.0.1:8080/api/v1` by default;
pass `--api-url` when it listens elsewhere.

| Command | Description |
|---------|-------------|
| `smol rollout executor ensure <name> --endpoint <vllm-url> --adapter-root <dir>` | Create a vLLM executor or verify that an identical registration already exists; add `--fallback-pool <name>` for unsupported workloads. |
| `smol rollout executor ls` / `status <name>` | Inspect executor capacity, queue state, capabilities, and published policies. |
| `smol rollout executor rm <name>` | Drain requests, unload adapters, and remove the executor. |
| `smol rollout policy publish --executor <name> --policy <name> --version <version> --adapter <dir>` | Hash, verify, load, and atomically publish one immutable LoRA version. |
| `smol rollout policy retire --executor <name> --policy <name> --version <version>` | Stop routing and unload one version after active requests drain. |

## Artifacts — `smol pack …`

| Command | Description |
|---------|-------------|
| `smol pack create …` | Build a packable `.smolmachine` image artifact. |
| `smol pack push <ref>` / `smol pack pull <ref>` | Push / pull artifacts to/from a registry. |
| `smol pack inspect <ref>` | Inspect an artifact in a registry. |

## Registries — `smol registry …`

| Command | Description |
|---------|-------------|
| `smol registry ls` | List the registries you have stored credentials for. |
| `smol registry catalog [host]` | List repositories in a registry (`GET /v2/_catalog`; `--json`). Not every registry exposes the catalog endpoint. |
| `smol registry tags <reference>` | List the tags of a repository (`--json`). |
| `smol registry login` / `smol registry logout` | Authenticate to / forget a registry (aliases of `smol auth login` / `logout`). |

## Authentication — `smol auth …`

| Command | Description |
|---------|-------------|
| `smol auth login` / `smol auth logout` | Authenticate to the registry and cloud (OAuth device flow) — one token covers both the artifact registry and the smol cloud API. |

## smol cloud — `smol cloud …`

Cloud machines are also reachable through `smol machine …` with `--cloud` (or a
`cloud/<name>` prefix); this group holds the cloud-only operations.

For cloud machines, `state: "started"` means only that the VM process launched.
It is **ready for work** only when `ready: true`: the guest agent is reachable
and, when a port is published, that port is accepting connections. Cloud start
and deploy output distinguishes these conditions; do not treat “VM launched” as
permission to exec, connect, or expect the workload to respond.

| Command | Description |
|---------|-------------|
| `smol cloud deploy <ref>` | Create + start a machine on the cloud cluster. Scope egress with `--allow-host`/`--allow-cidr`. |
| `smol cloud ls` | List cloud machines. |
| `smol cloud rm --name <id>` | Delete a cloud machine. |
| `smol cloud scale …` | Scale a cloud deployment. |
| `smol cloud shell --name <name>` | Interactive shell into a cloud machine. Alias: `sh`. |

> **Scoped egress and image pulls.** A cloud machine pulls its base image the
> first time it runs a command, so a `--allow-host` scope automatically also
> permits the image's own registry (e.g. `docker.io` for Docker Hub) — you do
> not need to list it yourself. A registry that serves image blobs from an
> unrelated CDN (some private registries) may still need an extra `--allow-host`
> for that CDN; the pull error names the host it could not reach.

## Config — `smol config …`

| Command | Description |
|---------|-------------|
| `smol config set <key> <value>` | Set a config value (e.g. cloud endpoint, API key). Plain-HTTP endpoints are rejected for non-loopback hosts. |
| `smol config show` | Show config (secrets masked). |

> This reference is a map of the command surface; for authoritative flags and
> defaults always use `smol <command> --help`.

## Storage

Storage is filesystems: a folder of files you can use from any computer and from
cloud machines (`smol fs` or `smol filesystem`). A machine's own disk is kept with
the machine and needs no setup.

```sh
smol fs put ./project project            # copy a folder up
smol fs ls project:/                     # list files
smol fs get project ./copy               # copy it back down
smol fs mount project ~/project          # open it as a folder
smol cloud deploy library/python:3.12 --name agent --fs project:/work
```

Any number of computers and machines can use it at the same time, on macOS, Linux and
Windows. Each one sees what the others write a few seconds later. Add `:ro` to `--fs`,
or `--read-only` to `mount`, where files should only be read.

## Cloud filesystems

You can use `smol fs` or `smol filesystem` for every filesystem command.

Sign in first. The `smol` download includes the mount helper, `mighty-client`,
beside `smol`. Choose a new or empty folder.

```bash
smol auth login
smol fs create project
smol fs mount project "$HOME/project"
```

When you create a filesystem on Smol Cloud, the client compares connection
latency to Los Angeles and Iowa. It sends a region preference when the
measurements show a clear winner. The service picks the storage location,
which stays the same when you mount from another device. Custom Cloud
endpoints skip these measurements.

To copy files without keeping a folder mounted, use `put`, `get`, `ls` and `rm`.
`put` creates the filesystem if you do not have one with that name.

```bash
smol fs put ./project project             # the folder's contents
smol fs put notes.md project:/docs/       # one file
smol fs ls project:/docs
smol fs get project:/docs/notes.md
smol fs get project ./copy
smol fs rm project:/docs/notes.md
```

They work while the filesystem is open elsewhere, and the files they copy appear there.

To give a cloud machine the same files, name the filesystem and a path when you
create it:

```bash
smol cloud deploy library/python:3.12 --name agent --fs project:/work
smol cloud deploy library/python:3.12 --name viewer --fs project:/work:ro
```

The files are there before the machine's command starts. Mount the same filesystem in as
many machines as you like. What one writes, the others and your computers see a few
seconds later. When a machine stops, it publishes its last edits first. A machine with a
filesystem mounted has open network access and cannot be branched or paused.

Work in the folder as usual. Files load on demand and edits upload in the
background. Browse and download published files under **Filesystems** in Smol
Cloud. Machine disks are managed separately.

```bash
smol fs ls                          # all your filesystems
smol fs status "$HOME/project"
smol fs flush "$HOME/project"
smol fs unmount "$HOME/project"
```

`smol fs rm NAME --yes` permanently deletes a filesystem and its data. Stop the machines
that use it and unmount it first. `--force` deletes it anyway, and edits that have not
been sent are lost.

Use a filesystem name to mount and the local directory to check status, flush
or unmount. The default 20 GiB cache target applies to clean data. Adjust it
with `--cache-size` on mount. Leave room for edits and metadata. A larger cache
does not guarantee offline access. Flush before disconnecting and keep local
state until edits have synced. Windows requires ProjFS and a local NTFS folder.
Use `--foreground` when running under a service manager.

### Writing from several places

Edits are sent by themselves, about a second after a burst of them ends, and show up in
the other mounts a few seconds later. A program that never stops writing is sent every
five seconds.

- `smol fs flush PATH` sends everything now. When it returns, the others can fetch it.
- `smol fs reload PATH` also brings in everything the others have sent.

If the same file changes in two places before they have synced, both versions are kept.
The first one keeps the name. The other is saved beside it, for example as
`notes.conflict-1a2b3c.txt`. File locks work within one computer or machine, not between
them, so let one of them at a time use a database file.

### One writer at a time

`smol fs create NAME --single-writer` makes a filesystem that one computer or machine
writes at a time. `smol fs ls` shows which kind each one is, and it cannot be changed
later. Filesystems made with smol 1.45.7 or earlier are of this kind.

Mounting on another computer requests write access. The previous writer publishes its
changes and becomes a reader. Check `smol fs status PATH` before editing, and use
`smol fs take PATH` to request ownership again. A cloud machine keeps writing until it
stops. `put` and `rm` stop with a message while someone else is writing. Mounts with
`--read-only` follow along and must be mounted again to write.

### Replicated writes

On Linux and macOS, add `--replica store` on the first mount of a new
`--single-writer` filesystem to synchronously replicate edits. This adds network latency.
Use the same flag on every mount. Only one writer can
attach, so unmount before moving machines. If the writer crashed, confirm
it has stopped and retry with both `--replica store` and `--recover-replica`.
Replicated filesystems cannot be mounted by ordinary or read-only clients.
