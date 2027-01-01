# smol — Python SDK

### Raw TCP tunnels

Use a published guest port with any TCP client, locally or in smol cloud:

```python
async with machine.tunnel(22222) as endpoint:
    reader, writer = await asyncio.open_connection(endpoint.host, endpoint.port)
    # Exchange bytes with the guest service.
    writer.close()
    await writer.wait_closed()
```

Install `smolmachines[tunnel]` for cloud tunnels. Cloud authentication stays in
the transport, not in the endpoint URL. Leaving the context closes the listener
and its connections. Set `MachineConfig(wait_for_ports=False)` if you need to
start the service after creation; guest command readiness is still checked.

Embed isolated **microVM sandboxes** directly in your Python code. Same API
locally (embedded engine, no server) or against **smol cloud** — the
backend is chosen via `ConnectOptions` / `SMOL_CLOUD_TOKEN`. Mirrors the
[Node SDK](../node).

> **Supported platforms** (native *local* transport): macOS **Apple Silicon**,
> **Windows x64** with Windows Hypervisor Platform, and
> **Linux x64/arm64 with glibc ≥ 2.28** (RHEL 8+, Debian 10+, Ubuntu 18.10+, Amazon
> Linux 2023; the wheel is tagged `manylinux_2_28`). The **cloud** transport works
> anywhere the wheel installs. Not yet published: macOS Intel, and glibc < 2.28
> (Amazon Linux 2).
> On Windows, enable Developer Mode or run the first boot from an elevated shell
> so the guest filesystem can create symbolic links.

```python
from smol import Machine, MachineConfig, ResourceSpec

# Local — no server. The SDK is in your process; the VMM is a separate,
# seccomp/Landlock-confined helper. For local images, pass a Docker/OCI
# save archive path or an unpacked rootfs directory as MachineConfig(image=...).
# The image is pulled once; later machines of the same image start from it in
# about a second.
config = MachineConfig(image="python:3.12", resources=ResourceSpec(cpus=2, memory_mb=1024, network=True))
with Machine.create(config) as m:
    res = m.exec(["python", "-c", "print(2 ** 10)"])
    res.assert_success()
    print(res.stdout)            # 1024
    m.write_file("/tmp/in.txt", "hi")
    print(m.read_file("/tmp/in.txt").decode())

# Local intercepted egress: supply a trusted loopback service and its token.
import os
from smol import EgressInterceptor
binding = EgressInterceptor("127.0.0.1:9000", os.environ["SMOLVM_INTERCEPTOR_TOKEN"])
with Machine.create(MachineConfig(network=True, egress_interceptor=binding)) as m:
    pass
# A pause never saves the binding. m.resume() gives the handle's own again;
# pass a fresh one after rotating the token: m.resume(egress_interceptor=new_binding)
# A new process must supply the binding again when connecting to a stopped or paused machine:
# Machine.connect("my-persistent-machine", ConnectOptions(target="local", egress_interceptor=binding))

# Branch a prepared machine: a CoW clone of its RAM and disks, typically under
# 200ms, so a warm environment is reused instead of rebuilt. Pass network=True
# whenever an image has to be pulled.
source = Machine.create(MachineConfig(image="alpine", network=True, branchable=True))
branch = source.branch("b1")

# Periodic local rollback points reuse unchanged RAM and disk chunks.
first = source.checkpoint("./points/1.smolcheckpoint", store="./points/store")
second = source.checkpoint("./points/2.smolcheckpoint", store="./points/store")
restored = Machine.restore_checkpoint("./points/2.smolcheckpoint", "restored")
Machine.export_checkpoint("./points/2.smolcheckpoint", "./point-2.smolcheckpoint")
Machine.prune_checkpoint_store("./points/store")

# smol cloud — create() waits until it is ready for work.
from smol import ConnectOptions
m = Machine.create(
    MachineConfig(image="alpine:3.20"),
    ConnectOptions(target="cloud"),  # uses SMOL_CLOUD_TOKEN
)
try:
    print(m.exec(["echo", "ready for work"]).stdout)
finally:
    m.delete()
```

