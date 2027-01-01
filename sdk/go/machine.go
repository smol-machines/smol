package smol

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"io"
	"iter"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"time"
)

// Machine is an isolated microVM, local (embedded engine) or on Smol Cloud.
// The backend is picked by ConnectOptions; calling code is the same for both,
// and an operation a backend lacks returns ErrNotSupported.
//
// The local engine's calls block their goroutine until the engine answers;
// ctx is checked before each call, and Exec and ExecStream are killed when it
// ends.
type Machine struct {
	t transport
}

// Create creates and starts a machine, returning once it is ready for work.
// conn may be nil for the default target.
func Create(ctx context.Context, cfg MachineConfig, conn *ConnectOptions) (*Machine, error) {
	t, err := makeTransport(ctx, cfg, connOrZero(conn))
	if err != nil {
		return nil, err
	}
	return &Machine{t}, nil
}

// Connect attaches to an existing machine without creating one. Locally it
// re-opens a persisted machine by name, starting it if stopped. On the cloud
// it looks the machine up by id or name; it does not wait for readiness, so
// call WaitUntilReady before Exec. It does not start a stopped machine either,
// and a machine created through the REST API (POST /v1/machines) or the
// console is stopped until started: call Start, which waits for readiness.
func Connect(ctx context.Context, id string, conn *ConnectOptions) (*Machine, error) {
	t, err := connectTransport(ctx, id, connOrZero(conn))
	if err != nil {
		return nil, err
	}
	return &Machine{t}, nil
}

// List lists every machine the target knows about, including ones other
// processes made: locally the engine's shared database (the one `smol machine
// ls` reads), on the cloud the account's machines. Filter by Labels to find
// your own, then Connect to pick one up.
func List(ctx context.Context, conn *ConnectOptions, opts ListOptions) ([]MachineSummary, error) {
	return listMachines(ctx, connOrZero(conn), opts)
}

// RestoreCheckpoint restores a local .smolcheckpoint path or a durable cloud
// checkpoint id into a new machine named name, returning once it is ready.
// With a nil conn, a path that exists here (or looks like one) restores
// locally and anything else restores on the cloud; a local file restored on
// the cloud is uploaded first.
func RestoreCheckpoint(ctx context.Context, checkpoint, name string, conn *ConnectOptions, opts RestoreCheckpointOptions) (*Machine, error) {
	t, err := restoreCheckpointTransport(ctx, checkpoint, name, conn, opts)
	if err != nil {
		return nil, err
	}
	return &Machine{t}, nil
}

// UploadCheckpoint uploads a checkpoint file taken on this host to the cloud,
// so it can be restored there by the returned id. progress, if non-nil, is
// called as bytes are sent.
func UploadCheckpoint(ctx context.Context, path string, conn *ConnectOptions, progress func(sent, total int64)) (*CloudCheckpointInfo, error) {
	return uploadCheckpointCloud(ctx, path, connOrZero(conn), progress)
}

// ExportCheckpoint exports a local stored checkpoint directory as one
// portable file and returns its size in bytes.
func ExportCheckpoint(source, output string) (int64, error) {
	src, err := filepath.Abs(source)
	if err != nil {
		return 0, err
	}
	out, err := filepath.Abs(output)
	if err != nil {
		return 0, err
	}
	var n int64
	err = localCall(context.Background(), "export_checkpoint", map[string]any{"source": src, "output": out}, &n)
	return n, err
}

// PruneCheckpointStore removes objects no retained checkpoint in a local
// store references and returns the bytes freed.
func PruneCheckpointStore(store string) (int64, error) {
	dir, err := filepath.Abs(store)
	if err != nil {
		return 0, err
	}
	var n int64
	err = localCall(context.Background(), "prune_checkpoint_store", map[string]any{"store": dir}, &n)
	return n, err
}

// CheckLocal reports whether this host can run local machines, answered
// without booting one: a runtime exists for the platform, the engine loads
// (downloading its bundle on first use), and the engine's host checks pass
// (/dev/kvm on Linux, a locatable libkrun everywhere). Unavailable hosts get
// the code a failing local Create would return. Use it to choose between a
// local machine and another sandbox up front.
func CheckLocal() LocalAvailability { return localAvailability() }

