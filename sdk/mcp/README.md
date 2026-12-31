# smolmachines-mcp

An MCP server that gives any agent its own branchable microVM. The agent
assembles the environment itself: it creates a machine from an image with your
project copied in, runs commands there, **branches before a risky step** and
keeps or discards the result, and saves checkpoints it can come back to.

Machines are real Linux VMs with their own kernel, booted by the engine bundled
in the `smolmachines` SDK. No daemon, no account. Set `SMOL_CLOUD_TOKEN` and the
same tools run on smol cloud.

## Add it to your agent

```bash
# Claude Code
claude mcp add smol -- npx -y smolmachines-mcp

# Codex CLI (~/.codex/config.toml)
[mcp_servers.smol]
command = "npx"
args = ["-y", "smolmachines-mcp"]

# OpenCode (opencode.json)
{ "mcp": { "smol": { "type": "local", "command": ["npx", "-y", "smolmachines-mcp"], "enabled": true } } }

# Gemini CLI (~/.gemini/settings.json), Cursor (.cursor/mcp.json), and most others
{ "mcpServers": { "smol": { "command": "npx", "args": ["-y", "smolmachines-mcp"] } } }
```

Requires Node 18+ and a host the engine supports: macOS on Apple Silicon, or
Linux with `/dev/kvm`. With `SMOL_CLOUD_TOKEN` set (or `SMOL_TARGET=cloud`),
no local virtualization is needed.

## Tools

| Tool | What it does |
|---|---|
| `smol_create` | Boot a machine from an image; optionally copy a host directory in as `/workspace`. Network on by default, `allowHosts` to restrict egress, `networkBackend` to choose `tsi` or `virtio-net`. |
| `smol_exec` | Run a shell command; returns exit code, stdout, stderr. |
| `smol_branch` | Fork a running machine into an independent child from the exact same state, in about a tenth of a second. The child is branchable too. |
| `smol_delete` | Delete a machine, or discard a branch. |
| `smol_checkpoint` | Save a machine's full state to a checkpoint; the machine keeps running. |
| `smol_restore` | Start a new machine from a checkpoint: a rewind. |
| `smol_read_file`, `smol_write_file` | Move text in and out of a machine. |
| `smol_export` | Copy a directory from a machine to the host, for results you decided to keep. |
| `smol_list` | List machines and their states. |
| `smol_set_network` | Change what an existing machine may reach outbound: `allow-all`, `deny-all`, or an allow list of hosts and CIDRs. |
| `smol_publish_port`, `smol_unpublish_port` | Expose or stop exposing a guest TCP port of an existing machine, without restarting it. |
| `smol_credentials` | Attach or detach credentials the server offers, by name, on a running machine. |

## The flow an agent follows

1. `smol_create` with `workspace: "/path/to/project"`. The project is copied
   in; the host copy is never touched by the machine.
2. `smol_exec` to build, test, run.
3. Before a risky change, `smol_branch`. Continue in the child. If it worked,
   keep working there or `smol_export` the results to the host; if not,
   `smol_delete` the child and the source is exactly as it was.
4. `smol_checkpoint` at a point worth returning to; `smol_restore` brings it
   back as a fresh, branchable machine.

Branches and checkpoints cost only what changed, at any depth, so an agent can
afford to try several approaches and keep one.

## Serve it over HTTP

When the agent does not run where the machines do, a second bin serves the
same tools over Streamable HTTP. The usual shape is the server inside a smol
machine and the agent outside it: publish port 8080 when you create the
machine, set `SMOL_CLOUD_TOKEN` in it so the server's machines run on smol
cloud, start the server there on `0.0.0.0`, and point the agent at the
machine's ingress URL with `/mcp` on the end.

```bash
SMOL_MCP_AUTH_TOKEN=$(openssl rand -hex 32) \
  npx -y -p smolmachines-mcp smolmachines-mcp-http --host 0.0.0.0
```

| Flag | Default |
|---|---|
| `--host` | `127.0.0.1` |
| `--port` | `8080`, what a smol machine publishes by default |
| `--path` | `/mcp`; any other path is a 404 |

- **It will not start without `SMOL_MCP_AUTH_TOKEN`**, and every request must
  carry it. The tools run commands, so an open listener is a remote shell.
- Send the token as `authorization: Bearer <token>` or in `x-smol-mcp-token`.
  Behind the cloud ingress use the second: the ingress spends `authorization`
  on your account key and passes it to the machine unchanged.
- It binds `127.0.0.1` unless you pass `--host`, so exposing it is a choice.
- Replies are plain JSON, not SSE: no tool streams, and the reply may cross a
  proxy whose buffering is not yours.
- Each session runs its own server. Ending it (the client's HTTP DELETE)
  deletes the machines it created with `persistent: false`, as closing a stdio
  server does. On the cloud target those machines are also created with a
  one hour TTL, so they go away even if the server is killed.

## Environment

| Variable | Effect |
|---|---|
| `SMOL_TARGET` | `local` (default) or `cloud`. |
| `SMOL_CLOUD_TOKEN` | Cloud API key; selects the cloud target when `SMOL_TARGET` is unset. |
| `SMOL_MCP_AUTH_TOKEN` | Token every HTTP request must carry; required by `smolmachines-mcp-http`. |
| `SMOL_MCP_CREDENTIALS` | Credentials the agent may attach, as a JSON array of `{"name", "envVar", "hosts"}`. |
| `SMOL_MCP_FOLDERS` | Host folders the agent may copy in and export to, separated by `:` (`;` on Windows). |
| `SMOL_MCP_TOOLS` | The only tools to offer, separated by commas, e.g. `smol_create,smol_exec`. All by default. |

## What the agent can reach on your computer

An agent reads files and web pages that other people wrote, and those can try to
steer it. So the person running the server sets the limits, not the agent:

- **Folders.** `smol_create` copies in, and `smol_export` writes to, only the
  project the server was started in and the ones your client has open. Name
  others in `SMOL_MCP_FOLDERS`. A server started in `/` or your home folder, as
  desktop apps do, allows no folder until you name one. Folders of keys inside a
  project (`.ssh`, `.aws`, `.gnupg`, `.kube`, `.azure`) are never copied; files
  such as `.env` are, so list those in `exclude` if a machine should not have them.
- **What a machine says.** File contents and command output are marked as
  untrusted data. That lowers the chance that a model follows an instruction
  hidden in them; it does not remove it. Use a client that asks you before it
  calls a tool that changes something, or offer fewer tools with `SMOL_MCP_TOOLS`.
- **Network.** It is on by default. Pass `allowHosts` when a machine holds code
  or data that must not leave it.

## Credentials

You decide which secrets an agent can use and where each may be sent; the
agent only attaches them by name. Neither the value nor the choice of hosts
passes through the model, so a prompt cannot redirect a token elsewhere:

```json
"env": {
  "SMOL_MCP_CREDENTIALS": "[{\"name\":\"github\",\"envVar\":\"GITHUB_TOKEN\",\"hosts\":[\"api.github.com\"]}]",
  "GITHUB_TOKEN": "ghp_..."
}
```

The machine sees `GITHUB_TOKEN` set to a placeholder. The real value is added
only to HTTPS requests to `api.github.com`. Locally each value is read from
the server's own `envVar`; on the cloud the credential stored for your account
under `name` is used. Pass `credentials: ["github"]` to `smol_create`, or call
`smol_credentials` to change a running machine's set.

## Develop

```bash
cd sdk/mcp
npm install
npm run test:e2e     # builds, then drives the server over stdio against the local engine
npm run test:http    # the same for the HTTP bin
npm run test:folders # which host folders the tools may use; needs no engine
```