### Find local machines across processes

Create a labeled persistent machine and find it later through the shared host database,
including after the creating process exits:

```python
from smol import ConnectOptions, Machine, MachineConfig

local = ConnectOptions(target="local")
m = Machine.create(MachineConfig(image="alpine", network=True, labels={"project": "agent"}, persistent=True), local)
try:
    matching = Machine.list(local, labels={"project": "agent"})
    assert any(item.id == m.id for item in matching)
finally:
    m.delete()
```

Calling `Machine.list()` without a target still lists Cloud machines, as before.

### Keep a local machine across processes

On Windows, use the context manager or call `delete()` explicitly. A VM can
survive an application crash. On macOS and Linux, a local machine is tied to
the process that starts it. `persistent=True` keeps
its record, so another process can `Machine.connect` to it, but the VM itself
shuts down when the process exits: cleanly, so what it wrote is kept, and
`connect` boots it again. To keep the VM running after the process exits or
crashes, set `detach=True`; the machine remembers it, and you stop or delete it
when you are done:

```python
from smol import ConnectOptions, Machine, MachineConfig

local = ConnectOptions(target="local")
m = Machine.create(MachineConfig(name="workspace", image="alpine", persistent=True, detach=True), local)
m.exec(["sh", "-c", "echo hi > /root/note"])
# ...this process can exit; the VM keeps running...

later = Machine.connect("workspace", local)  # from any process
print(later.exec(["cat", "/root/note"]).stdout)
later.delete()
```

### Async: `AsyncMachine` (non-blocking)

`Machine` is synchronous — each call blocks the calling thread. When you're
driving many machines from one event loop (a fleet of disposable workers), use
`AsyncMachine`: the **same API**, but every I/O method is a coroutine that runs
off the loop, so launches and calls overlap instead of serializing.

```python
import asyncio
from smol import AsyncMachine, MachineConfig, ConnectOptions, PortSpec

async def main():
    cfg = MachineConfig(image="alpine:3.20", ports=[PortSpec(host=8080, guest=8080)])
    conn = ConnectOptions(target="cloud")  # or SMOL_CLOUD_TOKEN
    # Launch a fleet concurrently — none blocks the loop.
    machines = await asyncio.gather(*(AsyncMachine.create(cfg, conn) for _ in range(8)))
    try:
        await asyncio.gather(*(m.wait_until_ready() for m in machines))
        # Reach a service inside a vm via the authed connect bridge (no tunnel):
        health = await machines[0].request(8080, "healthz")
    finally:
        await asyncio.gather(*(m.delete() for m in machines))

asyncio.run(main())
```

Every `Machine` method has an `await`able counterpart on `AsyncMachine`
(`create`/`connect`/`exec`/`wait_until_ready`/`request`/`branch`/…), plus
`async with` for auto-delete. `endpoint(port)` stays synchronous — it only builds
a URL and does no I/O.

A local `Machine.connect(name)` waits for published application ports by default.
For cleanup or management while a service is stopped, use
`Machine.connect(name, ConnectOptions(target="local", wait_for_ports=False))`;
this waits for guest execution without requiring the service to listen.

### Fused multi-policy rollouts

`RolloutClient` is the thin generation boundary for TRL, Unsloth, and custom RL
loops. The node keeps one vLLM engine hot, verifies immutable LoRA versions, and
submits cross-policy cohorts concurrently so vLLM can continuously batch them.