// SetSeedDigestTTL lets new local machines start from an image already on this
// host without asking its registry, for ttl after the registry last resolved
// it. Without it every machine's first start asks, and fails if the registry
// cannot be reached. Within the window a moved tag or a revoked credential is
// not noticed. It applies to this process; 0 (the default) turns it off, and
// part of a second counts as a whole one. Set it before the start that first
// fetches the image, which is what records it.
func SetSeedDigestTTL(ttl time.Duration) error {
	if ttl < 0 {
		return invalidConfig("the seed digest TTL must not be negative, got " + ttl.String())
	}
	if err := loadNative(); err != nil {
		return err
	}
	_, err := call("set_seed_digest_ttl", struct {
		Seconds uint64 `json:"seconds"`
	}{uint64((ttl + time.Second - 1) / time.Second)})
	return err
}

func connOrZero(c *ConnectOptions) ConnectOptions {
	if c == nil {
		return ConnectOptions{}
	}
	return *c
}

// Name is the machine's name.
func (m *Machine) Name() string { return m.t.name() }

// ID is the cloud mach-… id, or the name locally.
func (m *Machine) ID() string { return m.t.machineID() }

// State is the lifecycle state. On the cloud, "started" means only that the
// VM process launched; use Ready or WaitUntilReady before doing work.
func (m *Machine) State(ctx context.Context) (string, error) { return m.t.state(ctx) }

// Ready reports whether the machine can do work: its agent is reachable and
// every published port accepts connections.
func (m *Machine) Ready(ctx context.Context) (bool, error) { return m.t.ready(ctx) }

// ReadyAt is when the machine first became ready; zero if not yet ready or
// on the local target, which keeps no timestamp.
func (m *Machine) ReadyAt(ctx context.Context) (time.Time, error) { return m.t.readyAt(ctx) }

// WaitUntilReady blocks until Ready, a failed or stopped state, the timeout
// (default 120s), or the end of ctx. Create already waits; this is for
// machines attached with Connect.
func (m *Machine) WaitUntilReady(ctx context.Context, opts WaitReadyOptions) error {
	return m.t.waitUntilReady(ctx, opts)
}

// Endpoint is how to reach a published guest port: localhost locally, the
// authenticated connect bridge on the cloud.
func (m *Machine) Endpoint(port int, path string) (PortEndpoint, error) {
	return m.t.endpoint(port, path)
}

// URL is the public ingress URL of the machine's first published port on the
// cloud; empty until it has one, and always empty locally.
func (m *Machine) URL(ctx context.Context) (string, error) { return m.t.url(ctx) }

// Exec runs a command directly in the machine. opts may be nil. Ending ctx
// kills the command and returns ctx's error.
func (m *Machine) Exec(ctx context.Context, command []string, opts *ExecOptions) (*ExecResult, error) {
	return m.t.exec(ctx, command, opts)
}

// Run pulls image if needed and runs a command in a container of it. Local only.
func (m *Machine) Run(ctx context.Context, image string, command []string, opts *ExecOptions) (*ExecResult, error) {
	return m.t.run(ctx, image, command, opts)
}

// ExecStream runs a command and yields its output as it arrives, ending with
// an exit event. Stopping the loop early, or ending ctx, kills the command.
//
//	for ev, err := range m.ExecStream(ctx, []string{"make"}, nil) {
//		if err != nil { return err }
//		if ev.Kind == smol.EventStdout { os.Stdout.Write(ev.Data) }
//	}
func (m *Machine) ExecStream(ctx context.Context, command []string, opts *ExecOptions) iter.Seq2[ExecEvent, error] {
	return m.t.execStream(ctx, command, opts)
}

// ReadFile reads a file from the machine.
func (m *Machine) ReadFile(ctx context.Context, path string) ([]byte, error) {
	return m.t.readFile(ctx, path)
}

// WriteFile writes a file into the machine. A zero mode keeps the default.
func (m *Machine) WriteFile(ctx context.Context, path string, data []byte, mode os.FileMode) error {
	return m.t.writeFile(ctx, path, data, mode)
}

// PullImage pulls an OCI image into the machine's storage. Local only.
func (m *Machine) PullImage(ctx context.Context, image string) (*ImageInfo, error) {
	return m.t.pullImage(ctx, image)
}

// ListImages lists cached OCI images. Local only.
func (m *Machine) ListImages(ctx context.Context) ([]ImageInfo, error) { return m.t.listImages(ctx) }

// Sync copies staged mounts back to their host directories without stopping.
func (m *Machine) Sync(ctx context.Context) error { return m.t.sync(ctx) }