```python
from smol import RolloutClient

rollouts = RolloutClient("http://127.0.0.1:8080/api/v1", "qwen")
rollouts.ensure_vllm_executor(
    endpoint="http://127.0.0.1:8000",
    adapter_root="/var/lib/smol/adapters",
    fallback_pool="isolated-rollouts",
)
rollouts.publish_policy("experiment-a", "step-40", "/var/lib/smol/adapters/a-40")
result = rollouts.generate(
    idempotency_key="experiment-a-step-40-batch-7",
    policy="experiment-a",
    prompts=[[1, 2, 3]],
    max_tokens=64,
    temperature=0.9,
    logprobs=1,
)
```

Inside a branched rollout worker, no configuration is required: `RolloutClient()`
discovers its authenticated node assignment from `/etc/smolvm/branch-env` and
automatically groups workers from the same branch batch into a bounded cohort.
Pass `auto_fork_cohort=False` only when the application already supplies an
explicit `cohort_id`, `cohort_size`, and `cohort_max_wait_ms`.

Optional framework adapters are explicit imports, so the base SDK remains free
of PyTorch, PEFT, Transformers, Unsloth, and vLLM dependencies:

```python
from smol.integrations import (
    UnslothVllmExecutor,
    add_transformers_forkpoint,
    publish_peft_adapter,
)
```

The vLLM backend must bind to loopback, enable runtime LoRA updates, and reserve
one spare CPU LoRA slot so a new version can load before the old version drains.

### LlamaIndex tools

Install `smolmachines[llama-index]` to let a LlamaIndex agent run shell commands
and Python inside a local microVM. No networking is enabled by default; pass
`resources=ResourceSpec(allow_hosts=[...])` to grant selected guest destinations.

```python
from llama_index.core.agent.workflow import FunctionAgent
from smol.llama_index import SmolLlamaIndexTools

async def run_agent(llm):  # supply a LlamaIndex function-calling LLM
    with SmolLlamaIndexTools(target="local") as sandbox:  # or target="cloud"
        agent = FunctionAgent(tools=sandbox.tools(), llm=llm)
        return await agent.run(user_msg="Write a Python file and run it")
```

The tools use one VM throughout the context and delete it on exit. Pass
`machine=your_machine` to use a caller-owned VM without deleting it. Each
command has a 30-second timeout and a 50 KiB combined output cap; crossing the
cap closes the stream and stops the command locally; on Cloud, the command may
continue until its configured timeout. The default image includes Python. Cloud VMs created by
this adapter also have a one-hour deletion TTL if the process loses control.

### NeMo Gym sandbox provider

Install the optional integration and select the same `smol` provider for local
SmolVM or Smol Cloud:

```bash
pip install 'smolmachines[nemo-gym]'
```

```yaml
sandbox:
  smol:
    target: local                 # or cloud; cloud reuses `smol auth login`
    checkpoints:
      ghcr.io/acme/swe:ready:
        machine: swe-source       # running MachineConfig(branchable=True) machine
        ports: [8000]
        resources:                # describe the prepared source's capacity
          cpu: 4
          memory_mib: 8192
          disk_gib: 20
        provider_options:         # describe its inherited egress policy
          allow_hosts: [api.example.com]
    fork_batch_window_ms: 2        # coalesce concurrent episode creates
    fork_batch_size: 32            # compatibility config name
  default_metadata:
    sandbox-api: smol
```

NeMo Gym discovers the provider through its standard
`nemo_gym.sandbox_providers` entry point. A normal image creates a fresh
microVM. An exact image match in `checkpoints` instead creates every episode as
a live RAM/disk copy-on-write branch of that prepared machine, so repositories,
dependencies, services, and caches can already be running when the agent takes
its first action. The provider implements exec, files, resource limits, scoped
egress, declared service ports, entrypoint overrides, TTL cleanup, and the same
configuration for local and cloud targets. Handles serialize without credentials
and reconnect through the receiving SDK session, as required by DeepSWE's
agent/verifier lifecycle. Cloud checkpoint episodes with a TTL use Smol Cloud's
durable lease controller, so they are reclaimed even if the NeMo Gym process
exits unexpectedly.