// SetNetworkPolicy replaces this machine's outbound network policy. Locally the
// machine must be stopped, and one that resumes saved memory keeps its network
// backend, so a policy needing a different one is refused. On the cloud a
// running machine takes a new allow list at once; switching it to or from
// allow-all needs it stopped first, and deny-all is refused once it has run.
func (m *Machine) SetNetworkPolicy(ctx context.Context, policy NetworkPolicy) error {
	return m.t.setNetworkPolicy(ctx, policy)
}

// SetEnv replaces every environment variable the machine's commands start
// with. Commands started from now on get the new set; processes already
// running keep theirs. Locally the machine may be running or stopped.
func (m *Machine) SetEnv(ctx context.Context, env map[string]string) error {
	return m.t.setEnv(ctx, env)
}

// SetLabels changes this machine's labels: a value sets or replaces that key,
// a nil removes it, and keys not named are kept. Locally labels never reach
// the guest, so the machine's state does not matter.
func (m *Machine) SetLabels(ctx context.Context, labels map[string]*string) error {
	return m.t.setLabels(ctx, labels)
}

// Metrics reads the machine's live CPU, memory, disk and egress figures. Cloud
// only for now.
func (m *Machine) Metrics(ctx context.Context) (*MachineMetrics, error) { return m.t.metrics(ctx) }

// SetCredentials replaces this machine's credential bindings with exactly
// credentials, while it is created, stopped or running. A running machine
// takes the change at once: a new host is trusted and a removed binding stops
// being substituted, with no restart.
//
// Locally a binding's Value is held in this process's memory, and values
// already held for a binding that stays are kept; a machine that booted with
// no bindings takes them from its next start. On the cloud each Value is
// stored for your account first, and a binding without one uses the
// credential already stored.
func (m *Machine) SetCredentials(ctx context.Context, credentials []CredentialSpec) error {
	return m.t.setCredentials(ctx, credentials)
}

// UpdateCredentialValues hands this machine new values for its credential
// bindings, by binding name; its next request to a bound host carries them,
// with no restart. On the cloud a value belongs to your account's credential
// of that name, so every machine bound to it gets the new value.
func (m *Machine) UpdateCredentialValues(ctx context.Context, values map[string]string) error {
	return m.t.updateCredentialValues(ctx, values)
}

// Start boots a stopped machine with its disk state, not its previous RAM.
// interceptor rebinds intercepted egress for a local machine; nil reuses the
// previous binding.
func (m *Machine) Start(ctx context.Context, interceptor *EgressInterceptor) error {
	return m.t.start(ctx, interceptor)
}

// Stop stops the machine.
func (m *Machine) Stop(ctx context.Context) error { return m.t.stop(ctx) }

// Pause saves RAM and disk durably, then stops at that execution boundary.
func (m *Machine) Pause(ctx context.Context) error { return m.t.pause(ctx) }

// Resume resumes saved execution. A local machine that needs an egress
// interceptor is given the binding this handle has again: a pause never saves
// it.
func (m *Machine) Resume(ctx context.Context) error { return m.t.resume(ctx, nil) }

// ResumeWith resumes saved execution with a fresh interceptor binding for a
// local machine, for example after its token was rotated; nil reuses the
// previous binding, as Resume does.
func (m *Machine) ResumeWith(ctx context.Context, interceptor *EgressInterceptor) error {
	return m.t.resume(ctx, interceptor)
}

// Delete stops the machine and deletes its storage.
func (m *Machine) Delete(ctx context.Context) error { return m.t.delete(ctx) }

// DeleteWithUsage deletes the machine and returns its settled usage and cost;
// the control plane samples metering once more before teardown. Cloud only.
func (m *Machine) DeleteWithUsage(ctx context.Context) (*MachineUsageReport, error) {
	return m.t.deleteWithUsage(ctx)
}

// Usage is the machine's metered usage and cost, readable up to 30 days after
// delete. CPU and memory accrue through a periodic rollup, so a mid-life read
// is a lower bound. Cloud only.
func (m *Machine) Usage(ctx context.Context) (*MachineUsageReport, error) { return m.t.usage(ctx) }

// Share mints an anonymous link to the machine's published app, replacing any
// previous one. Treat the URL as a credential. Cloud only.
func (m *Machine) Share(ctx context.Context) (*ShareLink, error) { return m.t.share(ctx) }

// Unshare revokes the machine's share link. Cloud only.
func (m *Machine) Unshare(ctx context.Context) error { return m.t.unshare(ctx) }

// Ports lists the machine's published ports, whether or not it runs. On the
// cloud each host port is the node's, and a port not placed yet reports Host 0.
func (m *Machine) Ports(ctx context.Context) ([]PublishedPort, error) { return m.t.ports(ctx) }

// Publish publishes a guest port on the host, on a running machine too,
// without a restart, and returns the mapping now in effect. Host 0 picks a
// free host port. A running machine takes a TCP port now; a UDP port, or a
// machine not on virtio-net networking, needs it stopped. On the cloud the
// machine's node picks the host port (Host is ignored) and ports are TCP;
// reach the port with Endpoint or the machine's URL.
func (m *Machine) Publish(ctx context.Context, opts PublishOptions) (PublishedPort, error) {
	protocol := protocolOrTCP(opts.Protocol)
	host := opts.Host
	if host == 0 {
		free, err := freeHostPort(protocol)
		if err != nil {
			return PublishedPort{}, err
		}
		host = free
	}
	current, err := m.t.ports(ctx)
	if err != nil {
		return PublishedPort{}, err
	}
	mapping := PublishedPort{Host: host, Guest: opts.Guest, Protocol: protocol}
	next := make([]PublishedPort, 0, len(current)+1)
	for _, p := range current {
		if !(p.Host == host && protocolOrTCP(p.Protocol) == protocol) {
			next = append(next, p)
		}
	}
	if err := m.t.setPorts(ctx, append(next, mapping)); err != nil {
		return PublishedPort{}, err
	}
	// Report what took effect: on the cloud the node chose the host port.
	now, err := m.t.ports(ctx)
	if err != nil {
		return PublishedPort{}, err
	}
	same := func(p PublishedPort) bool { return p.Guest == opts.Guest && protocolOrTCP(p.Protocol) == protocol }
	for _, p := range now {
		if same(p) && p.Host == host {
			return p, nil
		}
	}
	for _, p := range now {
		if same(p) {
			return p, nil
		}
	}
	return mapping, nil
}

// Unpublish stops publishing the ports opts matches: by Guest port (every host
// port forwarding to it), by Host port, or both. Connections already open
// carry on.
func (m *Machine) Unpublish(ctx context.Context, opts UnpublishOptions) error {
	if opts.Guest == 0 && opts.Host == 0 {
		return invalidConfig("Unpublish needs a guest or a host port.")
	}
	protocol := protocolOrTCP(opts.Protocol)
	current, err := m.t.ports(ctx)
	if err != nil {
		return err
	}
	next := make([]PublishedPort, 0, len(current))
	for _, p := range current {
		keep := protocolOrTCP(p.Protocol) != protocol ||
			(opts.Guest != 0 && p.Guest != opts.Guest) ||
			(opts.Host != 0 && p.Host != opts.Host)
		if keep {
			next = append(next, p)
		}
	}
	if len(next) == len(current) {
		return nil
	}
	return m.t.setPorts(ctx, next)
}

// PortLinks returns a URL for each published port that reaches it with no
// login, keyed by guest port: for a client that cannot send an API key, such
// as a sandbox framework calling its tunnel URLs. Anyone holding a link
// reaches the port, so treat it as a credential. The machine keeps one token,
// so calling again returns the same links; a port published later appears on
// the next call. Cloud only.
func (m *Machine) PortLinks(ctx context.Context) (map[int]string, error) { return m.t.portLinks(ctx) }

// RevokePortLinks revokes the machine's port links: every link stops working
// at once, and the next PortLinks issues new ones. Cloud only.
func (m *Machine) RevokePortLinks(ctx context.Context) error { return m.t.revokePortLinks(ctx) }

// ReadFileStream reads a file from the machine in chunks, so a large file
// never has to fit in memory. Locally the file arrives as one chunk.
func (m *Machine) ReadFileStream(ctx context.Context, path string) iter.Seq2[[]byte, error] {
	return m.t.readFileStream(ctx, path)
}

// Fetch sends an HTTP GET to the machine's guest port, with the headers that
// target needs. Use NewRequest for any other method or a body.
func (m *Machine) Fetch(ctx context.Context, port int, path string) (*http.Response, error) {
	req, err := m.NewRequest(ctx, http.MethodGet, port, path, nil)
	if err != nil {
		return nil, err
	}
	return http.DefaultClient.Do(req)
}