Configured branches inherit the source's resource shape, network policy, and running
workload. Declare those inherited properties in the checkpoint mapping. A task's
resource request may be smaller than the declared capacity, while its network
policy, entrypoint, and ports must match exactly; incompatible requests fail
instead of silently running with different isolation. NeMo Gym's standard
sandbox provider contract supports episodes branched from a prepared source.

To branch an arbitrary live trajectory state, create that source as branchable
and call the Smol provider's extension at the decision point:

```python
from nemo_gym.sandbox.providers.base import SandboxSpec
from smol.nemo_gym import SmolProvider

provider = SmolProvider(target="local")  # or target="cloud"
checkpoint = await provider.create(
    SandboxSpec(
        image="ghcr.io/acme/swe:ready",
        provider_options={"branchable": True},
    )
)
await provider.exec(checkpoint, "./agent-step-1")
await provider.exec(checkpoint, "./agent-step-2")

branches = await provider.branch(checkpoint, count=16, name_prefix="candidate")
```

The provider's exact-state fan-out waits for active commands and then retains the
source as a stable branch point. Every returned sandbox is an independent COW
leaf; close the children before the source. SmolVM itself supports nested
branching when a child is created with `branchable=True`, while this provider
returns leaves by default for predictable episode cleanup.

### Harbor environment provider

Run Harbor or Terminal-Bench trials as isolated copy-on-write SmolVM branches:

```bash
pip install 'smolmachines[harbor]'

harbor run \
  --dataset terminal-bench@2.0 \
  --agent oracle \
  --env smol.harbor:SmolEnvironment \
  --n-concurrent 16
```

The provider uses Harbor's standard custom-environment interface and works with
the same SDK configuration locally or on Smol Cloud. By default, the first
trial for each distinct environment creates a warm checkpoint from its
published `docker_image`; concurrent and later trials branch clean RAM/disk COW
children from that source. Set `--environment-kwarg auto_checkpoint=false`
for cold one-machine-per-trial behavior.

To use an environment prepared before the Harbor job, map its image reference
or Harbor environment hash to the running checkpoint:

```yaml
environment:
  import_path: smol.harbor:SmolEnvironment
  kwargs:
    target: cloud
    checkpoints:
      ghcr.io/acme/swe:ready:
        machine: mach-prepared-swe
        resources:
          cpus: 4
          memory_mb: 8192
          storage_mb: 20480
        network_mode: public
```

Branches preserve initialized process and filesystem state rather than
merely reusing image layers. The initial implementation supports Linux
single-container tasks with a published `docker_image`; Docker Compose and
Dockerfile-only tasks fail clearly instead of silently changing semantics.

### Ray Sandboxes backend

Run `ray.experimental.sandbox` (Ray 2.58+) on smol machines instead of gVisor
containers. Each sandbox gets its own Linux kernel, so io_uring, eBPF, perf and
overlayfs/cgroup2 mounts (Docker inside a sandbox) work:

```bash
pip install 'smolmachines[ray]'
```

```python
import ray
from ray.experimental import sandbox
from smol import ray_sandbox

ray.init(runtime_env=ray_sandbox.use_smol())        # use_smol("cloud") without /dev/kvm
sb = sandbox.create(image="python:3.12-slim", cpu=0, workdir="/workspace")
ray.get(sb.exec.remote("python3 -V"))
children = ray_sandbox.branch(sb, 20)               # live copy-on-write branches
```