// NewRequest builds an HTTP request to the machine's guest port, carrying the
// headers that target needs (the bearer token on the cloud). Send it with any
// http.Client.
func (m *Machine) NewRequest(ctx context.Context, method string, port int, path string, body io.Reader) (*http.Request, error) {
	e, err := m.t.endpoint(port, path)
	if err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, method, e.HTTPURL, body)
	if err != nil {
		return nil, invalidConfig("build request: " + err.Error())
	}
	for k, v := range e.Headers {
		req.Header.Set(k, v)
	}
	return req, nil
}

// Pack packs this stopped machine into a .smolmachine at path: its disks and
// configuration in one artifact that stays on this host. Create machines from
// it with MachineConfig.Image set to the path. Returns the artifact's path.
// Local only.
func (m *Machine) Pack(ctx context.Context, path string) (string, error) { return m.t.pack(ctx, path) }

// Info returns the control plane's full record for the machine. Cloud only.
func (m *Machine) Info(ctx context.Context) (map[string]any, error) { return m.t.describe(ctx) }

// Logs returns the last tail lines of the machine's workload log (100 when
// tail is zero): the stdout and stderr its workload wrote, kept across
// restarts. On the local target the log is readable while the machine is
// stopped; use LogsFollow to stream it as it grows.
func (m *Machine) Logs(ctx context.Context, tail int) (string, error) {
	if tail <= 0 {
		tail = 100
	}
	return m.t.logs(ctx, tail)
}

// LogsFollow streams the machine's workload log as the workload writes it,
// after first yielding its last tail lines (100 when tail is zero; a
// negative tail yields the whole log first). Each yielded chunk is raw log
// bytes. It keeps waiting for more, also while the machine is stopped, until
// the loop is left or ctx ends, which it yields as an error. The log rotates
// at 10 MiB, so output rotated away before it was read is skipped. Local only.
func (m *Machine) LogsFollow(ctx context.Context, tail int) iter.Seq2[[]byte, error] {
	if tail == 0 {
		tail = 100
	}
	return m.t.logsStream(ctx, tail)
}

// ConsoleLog returns the machine's guest console log: the boot process's
// own output, what a failed start prints. Locally the log holds the current
// boot's output and appears once the machine has started; tail limits it to
// the last lines (the whole capped log when zero). Local only.
func (m *Machine) ConsoleLog(ctx context.Context, tail int) (string, error) {
	return m.t.consoleLog(ctx, tail)
}

// ExecInteractive starts an interactive session: a command that stays open
// while the program writes its stdin, resizes its terminal and reads its
// output as events — a shell, a REPL, a test driver. It returns once the
// command is running, so a command the machine cannot start fails here.
//
// Drain Events from one goroutine while another pumps WriteStdin; see
// ExecSession for the concurrency and backpressure rules. Always Close the
// session when done. ctx is checked before the start only: cancelling it later
// does not end the session. Local only.
func (m *Machine) ExecInteractive(ctx context.Context, command []string, opts *InteractiveOptions) (*ExecSession, error) {
	if len(command) == 0 {
		return nil, invalidConfig("ExecInteractive needs a command.")
	}
	s, err := m.t.execInteractive(ctx, command, opts)
	if err != nil {
		return nil, err
	}
	return &ExecSession{s}, nil
}

// ExportArtifact exports the stopped machine as a stored artifact and returns
// its record. Cloud only.
func (m *Machine) ExportArtifact(ctx context.Context) (map[string]any, error) {
	return m.t.exportArtifact(ctx)
}

// PublishCacheDisk publishes this machine's cache disk, the version it started
// from plus everything it wrote, as the cache disk's next version. Stop the
// machine first: a running machine is still writing it. Cloud only.
func (m *Machine) PublishCacheDisk(ctx context.Context) (*PublishedCacheDisk, error) {
	return m.t.publishCacheDisk(ctx)
}

func protocolOrTCP(protocol string) string {
	if protocol == "" {
		return "tcp"
	}
	return protocol
}

// freeHostPort asks the OS for a free loopback port of the given protocol.
func freeHostPort(protocol string) (int, error) {
	if protocol == "udp" {
		c, err := net.ListenPacket("udp", "127.0.0.1:0")
		if err != nil {
			return 0, err
		}
		defer c.Close()
		return c.LocalAddr().(*net.UDPAddr).Port, nil
	}
	l, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	defer l.Close()
	return l.Addr().(*net.TCPAddr).Port, nil
}

// Checkpoint captures this running branchable machine. Locally output is the
// .smolcheckpoint path to write (or, with opts.Store, a self-contained
// directory); on the cloud output is ignored and the artifact is stored durably.
func (m *Machine) Checkpoint(ctx context.Context, output string, opts CheckpointOptions) (*PortableCheckpointInfo, error) {
	return m.t.checkpoint(ctx, output, opts)
}

// Checkpoints lists durable checkpoints captured from this machine. Cloud only.
func (m *Machine) Checkpoints(ctx context.Context) ([]PortableCheckpointInfo, error) {
	return m.t.checkpoints(ctx)
}

// Resize grows this running machine without rebooting it. Sizes are totals;
// every target is checked before anything changes, then RAM, CPUs and disks
// are applied in that order. Local only.
func (m *Machine) Resize(ctx context.Context, opts ResizeOptions) (*MachineResources, error) {
	return m.t.resize(ctx, opts)
}

// Branch makes an independent child of this running branchable source. The
// child inherits warm RAM and disk through copy-on-write, and the source stays
// available for more branches. Create the source with Branchable.
func (m *Machine) Branch(ctx context.Context, name string, opts BranchOptions) (*Machine, error) {
	t, err := m.t.fork(ctx, name, opts)
	if err != nil {
		return nil, err
	}
	return &Machine{t}, nil
}

// BranchBatch branches this source into many children in one call, returned
// in request order. On the cloud the batch is transactional.
func (m *Machine) BranchBatch(ctx context.Context, opts BranchBatchOptions) ([]*Machine, error) {
	ts, err := m.t.forkBatch(ctx, opts)
	if err != nil {
		return nil, err
	}
	out := make([]*Machine, len(ts))
	for i, t := range ts {
		out[i] = &Machine{t}
	}
	return out, nil
}

// Assign leases one provisioned branch of this branchable golden for an RL
// episode, returned only once fully installed. Idempotent on opts.LeaseID.
// Always Complete the episode so its branch is reclaimed. Cloud only.
func (m *Machine) Assign(ctx context.Context, opts AssignOptions) (*Episode, error) {
	t, leaseID, ownerToken, err := m.t.assign(ctx, opts)
	if err != nil {
		return nil, err
	}
	return &Episode{Machine: &Machine{t}, LeaseID: leaseID, ownerToken: ownerToken, lease: m.t}, nil
}

// RewardBranch scores this machine's state without changing it: it branches
// a throwaway child, runs command in it, and deletes the child whatever
// happens. name may be empty for a generated one. The machine must be
// branchable.
func (m *Machine) RewardBranch(ctx context.Context, command []string, opts *ExecOptions, name string) (*ExecResult, error) {
	if name == "" {
		var b [4]byte
		_, _ = rand.Read(b[:])
		name = m.Name() + "-rf-" + hex.EncodeToString(b[:])
	}
	child, err := m.Branch(ctx, name, BranchOptions{})
	if err != nil {
		return nil, err
	}
	defer child.Delete(context.WithoutCancel(ctx))
	return child.Exec(ctx, command, opts)
}

// Episode is a leased RL episode: a provisioned branch plus its lease, made
// by Machine.Assign. Cloud only.
type Episode struct {
	// Machine is the episode's provisioned branch.
	Machine    *Machine
	LeaseID    string
	ownerToken string
	lease      transport
	completed  bool
}

// Exec runs a command in the episode's machine.
func (e *Episode) Exec(ctx context.Context, command []string, opts *ExecOptions) (*ExecResult, error) {
	return e.Machine.Exec(ctx, command, opts)
}

// Heartbeat keeps the lease alive. Call it within the heartbeat cadence the
// episode was assigned with, or it is reclaimed.
func (e *Episode) Heartbeat(ctx context.Context) error {
	return e.lease.heartbeatLease(ctx, e.LeaseID, e.ownerToken)
}

// Complete finishes the episode with a termination reason (done,
// agent_failed, infra_failed, cancelled) and tears its branch down. score and
// result are optional. A second call is a no-op.
func (e *Episode) Complete(ctx context.Context, reason string, score *float64, result any) error {
	if e.completed {
		return nil
	}
	if reason == "" {
		reason = "done"
	}
	if err := e.lease.completeLease(ctx, e.LeaseID, e.ownerToken, reason, score, result); err != nil {
		return err
	}
	e.completed = true
	return nil
}

// Status is the lease's current status and, once completed, its outcome.
func (e *Episode) Status(ctx context.Context) (map[string]any, error) {
	return e.lease.getLease(ctx, e.LeaseID)
}