`use_smol()` swaps in a `Sandbox` actor that builds its runtime on smol, so the
rest of the code is unchanged Ray. `ray_sandbox.branch` branches a running
sandbox, warm processes included, into new `Sandbox` actors in one batch, with
no checkpoint written. With Ray's checkpoint/restore API
([ray-project/ray#66471](https://github.com/ray-project/ray/pull/66471)),
`checkpoint`, `sandbox.restore`, `pause` and `resume` work too. A local
checkpoint bundle holds the portable artifact; a cloud one names a durable
cloud checkpoint. Ray workers need `smolmachines` installed, as for any Ray
dependency; `RAY_SANDBOX_SMOL_TARGET=cloud` selects Smol Cloud in every process.

## Architecture
- **Pure-Python layer** (`python/smol`): `Machine`, transports, types, errors —
  zero third-party deps (the cloud transport uses only `urllib`).
- **Native core** (`src/lib.rs`, crate `smol-py`): a `pyo3` extension that drives
  the `smolvm` engine for the local path — the Python analogue of the
  `smol-node` NAPI crate. The local API is **synchronous** (the engine blocks).
  The extension is in your process; the VMM is not — it runs as a separate
  `smol-vmm` helper, seccomp- and Landlock-confined on Linux.
- **Cloud transport**: a REST client to smol cloud `/v1` whose request/response
  shapes match smol cloud's OpenAPI contract (Bearer `smk_…`).

### Disposable workers: wait for `ready`, then connect (cloud)

Launching a machine as a **disposable agent runtime** has two easy-to-miss steps;
both are first-class here.

`Machine.create()` already waits for the machine to be **ready** — not merely
`started`. `state == "started"` means the VM process launched; the guest is
still booting and is **not** usable yet. Acting on `started` is the classic
teardown race (works on a slow cold start, times out on a warm one). Gate on the
unambiguous signal:

```python
m = Machine.create(
    MachineConfig(image="alpine:3.20", ports=[PortSpec(host=8080, guest=8080)]),
    ConnectOptions(target="cloud"),
)
try:
    # create() already waited: the guest agent is reachable and the published
    # port is accepting connections.
    # Reach a service INSIDE the vm through the authenticated connect bridge —
    # no Cloudflare/localhost.run tunnel, no public exposure, no egress allow-list.
    # Have the worker LISTEN on a published port and connect *inbound*:
    print(m.request(8080, "healthz").decode())     # authed HTTP to the guest port
    ep = m.endpoint(8080, "/socket")               # or build a ws:// url for your ws client
    # websocket.connect(ep.ws_url, additional_headers=ep.headers)
finally:
    m.delete()

# Machine.connect() intentionally does not wait for readiness, and does not
# start a stopped machine (one made with POST /v1/machines is stopped until
# started), so start it if it is stopped:
existing = Machine.connect(machine_id, ConnectOptions(target="cloud"))
if existing.info().get("state") == "stopped":
    existing.start()  # waits for readiness
else:
    existing.wait_until_ready()
```

## API

`machine.pause()` saves execution durably and stops the VM; `machine.resume()`
restores its processes, RAM and disks under the same identity. Use a branchable
machine. Unlike stop/start, resume does not boot a fresh guest. Local saves need
the machine's data directory; cloud saves use object storage. Existing network
connections may need to reconnect. Both methods are awaitable on `AsyncMachine`.
- `Machine` (sync) / `AsyncMachine` (awaitable, non-blocking) — identical surface; see the async example above.
- `RolloutClient` — publish versioned LoRAs and generate single- or multi-policy cohorts.
- `Machine.create(config=None, conn=None)` — create and start a machine; cloud
  waits for `ready is True` before returning.
- `Machine.connect(machine_id, conn=None)` — attach without waiting; call
  `wait_until_ready()` before use, or `start()` if the machine is stopped.
- `machine.exec(command, opts=None)` / `machine.run(image, command, opts=None)` → `ExecResult`.
  `ExecOptions(env=..., workdir=..., timeout=1.5, user="nobody")`: `user` runs
  the command as that user on an image machine (a bare VM refuses it rather than
  running it as root); on the cloud the SDK first checks that the control plane
  applies it and raises `NotSupportedError` before running anything if not.
- `machine.exec_stream(command, opts=None)` → `ExecStream`, an iterator of
  event dicts. `stream.kill()` stops the command from any thread; `break`,
  `close()` or leaving a `with` block kills it too. On `AsyncMachine`,
  cancelling the task kills a local `exec` or `exec_stream`.
- `smol.local_availability()` → `(available, code, reason)`: whether this host
  can run local machines, without booting one.
- `smol.set_seed_digest_ttl(seconds)` *(local)*: let new machines start from an
  image already on this host without asking its registry (so also offline), for
  `seconds` after the registry last resolved it. A moved tag or revoked
  credential is not noticed until then. Off by default; applies to the process.
- `machine.read_file(path)` → `bytes` / `machine.write_file(path, data, mode=None)`
- `machine.ready()` / `machine.ready_at()` / `machine.wait_until_ready(timeout_s=120, interval_s=1)`  *(cloud)*
- `machine.endpoint(port, path=None)` → `PortEndpoint` / `machine.request(port, path=None, method="GET", data=None)` → `bytes`  *(cloud connect bridge)*
- `machine.pull_image(image)` / `machine.list_images()`  *(local)*
- `machine.resize(cpus=None, memory_mb=None, storage_gb=None, overlay_gb=None)` → `MachineResources`  *(local)* — add CPUs, RAM or disk to a running machine without rebooting it; sizes are totals
- `machine.ports()` / `machine.publish(guest, host=None, protocol="tcp")` / `machine.unpublish(guest=None, host=None)` — expose a guest port of an existing machine, running or stopped, without a restart. On the cloud the machine's node picks the host port.
- `machine.set_network_policy(policy)` — change what an existing machine may reach outbound: `"allow-all"`, `"deny-all"`, or `{"allow_hosts": [...], "allow_cidrs": [...]}`. Locally the machine must be stopped; on the cloud a running machine takes a new allow list at once, switching it to or from `"allow-all"` needs it stopped first, and `"deny-all"` is refused once the machine has run.
- `machine.stop()` / `machine.delete()` / `machine.state()`
- Use it as a context manager to auto-`delete()` on exit.
- Errors are typed: `SmolError` (with `.code`), `ExecutionError`,
  `NotSupportedError`, `InvalidConfigError`.

`ExecResult` has `.exit_code`, `.stdout`, `.stderr`, `.success`, `.output`, and
`.assert_success()`.

### API keys the workload uses without seeing

Bind a credential to the hosts it is for. The guest variable holds a
placeholder, and the real value is substituted only in the headers of HTTPS
requests to those hosts:

```python
import os
from smol import CredentialSpec, Machine, MachineConfig

with Machine.create(MachineConfig(
    image="alpine:3.20",
    credentials=[CredentialSpec(
        name="notion",
        env_var="NOTION_API_KEY",
        hosts=["api.notion.com", "files.notion.com"],
        value=os.environ["NOTION_API_KEY"],
    )],
)) as m:
    m.exec(["sh", "-c", 'curl -H "Authorization: Bearer $NOTION_API_KEY" https://api.notion.com/v1/users/me'])
```

- Hosts are exact names; list each subdomain.
- Locally the value stays in this process's memory. Without `value`, this
  process's own `env_var` is read at each start. `methods=["GET", "HEAD"]`
  limits a read-only token.
- On the cloud, a credential with a `value` is stored for your account under
  `name`; one without refers to a credential already stored there.

Change a machine's bindings or values later, even while it runs; the next
request to a bound host uses them, with no restart:

```python
machine.set_credentials([
    CredentialSpec(name="notion", env_var="NOTION_API_KEY", hosts=["api.notion.com"]),
    CredentialSpec(name="github", env_var="GITHUB_TOKEN", hosts=["api.github.com"], value=token),
])
machine.update_credential_values({"notion": rotated_key})
```

`set_credentials` replaces the whole set: a binding left out is removed.
On the cloud a value belongs to your account's credential of that name, so
updating it reaches every machine bound to it.

## Filesystems and volumes (cloud)

A filesystem holds files that many machines and computers can read and write at
the same time. Each one sees what the others write a few seconds later.

```python
from smol import Filesystem, FilesystemMount, Machine, MachineConfig

Filesystem.create("project")
m = Machine.create(MachineConfig(
    image="python:3.12",
    filesystems=[FilesystemMount("project", "/work")],
))
```

Pass `read_only=True` where files should only be read. A machine with a filesystem
needs open network access and cannot be branched or paused. `smol fs` opens the same
files on your computer.

A volume is a disk for one machine at a time, such as a database's. It is kept when
the machine is deleted.

```python
from smol import Volume, VolumeMount

Volume.create("pgdata", size_gb=20)
db = Machine.create(MachineConfig(
    image="postgres:17",
    volumes=[VolumeMount("pgdata", "/var/lib/postgresql")],
))
```

## Cache disks (cloud)

A cache disk is a disk image many machines start from, each through its own
copy-on-write layer: dependencies, build caches, datasets. Publish a stopped
machine's cache as the next version, and later machines start from it.

```python
from smol import CacheDisk, CacheDiskRef, Machine, MachineConfig

CacheDisk.create("deps")                                          # v0: empty
m = Machine.create(MachineConfig(image="node:22", cache_disk=CacheDiskRef("deps")))
m.exec(["sh", "-c", "cd /cache && npm install"])
m.stop()
m.publish_cache_disk()                                            # v1
```

One checkpoint can resume with many caches. Create the base machine with an
empty cache as a slot, which attaches it unmounted, and checkpoint it warm.
Each restore then mounts its own cache there, no larger than the slot and at
the slot's mount path:

```python
base = Machine.create(MachineConfig(image="node:22", cache_disk=CacheDiskRef("slot-20g", slot=True)))
ckpt = base.checkpoint()
a = Machine.restore_checkpoint(ckpt.id, "project-a", cache_disk=CacheDiskRef("project-a"))
```

## Jobs: long commands that survive a dropped connection (cloud)

`exec` holds one HTTP request open for the whole command, so a network blip or
a long build can lose it. A job starts the command detached and returns its id
at once. Its output and exit code stay in the machine, and the machine does not
auto-stop while it runs:

```python
job = m.start_job(["make", "test"], workdir="/src", timeout=3600)
done = job.wait()                      # polls; done.state == "exited", done.exit_code
log = job.read_all()                   # all of stdout, byte-exact
page = job.output(stream="stderr", offset=0)  # then page.next_offset
```

`state` is `"lost"` if the machine stopped under the job. `job.cancel()` stops
it (exit 143), and `m.job(job_id)` picks a job up again from another process.
`AsyncMachine.start_job` returns an `AsyncJob` with the same methods.

## Install / build from source
The cloud path is pure Python. The local path needs the native extension, which
links `libkrun` from the sibling `smolvm` repo (three levels up).

```bash
python -m venv .venv && . .venv/bin/activate
pip install maturin
# Build + install the native extension (points at the repo's bundled libkrun):
LIBKRUN_BUNDLE=../../../lib maturin develop
```

To boot local microVMs the engine needs a code-signed boot helper carrying the
macOS `com.apple.security.hypervisor` entitlement (the Python process itself does
not). Point it at one (and the libkrun dir):

```bash
SMOLVM_BOOT_BINARY=../../../target/release/smolvm \
SMOLVM_LIB_DIR=../../../lib \
python your_script.py
```

On Linux the host needs `/dev/kvm`.

## Tests
```bash
python tests/test_unit.py        # error parsing + path encoding (no VM/network)
python tests/test_cloud_mock.py  # cloud transport vs a mock /v1 (no VM/network)
python tests/test_async_mock.py  # AsyncMachine vs a mock /v1 (concurrency, no VM/network)
# Local VM boot (needs the native build + the env above):
SMOLVM_BOOT_BINARY=… SMOLVM_LIB_DIR=… .venv/bin/python tests/test_local_e2e.py
```

## License
Apache-2.0
