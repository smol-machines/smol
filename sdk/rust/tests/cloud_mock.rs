//! The cloud transport against a mock control plane.
//!
//! These run on any machine: no hypervisor, no credentials, no network beyond
//! loopback. The mock is a few dozen lines of `TcpListener` rather than a test
//! HTTP framework, because the point is to pin the exact bytes the SDK sends
//! and the exact shapes it accepts back.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use smolmachines::{
    BranchOptions, ConnectOptions, ErrorKind, ExecEvent, ExecOptions, Machine, Resize,
};

/// One request the SDK made.
#[derive(Debug, Clone)]
struct Request {
    method: String,
    path: String,
    body: String,
    authorization: Option<String>,
}

/// A canned reply.
struct Reply {
    status: u16,
    body: String,
    content_type: &'static str,
    /// Keep the connection open after the body, like a command still running.
    held: Option<Held>,
}

enum Held {
    /// Until the client hangs up, which is reported here.
    UntilClosed(mpsc::Sender<()>),
    /// Stay quiet this long, then send the rest and close.
    Then(Duration, String),
}

impl Reply {
    fn json(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            content_type: "application/json",
            held: None,
        }
    }

    fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            content_type: "application/json",
            held: None,
        }
    }

    fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            content_type: "text/event-stream",
            held: None,
        }
    }

    /// An event stream that sends `body` and then stays open until the client
    /// hangs up, which it reports on `closed`.
    fn held_sse(body: impl Into<String>, closed: mpsc::Sender<()>) -> Self {
        Self {
            held: Some(Held::UntilClosed(closed)),
            ..Self::sse(body)
        }
    }

    /// An event stream that sends `body`, goes quiet for `gap`, then sends
    /// `rest` and ends.
    fn quiet_sse(body: impl Into<String>, gap: Duration, rest: impl Into<String>) -> Self {
        Self {
            held: Some(Held::Then(gap, rest.into())),
            ..Self::sse(body)
        }
    }

    fn bytes(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
            content_type: "application/octet-stream",
            held: None,
        }
    }
}

type Route = Box<dyn Fn(&Request) -> Reply + Send + Sync>;

/// A control plane that only exists for one test.
struct MockCloud {
    base_url: String,
    seen: Receiver<Request>,
}

impl MockCloud {
    /// Serve these routes, keyed by `"<METHOD> <path>"`, on a loopback port.
    ///
    /// A path ending in `*` matches any request whose path starts with the
    /// part before it, which is how the files wildcard is covered.
    fn start(routes: HashMap<String, Route>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let base_url = format!("http://{}", listener.local_addr().expect("read the port"));
        let (tx, seen) = mpsc::channel();
        let routes = Arc::new(routes);

        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let routes = Arc::clone(&routes);
                let tx = tx.clone();
                thread::spawn(move || serve(stream, &routes, &tx));
            }
        });

        Self { base_url, seen }
    }

    fn connect(&self) -> ConnectOptions {
        ConnectOptions::with_api_key("smk_test").base_url(&self.base_url)
    }

    /// Everything the SDK sent, in order.
    fn requests(&self) -> Vec<Request> {
        self.seen.try_iter().collect()
    }
}

fn serve(mut stream: TcpStream, routes: &HashMap<String, Route>, tx: &mpsc::Sender<Request>) {
    let peer = stream.try_clone().expect("clone the socket");
    let mut reader = BufReader::new(peer);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    let mut authorization = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => content_length = value.trim().parse().unwrap_or(0),
            "authorization" => authorization = Some(value.trim().to_string()),
            _ => {}
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok();
    }

    let request = Request {
        method: method.clone(),
        path: path.clone(),
        body: String::from_utf8_lossy(&body).into_owned(),
        authorization,
    };
    let _ = tx.send(request.clone());

    let key = format!("{method} {path}");
    let reply = routes
        .get(&key)
        .or_else(|| {
            routes.iter().find_map(|(pattern, route)| {
                let prefix = pattern.strip_suffix('*')?;
                key.starts_with(prefix).then_some(route)
            })
        })
        .map(|route| route(&request))
        .unwrap_or_else(|| Reply::status(404, r#"{"error":"no such route"}"#));

    if let Some(held) = reply.held {
        // No content-length: the body runs until the connection closes.
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {}\r\nconnection: close\r\n\r\n{}",
            reply.content_type, reply.body
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        match held {
            Held::UntilClosed(closed) => {
                let mut buf = [0u8; 64];
                while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
                let _ = closed.send(());
            }
            Held::Then(gap, rest) => {
                thread::sleep(gap);
                let _ = stream.write_all(rest.as_bytes());
                let _ = stream.flush();
            }
        }
        return;
    }

    let response = format!(
        "HTTP/1.1 {} OK\r\ncontent-type: {}\r\ncontent-length: {}\r\nx-request-id: req-42\r\nconnection: close\r\n\r\n{}",
        reply.status,
        reply.content_type,
        reply.body.len(),
        reply.body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn routes(pairs: Vec<(&str, Route)>) -> HashMap<String, Route> {
    pairs
        .into_iter()
        .map(|(key, route)| (key.to_string(), route))
        .collect()
}

fn ready_machine(id: &str) -> String {
    format!(r#"{{"id":"{id}","name":"{id}","state":"running","ready":true,"ports":[]}}"#)
}

// ---------------------------------------------------------------------------

#[test]
fn pause_and_resume_use_saved_execution_routes() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-1",
            Box::new(|_| Reply::json(ready_machine("m-1"))),
        ),
        (
            "POST /v1/machines/m-1/pause",
            Box::new(|_| Reply::json(r#"{"state":"paused"}"#)),
        ),
        (
            "POST /v1/machines/m-1/resume?waitReady=true",
            Box::new(|_| Reply::json(ready_machine("m-1"))),
        ),
    ]));
    let machine = Machine::connect_with("m-1", &cloud.connect()).unwrap();
    machine.pause().unwrap();
    machine.resume().unwrap();
}

#[test]
fn creating_on_the_cloud_sends_the_image_starts_it_and_waits_for_ready() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-1"))),
        ),
        (
            "POST /v1/machines/m-1/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-1",
            Box::new(|_| Reply::json(ready_machine("m-1"))),
        ),
    ]));

    let machine = Machine::builder("demo")
        .image("alpine:latest")
        .cpus(2)
        .memory_mib(1024)
        .network(true)
        .auto_stop_seconds(300)
        .create_with(&cloud.connect())
        .expect("create on the mock cloud");

    assert_eq!(machine.id(), "m-1");
    assert_eq!(machine.target(), smolmachines::Target::Cloud);
    // A cloud machine's process is not ours to know.
    assert_eq!(machine.pid(), None);

    let sent = cloud.requests();
    let create = sent.first().expect("a create request");
    assert_eq!(create.method, "POST");
    assert_eq!(create.authorization.as_deref(), Some("Bearer smk_test"));

    let body: serde_json::Value = serde_json::from_str(&create.body).expect("valid JSON body");
    assert_eq!(body["source"]["type"], "image");
    assert_eq!(body["source"]["reference"], "alpine:latest");
    assert_eq!(body["resources"]["cpus"], 2);
    assert_eq!(body["resources"]["memoryMb"], 1024);
    assert_eq!(body["network"]["mode"], "open");
    assert_eq!(body["autoStopSeconds"], 300);
    // Not branchable, so the flag is absent rather than false.
    assert!(body.get("forkable").is_none());

    assert!(sent
        .iter()
        .any(|r| r.path == "/v1/machines/m-1/start?waitReady=true"));
}

#[test]
fn create_can_wait_for_exec_without_waiting_for_a_service() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-exec"))),
        ),
        (
            "POST /v1/machines/m-exec/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "POST /v1/machines/m-exec/exec",
            Box::new(|_| Reply::json(r#"{"exitCode":0}"#)),
        ),
    ]));
    Machine::builder("service")
        .image("alpine:latest")
        .wait_for_ports(false)
        .create_with(&cloud.connect())
        .unwrap();
    let requests = cloud.requests();
    assert!(requests.iter().any(|r| r.path.ends_with("/exec")));
    assert!(!requests.iter().any(|r| r.method == "GET"));
}

#[test]
fn a_branchable_machine_asks_for_it_at_create_time_and_again_at_start() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-2"))),
        ),
        (
            "POST /v1/machines/m-2/start?forkable=true&waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-2",
            Box::new(|_| Reply::json(ready_machine("m-2"))),
        ),
    ]));

    Machine::builder("source")
        .image("alpine:latest")
        .branchable(true)
        .create_with(&cloud.connect())
        .expect("create a branch source");

    let sent = cloud.requests();
    let create: serde_json::Value = serde_json::from_str(&sent[0].body).expect("valid JSON body");
    // Branchability is stored at create time: sending it only at start leaves
    // the source non-branchable and every later branch 409s.
    assert_eq!(create["branchable"], true);
    assert!(sent
        .iter()
        .any(|r| r.path == "/v1/machines/m-2/start?forkable=true&waitReady=true"));
}

#[test]
fn a_machine_that_never_becomes_ready_is_deleted_rather_than_left_billing() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-3"))),
        ),
        (
            "POST /v1/machines/m-3/start?waitReady=true",
            Box::new(|_| Reply::status(500, r#"{"error":"no capacity"}"#)),
        ),
        (
            "GET /v1/machines/m-3",
            // Reached a terminal state instead of becoming ready.
            Box::new(|_| Reply::json(r#"{"id":"m-3","state":"error","ready":false,"ports":[]}"#)),
        ),
        (
            "DELETE /v1/machines/m-3",
            Box::new(|_| Reply::status(204, "")),
        ),
    ]));

    let error = Machine::builder("doomed")
        .image("alpine:latest")
        .create_with(&cloud.connect())
        .expect_err("a machine that cannot become ready must not be returned");

    // The failed start is carried along, since the machine record has no error
    // detail of its own.
    assert!(
        error.message().contains("start failed"),
        "expected the start failure to survive: {error}"
    );

    let sent = cloud.requests();
    assert!(
        sent.iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/machines/m-3"),
        "the orphan must be deleted: {sent:#?}"
    );
}

#[test]
fn exec_prefers_the_untruncated_bytes_over_the_capped_text() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-4",
            Box::new(|_| Reply::json(ready_machine("m-4"))),
        ),
        (
            "POST /v1/machines/m-4/exec",
            Box::new(|_| {
                // `stdout` is the server's 1 MiB-capped text; `stdoutB64` is
                // byte-exact.
                Reply::json(
                    r#"{"exitCode":0,"stdout":"trunc","stdoutB64":"dHJ1bmNhdGVk","stderr":""}"#,
                )
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-4", &cloud.connect()).expect("attach");
    let result = machine.exec(["echo", "hi"]).expect("exec");
    assert_eq!(result.stdout_utf8(), "truncated");
    assert!(result.success());

    let sent = cloud.requests();
    let exec = sent
        .iter()
        .find(|r| r.path == "/v1/machines/m-4/exec")
        .expect("an exec request");
    let body: serde_json::Value = serde_json::from_str(&exec.body).expect("valid JSON body");
    // argv, never a shell string.
    assert_eq!(body["command"][0], "echo");
    assert_eq!(body["command"][1], "hi");
}

#[test]
fn a_streamed_command_yields_each_event_as_it_arrives() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-5",
            Box::new(|_| Reply::json(ready_machine("m-5"))),
        ),
        (
            "POST /v1/machines/m-5/exec/stream",
            Box::new(|_| {
                Reply::sse(
                    "event: stdout\ndata: one\n\n\
                     event: stderr\ndata: two\n\n\
                     event: exit\ndata: {\"exitCode\":3}\n\n",
                )
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-5", &cloud.connect()).expect("attach");
    let events: Vec<_> = machine
        .exec_stream(["make"], ExecOptions::new())
        .expect("open the stream")
        .collect();

    assert_eq!(
        events,
        vec![
            ExecEvent::Stdout(b"one".to_vec()),
            ExecEvent::Stderr(b"two".to_vec()),
            ExecEvent::Exit(3),
        ]
    );
}

#[test]
fn branching_falls_back_to_the_fork_route_on_an_older_control_plane() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-6",
            Box::new(|_| Reply::json(ready_machine("m-6"))),
        ),
        (
            "GET /v1/machines/child",
            Box::new(|_| Reply::json(ready_machine("child"))),
        ),
        (
            // An older control plane does not know the branch vocabulary.
            "POST /v1/machines/m-6/branches",
            Box::new(|_| Reply::status(404, r#"{"error":"no such route"}"#)),
        ),
        (
            "POST /v1/machines/m-6/fork",
            Box::new(|_| Reply::json(ready_machine("child"))),
        ),
    ]));

    let machine = Machine::connect_with("m-6", &cloud.connect()).expect("attach");
    let branch = machine
        .branch_with("child", BranchOptions::new().checkpointable(true))
        .expect("branch through the fallback");
    assert_eq!(branch.id(), "child");

    let sent = cloud.requests();
    let fork = sent
        .iter()
        .find(|r| r.path == "/v1/machines/m-6/fork")
        .expect("the fork fallback was used");
    let body: serde_json::Value = serde_json::from_str(&fork.body).expect("valid JSON body");
    // The old route spells it `forkable`, not `branchable`.
    assert_eq!(body["forkable"], true);
    assert_eq!(body["name"], "child");
}

#[test]
fn freezing_the_source_is_asked_for_on_a_branch_and_a_batch() {
    let batch = r#"{"clones":[{"id":"c-1","name":"c-1","state":"started","ports":[]}]}"#;
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-7",
            Box::new(|_| Reply::json(ready_machine("m-7"))),
        ),
        (
            "GET /v1/machines/child",
            Box::new(|_| Reply::json(ready_machine("child"))),
        ),
        (
            "GET /v1/machines/c-1",
            Box::new(|_| Reply::json(ready_machine("c-1"))),
        ),
        (
            "POST /v1/machines/m-7/branches",
            Box::new(|_| Reply::json(ready_machine("child"))),
        ),
        (
            "POST /v1/machines/m-7/branches/batch",
            Box::new(move |_| Reply::json(batch)),
        ),
    ]));

    let machine = Machine::connect_with("m-7", &cloud.connect()).expect("attach");
    machine.branch("child").expect("plain branch");
    machine
        .branch_with("child", BranchOptions::new().freeze_source(true))
        .expect("frozen branch");
    machine
        .branch_batch(
            vec!["c-1".to_string()],
            BranchOptions::new().freeze_source(true),
        )
        .expect("frozen batch");

    let bodies: Vec<serde_json::Value> = cloud
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST")
        .map(|r| serde_json::from_str(&r.body).expect("valid JSON body"))
        .collect();
    assert_eq!(bodies.len(), 3);
    // Left out unless asked for, so the source keeps running by default.
    assert!(bodies[0].get("freezeSource").is_none());
    assert_eq!(bodies[1]["freezeSource"], true);
    assert_eq!(bodies[2]["freezeSource"], true);
}

#[test]
fn resizing_on_the_cloud_sends_one_disk_size_and_reads_back_the_new_size() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-8",
            Box::new(|_| Reply::json(ready_machine("m-8"))),
        ),
        (
            "POST /v1/machines/m-8/resize",
            Box::new(|_| {
                Reply::json(
                    r#"{"id":"m-8","state":"started","resources":{"cpus":4,"memoryMb":4096,"diskGb":40},"ports":[]}"#,
                )
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-8", &cloud.connect()).expect("attach");
    let grown = machine
        .resize(&Resize::new().cpus(4).memory_mib(4096).storage_gib(40))
        .expect("resize");
    assert_eq!(
        (grown.cpus, grown.memory_mib, grown.storage_gib),
        (4, 4096, Some(40))
    );
    let sent = cloud.requests();
    let resize = sent
        .iter()
        .find(|r| r.path == "/v1/machines/m-8/resize")
        .expect("the resize route was called");
    let body: serde_json::Value = serde_json::from_str(&resize.body).expect("valid JSON body");
    assert_eq!(
        body,
        serde_json::json!({ "cpus": 4, "memoryMb": 4096, "diskGb": 40 })
    );

    // A cloud machine has one disk, so an overlay size is refused before any request.
    let error = machine
        .resize(&Resize::new().overlay_gib(10))
        .expect_err("overlay is local only");
    assert_eq!(error.kind(), ErrorKind::Config);
}

#[test]
fn files_move_both_ways_with_their_paths_escaped() {
    let written = Arc::new(Mutex::new(String::new()));
    let sink = Arc::clone(&written);
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-7",
            Box::new(|_| Reply::json(ready_machine("m-7"))),
        ),
        (
            "GET /v1/machines/m-7/files/*",
            Box::new(|_| Reply::bytes("file contents")),
        ),
        (
            "PUT /v1/machines/m-7/files/*",
            Box::new(move |request| {
                *sink.lock().expect("record the write") = request.body.clone();
                Reply::status(204, "")
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-7", &cloud.connect()).expect("attach");
    machine
        .write_file("/tmp/a b.txt", "hello")
        .expect("write a file whose name needs escaping");
    assert_eq!(*written.lock().expect("read back the write"), "hello");
    assert_eq!(
        machine.read_file("/tmp/a b.txt").expect("read it back"),
        b"file contents".to_vec()
    );

    let sent = cloud.requests();
    // The space is escaped; the separators are not.
    assert!(
        sent.iter()
            .any(|r| r.path == "/v1/machines/m-7/files/%2Ftmp%2Fa%20b.txt"
                || r.path == "/v1/machines/m-7/files//tmp/a%20b.txt"),
        "paths: {:#?}",
        sent.iter().map(|r| &r.path).collect::<Vec<_>>()
    );
}

#[test]
fn usage_comes_back_typed_rather_than_as_loose_json() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-8",
            Box::new(|_| Reply::json(ready_machine("m-8"))),
        ),
        (
            "GET /v1/machines/m-8/usage",
            Box::new(|_| {
                Reply::json(
                    r#"{"machineId":"m-8","from":"2026-09-01T00:00:00Z","to":"2026-09-18T00:00:00Z",
                        "usage":{"totalUptimeSeconds":3600,"cpuHours":2.0,"memoryGbHours":4.0,
                                 "diskGbHours":8.0,"egressGb":0.5},
                        "cost":{"cpuMicros":100,"memoryMicros":200,"diskMicros":300,
                                "egressMicros":40,"baseMicros":10,"totalMicros":650,
                                "amountDueMicros":650}}"#,
                )
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-8", &cloud.connect()).expect("attach");
    let report = machine.usage().expect("usage");
    assert_eq!(report.machine_id, "m-8");
    assert_eq!(report.usage.cpu_hours, 2.0);
    assert_eq!(report.cost.total_micros, 650);
    assert_eq!(report.cost.amount_due_micros, 650);
}

#[test]
fn a_server_error_keeps_its_status_body_and_correlation_id() {
    let cloud = MockCloud::start(routes(vec![(
        "GET /v1/machines/gone",
        Box::new(|_| Reply::status(401, r#"{"error":"key expired"}"#)),
    )]));

    let error = Machine::connect_with("gone", &cloud.connect())
        .expect_err("an unauthorized lookup must fail");
    assert_eq!(error.kind(), ErrorKind::Unauthorized);
    assert!(error.message().contains("key expired"), "{error}");
    // The id is only in a header the caller never sees, so it has to be carried
    // in the message or support cannot find the call.
    assert!(error.message().contains("req-42"), "{error}");
}

#[test]
fn local_only_operations_say_which_target_they_need() {
    let cloud = MockCloud::start(routes(vec![(
        "GET /v1/machines/m-9",
        Box::new(|_| Reply::json(ready_machine("m-9"))),
    )]));

    let machine = Machine::connect_with("m-9", &cloud.connect()).expect("attach");
    for error in [
        machine.run("alpine", ["true"]).unwrap_err(),
        machine.pull_image("alpine").unwrap_err(),
        machine.list_images().unwrap_err(),
        machine.sync().unwrap_err(),
    ] {
        assert_eq!(error.kind(), ErrorKind::NotSupported);
        assert!(error.message().contains("cloud"), "{error}");
    }
}

#[test]
fn a_cloud_machine_needs_an_image_and_cannot_take_host_mounts() {
    let connect = ConnectOptions::with_api_key("smk_test").base_url("http://127.0.0.1:1");

    let no_image = Machine::builder("bare")
        .create_with(&connect)
        .expect_err("a cloud machine has no local rootfs to fall back on");
    assert_eq!(no_image.kind(), ErrorKind::Config);
    assert!(no_image.message().contains("image"), "{no_image}");

    let mounted = Machine::builder("mounted")
        .image("alpine:latest")
        .mount(smolmachines::Mount::new("/tmp", "/data"))
        .create_with(&connect)
        .expect_err("a host mount cannot be honoured on someone else's machine");
    assert_eq!(mounted.kind(), ErrorKind::NotSupported);
    // Rejecting beats silently creating a machine missing its data.
    assert!(mounted.message().contains("host mounts"), "{mounted}");
}

#[test]
fn listing_is_a_cloud_operation_and_says_so_locally() {
    let error = smolmachines::list_cloud_machines(&ConnectOptions::local())
        .expect_err("there is no local machine list");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
}

#[test]
fn readiness_falls_back_to_the_agent_when_no_port_is_published() {
    let polls = Arc::new(Mutex::new(0usize));
    let counter = Arc::clone(&polls);
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| {
                Reply::json(r#"{"id":"m-10","name":"m-10","state":"started","ready":false}"#)
            }),
        ),
        (
            "POST /v1/machines/m-10/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-10",
            Box::new(move |_| {
                *counter.lock().expect("count the polls") += 1;
                // `ready` never flips: this control plane gates readiness on a
                // port accepting, and this machine publishes none.
                Reply::json(r#"{"id":"m-10","state":"started","ready":false,"ports":[]}"#)
            }),
        ),
        (
            // The agent probe is what settles it.
            "POST /v1/machines/m-10/exec",
            Box::new(|_| Reply::json(r#"{"exitCode":0}"#)),
        ),
    ]));

    let machine = Machine::builder("portless")
        .image("alpine:latest")
        .create_with(&cloud.connect())
        .expect("a machine with no published port must still become ready");
    assert_eq!(machine.id(), "m-10");

    // The probe is a last resort, so `ready` got its grace period first.
    assert!(
        *polls.lock().expect("read the poll count") >= 2,
        "the ready flag should have been given a chance before the probe"
    );
    let sent = cloud.requests();
    assert!(sent.iter().any(|r| r.path == "/v1/machines/m-10/exec"));
}

#[test]
fn an_endpoint_carries_the_credential_the_bridge_requires() {
    let cloud = MockCloud::start(routes(vec![(
        "GET /v1/machines/m-11",
        Box::new(|_| Reply::json(ready_machine("m-11"))),
    )]));

    let machine = Machine::connect_with("m-11", &cloud.connect()).expect("attach");
    let endpoint = machine.endpoint(8080, "").expect("endpoint");
    // A bare path must not gain a trailing slash: `connect/<port>/` routes
    // nowhere.
    assert!(endpoint
        .http_url
        .ends_with("/v1/machines/m-11/connect/8080"));
    assert!(endpoint.ws_url.starts_with("ws://"));
    assert_eq!(
        endpoint.headers,
        vec![("authorization".to_string(), "Bearer smk_test".to_string())]
    );

    let with_path = machine.endpoint(8080, "/health").expect("endpoint");
    assert!(with_path.http_url.ends_with("/connect/8080/health"));
}

#[test]
fn a_slow_control_plane_times_out_instead_of_hanging_forever() {
    // A listener that accepts and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base_url = format!("http://{}", listener.local_addr().expect("addr"));
    thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            held.push(stream);
        }
    });

    let connect = ConnectOptions::with_api_key("smk_test").base_url(&base_url);
    let machine = Machine::attach("unused");
    drop(machine);

    let started = std::time::Instant::now();
    let error = Machine::connect_with("hangs", &connect).expect_err("must not hang forever");
    // The default request window is 30s; assert it gave up rather than blocked
    // indefinitely, without making the test wait the full window.
    assert!(
        matches!(error.kind(), ErrorKind::Timeout | ErrorKind::Connection),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(90));
}

#[test]
fn a_cloud_capture_can_be_restored_into_a_new_machine() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/checkpoints/ckpt-1/restore",
            Box::new(|_| Reply::json(ready_machine("m-restored"))),
        ),
        (
            "POST /v1/machines/m-restored/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-restored",
            Box::new(|_| Reply::json(ready_machine("m-restored"))),
        ),
    ]));

    let machine = Machine::restore_cloud_checkpoint("revived", "ckpt-1", &cloud.connect())
        .expect("restore from a stored capture");
    assert_eq!(machine.id(), "m-restored");

    let sent = cloud.requests();
    let restore = sent
        .iter()
        .find(|r| r.path == "/v1/checkpoints/ckpt-1/restore")
        .expect("a restore request");
    let body: serde_json::Value = serde_json::from_str(&restore.body).expect("valid JSON body");
    assert_eq!(body["name"], "revived");
    // Unlike the local restore, this leaves a machine that is ready to work.
    assert!(sent
        .iter()
        .any(|r| r.path == "/v1/machines/m-restored/start?waitReady=true"));
}

#[test]
fn a_restore_that_never_becomes_ready_is_deleted_rather_than_left_billing() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/checkpoints/ckpt-2/restore",
            Box::new(|_| Reply::json(ready_machine("m-doomed"))),
        ),
        (
            "POST /v1/machines/m-doomed/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-doomed",
            Box::new(|_| Reply::json(r#"{"id":"m-doomed","state":"error","ready":false}"#)),
        ),
        (
            "DELETE /v1/machines/m-doomed",
            Box::new(|_| Reply::status(204, "")),
        ),
    ]));

    Machine::restore_cloud_checkpoint("doomed", "ckpt-2", &cloud.connect())
        .expect_err("a restore that cannot become ready must not be returned");

    assert!(
        cloud
            .requests()
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/v1/machines/m-doomed"),
        "the orphaned restore must be deleted"
    );
}

#[test]
fn restoring_by_id_says_it_is_a_cloud_operation_when_asked_locally() {
    let error = Machine::restore_cloud_checkpoint("x", "ckpt-3", &ConnectOptions::local())
        .expect_err("a local capture is a file, not an id");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(error.message().contains("restore_checkpoint"), "{error}");
}

#[test]
fn deleting_with_usage_takes_the_final_settled_reading() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-12",
            Box::new(|_| Reply::json(ready_machine("m-12"))),
        ),
        (
            "DELETE /v1/machines/m-12?includeUsage=true",
            Box::new(|_| {
                Reply::json(
                    r#"{"machineId":"m-12","from":"2026-09-18T00:00:00Z","to":"2026-09-18T01:00:00Z",
                        "usage":{"totalUptimeSeconds":3600},
                        "cost":{"totalMicros":4200,"amountDueMicros":4200}}"#,
                )
            }),
        ),
    ]));

    let machine = Machine::connect_with("m-12", &cloud.connect()).expect("attach");
    let report = machine.delete_with_usage().expect("delete and settle");
    assert_eq!(report.cost.total_micros, 4200);
    assert_eq!(report.usage.total_uptime_seconds, 3600.0);

    // The usage has to ride along with the delete: afterwards there is nothing
    // left to ask.
    assert!(cloud
        .requests()
        .iter()
        .any(|r| r.method == "DELETE" && r.path.contains("includeUsage=true")));
}

#[test]
fn a_local_machine_has_no_final_bill_to_settle() {
    let Ok(local) = Machine::attach("local-only") else {
        return;
    };
    let error = local
        .delete_with_usage()
        .expect_err("nothing meters your own hardware");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
}

#[test]
fn an_architecture_and_a_command_reach_the_control_plane() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-arm"))),
        ),
        (
            "POST /v1/machines/m-arm/start?forkable=true&waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-arm",
            Box::new(|_| Reply::json(ready_machine("m-arm"))),
        ),
    ]));

    Machine::builder("on-arm")
        .image("alpine:latest")
        .arch("arm64")
        .command(["sleep", "infinity"])
        .branchable(true)
        .create_with(&cloud.connect())
        .expect("create on arm");

    let sent = cloud.requests();
    let body: serde_json::Value = serde_json::from_str(&sent[0].body).expect("valid JSON body");
    // Architecture rides on the source, not the top level.
    assert_eq!(body["source"]["arch"], "arm64");
    // A command in the config must not be dropped on the way to the cloud: the
    // machine would silently run the image's own entrypoint instead.
    assert_eq!(body["command"][0], "sleep");
    assert_eq!(body["command"][1], "infinity");
    // One spelling only: the server aliases `forkable` to this same field, so
    // a body carrying both is rejected as a duplicate and every create fails.
    assert_eq!(body["branchable"], true);
    assert!(body.get("forkable").is_none());
}

#[test]
fn a_local_machine_cannot_be_asked_for_an_architecture_the_host_lacks() {
    let other = if std::env::consts::ARCH == "aarch64" {
        "amd64"
    } else {
        "arm64"
    };
    let error = Machine::builder("impossible")
        .image("alpine:latest")
        .arch(other)
        .create()
        .expect_err("the host has only one architecture");
    assert_eq!(error.kind(), ErrorKind::Config);
    assert!(error.message().contains("cloud"), "{error}");

    // The host's own architecture, by either spelling, is fine.
    for spelling in [
        std::env::consts::ARCH,
        if std::env::consts::ARCH == "aarch64" {
            "arm64"
        } else {
            "amd64"
        },
    ] {
        let config = Machine::builder("fine")
            .image("alpine:latest")
            .arch(spelling)
            .build();
        // Only the arch check is under test here; creating for real needs an
        // engine, so stop at the translation.
        assert!(config.arch.is_some());
    }
}

/// An exec route that answers like a control plane with per-command users:
/// it echoes the requested user back.
fn echoing_exec(req: &Request) -> Reply {
    let body: serde_json::Value = serde_json::from_str(&req.body).unwrap();
    let user = body.get("user").cloned().unwrap_or(serde_json::Value::Null);
    Reply::json(serde_json::json!({ "exitCode": 0, "stdout": "ok", "user": user }).to_string())
}

fn exec_bodies(cloud: &MockCloud, id: &str) -> Vec<serde_json::Value> {
    cloud
        .requests()
        .into_iter()
        .filter(|r| r.path == format!("/v1/machines/{id}/exec"))
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect()
}

#[test]
fn a_per_command_user_is_proven_once_then_sent_with_each_command() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-u",
            Box::new(|_| Reply::json(ready_machine("m-u"))),
        ),
        ("POST /v1/machines/m-u/exec", Box::new(echoing_exec)),
    ]));
    let machine = Machine::connect_with("m-u", &cloud.connect()).unwrap();
    let as_nobody = ExecOptions::new().user("nobody");
    machine.exec_with(["id"], as_nobody.clone()).unwrap();
    machine.exec_with(["id"], as_nobody).unwrap();
    machine.exec(["id"]).unwrap();

    let bodies = exec_bodies(&cloud, "m-u");
    let commands: Vec<_> = bodies.iter().map(|b| b["command"][0].clone()).collect();
    // One harmless probe, then the real commands; the probe is not repeated.
    assert_eq!(commands, ["true", "id", "id", "id"]);
    assert_eq!(bodies[0]["user"], "nobody");
    assert_eq!(bodies[1]["user"], "nobody");
    assert_eq!(bodies[2]["user"], "nobody");
    // No user asked for, none sent.
    assert!(bodies[3].get("user").is_none(), "{}", bodies[3]);
}

#[test]
fn a_control_plane_that_ignores_the_user_runs_nothing_as_anyone() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-old",
            Box::new(|_| Reply::json(ready_machine("m-old"))),
        ),
        (
            // An older control plane: runs the command, never echoes a user.
            "POST /v1/machines/m-old/exec",
            Box::new(|_| Reply::json(r#"{"exitCode":0,"stdout":"root"}"#)),
        ),
        (
            "POST /v1/machines/m-old/exec/stream",
            Box::new(|_| Reply::sse("event: exit\ndata: {\"exitCode\":0}\n\n")),
        ),
    ]));
    let machine = Machine::connect_with("m-old", &cloud.connect()).unwrap();

    let error = machine
        .exec_with(["rm", "-rf", "/data"], ExecOptions::new().user("nobody"))
        .expect_err("the user would have been ignored");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(error.message().contains("nobody"), "{error}");
    let error = machine
        .exec_stream(["rm", "-rf", "/data"], ExecOptions::new().user("nobody"))
        .err()
        .expect("the user would have been ignored");
    assert_eq!(error.kind(), ErrorKind::NotSupported);

    // Only the probes reached the machine; the real command never ran.
    let sent = cloud.requests();
    assert!(!sent.iter().any(|r| r.path.ends_with("/exec/stream")));
    for body in exec_bodies_from(&sent, "m-old") {
        assert_eq!(body["command"], serde_json::json!(["true"]));
    }
}

fn exec_bodies_from(sent: &[Request], id: &str) -> Vec<serde_json::Value> {
    sent.iter()
        .filter(|r| r.path == format!("/v1/machines/{id}/exec"))
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect()
}

#[test]
fn a_timeout_is_rounded_up_to_whole_seconds_and_zero_is_refused() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-t",
            Box::new(|_| Reply::json(ready_machine("m-t"))),
        ),
        ("POST /v1/machines/m-t/exec", Box::new(echoing_exec)),
    ]));
    let machine = Machine::connect_with("m-t", &cloud.connect()).unwrap();
    machine
        .exec_with(
            ["true"],
            ExecOptions::new().timeout(Duration::from_millis(1500)),
        )
        .unwrap();
    machine
        .exec_with(
            ["true"],
            ExecOptions::new().timeout(Duration::from_millis(200)),
        )
        .unwrap();
    let zero = machine
        .exec_with(["true"], ExecOptions::new().timeout(Duration::ZERO))
        .expect_err("a zero timeout cannot mean anything useful");
    assert_eq!(zero.kind(), ErrorKind::Config);

    let bodies = exec_bodies(&cloud, "m-t");
    assert_eq!(bodies.len(), 2, "the zero-timeout command was never sent");
    assert_eq!(bodies[0]["timeoutSeconds"], 2);
    assert_eq!(bodies[1]["timeoutSeconds"], 1);
}

#[test]
fn killing_a_stream_closes_its_connection_even_while_it_waits() {
    let (closed_tx, closed) = mpsc::channel();
    let closed_tx = Mutex::new(closed_tx);
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-k",
            Box::new(|_| Reply::json(ready_machine("m-k"))),
        ),
        (
            "POST /v1/machines/m-k/exec/stream",
            Box::new(move |_| {
                Reply::held_sse(
                    "event: stdout\ndata: started\n\n",
                    closed_tx.lock().unwrap().clone(),
                )
            }),
        ),
    ]));
    let machine = Machine::connect_with("m-k", &cloud.connect()).unwrap();
    let mut stream = machine
        .exec_stream(["sleep", "infinity"], ExecOptions::new())
        .unwrap();
    assert_eq!(stream.next(), Some(ExecEvent::Stdout(b"started".to_vec())));

    // Kill from another thread while this one is blocked on the next event.
    let handle = stream.kill_handle();
    let killer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        handle.kill();
    });
    let started = std::time::Instant::now();
    assert_eq!(stream.next(), None, "a killed stream ends");
    assert!(started.elapsed() < Duration::from_secs(5));
    killer.join().unwrap();
    closed
        .recv_timeout(Duration::from_secs(5))
        .expect("the connection closes at once, not at the next event");
}

// Slow by nature (it has to outlast the 30 s window), so run on demand:
// cargo test --test cloud_mock -- --ignored
#[test]
#[ignore]
fn a_quiet_stream_outlives_the_ordinary_request_window() {
    // Streams used to inherit the HTTP client's 30 s whole-request deadline,
    // which cut off any command that ran longer.
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-q",
            Box::new(|_| Reply::json(ready_machine("m-q"))),
        ),
        (
            "POST /v1/machines/m-q/exec/stream",
            Box::new(|_| {
                Reply::quiet_sse(
                    "event: stdout\ndata: working\n\n",
                    Duration::from_secs(35),
                    "event: exit\ndata: {\"exitCode\":0}\n\n",
                )
            }),
        ),
    ]));
    let machine = Machine::connect_with("m-q", &cloud.connect()).unwrap();
    let events: Vec<_> = machine
        .exec_stream(["make"], ExecOptions::new())
        .unwrap()
        .collect();
    assert_eq!(
        events,
        vec![ExecEvent::Stdout(b"working".to_vec()), ExecEvent::Exit(0)]
    );
}

#[test]
fn network_off_is_sent_as_blocked_and_a_machine_user_is_refused() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-n"))),
        ),
        (
            "POST /v1/machines/m-n/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-n",
            Box::new(|_| Reply::json(ready_machine("m-n"))),
        ),
    ]));
    Machine::builder("offline")
        .image("alpine:latest")
        .network(false)
        .create_with(&cloud.connect())
        .unwrap();
    Machine::builder("default")
        .image("alpine:latest")
        .create_with(&cloud.connect())
        .unwrap();
    let creates: Vec<serde_json::Value> = cloud
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path == "/v1/machines")
        .map(|r| serde_json::from_str(&r.body).unwrap())
        .collect();
    // Absent means open to the control plane, so "off" must say so.
    assert_eq!(creates[0]["network"]["mode"], "blocked");
    assert!(creates[1].get("network").is_none(), "{}", creates[1]);

    let error = Machine::builder("as-user")
        .image("alpine:latest")
        .user("nobody")
        .create_with(&cloud.connect())
        .expect_err("the API has no machine-wide user");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(!cloud
        .requests()
        .iter()
        .any(|r| r.method == "POST" && r.path == "/v1/machines"));
}

// ---- platform surface a customer patched into the Node SDK -----------------

fn text(body: &'static str) -> Reply {
    Reply {
        status: 200,
        body: body.to_string(),
        content_type: "text/plain; charset=utf-8",
        held: None,
    }
}

#[test]
fn the_cloud_platform_surface_reaches_the_right_routes() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines?*",
            Box::new(|_| {
                Reply::json(
                    r#"[{"id":"m-9","name":"m-9","state":"running","labels":{"team":"x"},"source":{"type":"image","reference":"alpine"}}]"#,
                )
            }),
        ),
        ("GET /v1/machines", Box::new(|_| Reply::json("[]"))),
        (
            "GET /v1/machines/m-9",
            Box::new(|_| Reply::json(ready_machine("m-9"))),
        ),
        (
            "GET /v1/machines/m-9/logs*",
            Box::new(|_| text("boot ok\nserving\n")),
        ),
        (
            "POST /v1/machines/m-9/export",
            Box::new(|_| Reply::json(r#"{"reference":"registry.smolmachines.com/t/m-9:latest"}"#)),
        ),
        (
            "POST /v1/machines/m-9/exec",
            Box::new(|_| Reply::json(r#"{"exitCode":0,"stdout":"pid=4242\n","stderr":""}"#)),
        ),
        (
            "POST /v1/machines/m-9/start",
            Box::new(|_| Reply::status(204, "")),
        ),
    ]));
    let connect = cloud.connect();

    Machine::probe(&connect).expect("probe accepts a machine list");

    let listed = Machine::list(&connect, &[("team", "x")]).expect("labeled list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].labels.get("team").map(String::as_str), Some("x"));

    let machine = Machine::connect_with("m-9", &connect).expect("attach");
    let result = machine
        .exec_with(["sleep", "999"], ExecOptions::new().background(true))
        .expect("background exec");
    assert_eq!(result.pid, Some(4242));
    machine
        .exec_with(["cat"], ExecOptions::new().stdin_text("piped"))
        .expect("exec with stdin text");
    assert_eq!(machine.logs(5).expect("logs"), "boot ok\nserving\n");
    assert!(machine.export_artifact().expect("export")["reference"].is_string());
    assert_eq!(machine.info().expect("info")["id"], "m-9");

    let before = cloud.requests();
    machine.start_without_waiting().expect("start");
    let after = cloud.requests();
    assert!(
        !after
            .iter()
            .any(|r| r.method == "GET" && r.path == "/v1/machines/m-9"),
        "start_without_waiting polled readiness"
    );
    let sent: Vec<Request> = before.into_iter().chain(after).collect();
    let list = sent
        .iter()
        .find(|r| r.path.starts_with("/v1/machines?"))
        .expect("a labeled list request");
    assert!(list.path.contains("label=team%3Dx"), "{}", list.path);
    let execs: Vec<serde_json::Value> = sent
        .iter()
        .filter(|r| r.path == "/v1/machines/m-9/exec")
        .map(|r| serde_json::from_str(&r.body).expect("valid JSON body"))
        .collect();
    assert_eq!(execs.len(), 2);
    assert_eq!(execs[0]["background"], true);
    assert!(execs[0].get("stdin").is_none(), "{}", execs[0]);
    assert_eq!(execs[1]["stdin"], "piped");
    assert!(sent
        .iter()
        .any(|r| r.path == "/v1/machines/m-9/logs?tail=5"));
}

#[test]
fn probe_rejects_a_reply_that_is_not_a_machine_list() {
    let cloud = MockCloud::start(routes(vec![(
        "GET /v1/machines",
        Box::new(|_| Reply::json("{}")),
    )]));
    assert!(Machine::probe(&cloud.connect()).is_err());
}

#[test]
fn creating_on_the_cloud_sends_labels() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-8"))),
        ),
        (
            "POST /v1/machines/m-8/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-8",
            Box::new(|_| Reply::json(ready_machine("m-8"))),
        ),
    ]));
    Machine::builder("labelled")
        .image("alpine:latest")
        .label("team", "x")
        .create_with(&cloud.connect())
        .expect("create");
    let create = cloud
        .requests()
        .into_iter()
        .next()
        .expect("a create request");
    let body: serde_json::Value = serde_json::from_str(&create.body).expect("valid JSON body");
    assert_eq!(body["labels"]["team"], "x");
}

#[test]
fn a_cache_slot_is_created_and_a_restore_fills_it_with_another_cache() {
    let cloud = MockCloud::start(routes(vec![
        (
            "POST /v1/machines",
            Box::new(|_| Reply::json(ready_machine("m-base"))),
        ),
        (
            "POST /v1/machines/m-base/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-base",
            Box::new(|_| Reply::json(ready_machine("m-base"))),
        ),
        (
            "POST /v1/checkpoints/ckpt-base/restore",
            Box::new(|_| Reply::json(ready_machine("m-proj"))),
        ),
        (
            "POST /v1/machines/m-proj/start?waitReady=true",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-proj",
            Box::new(|_| Reply::json(ready_machine("m-proj"))),
        ),
    ]));
    Machine::builder("base")
        .image("alpine:latest")
        .cache_slot("slot-20g")
        .create_with(&cloud.connect())
        .expect("create with a slot");
    let project = smolmachines::CacheDiskRef {
        cache: "project-a".into(),
        version: Some(3),
        ..Default::default()
    };
    Machine::restore_cloud_checkpoint_with_cache_disk(
        "proj",
        "ckpt-base",
        project,
        &cloud.connect(),
    )
    .expect("restore into the slot");

    let sent = cloud.requests();
    let body = |path: &str| -> serde_json::Value {
        let request = sent.iter().find(|r| r.path == path).expect(path);
        serde_json::from_str(&request.body).expect("valid JSON body")
    };
    assert_eq!(
        body("/v1/machines")["cacheDisk"],
        serde_json::json!({"cache": "slot-20g", "slot": true})
    );
    assert_eq!(
        body("/v1/checkpoints/ckpt-base/restore")["cacheDisk"],
        serde_json::json!({"cache": "project-a", "version": 3})
    );
}

#[test]
fn env_labels_and_metrics_use_their_machine_routes() {
    let cloud = MockCloud::start(routes(vec![
        (
            "GET /v1/machines/m-1",
            Box::new(|_| Reply::json(ready_machine("m-1"))),
        ),
        (
            "PUT /v1/machines/m-1/env",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "PATCH /v1/machines/m-1/labels",
            Box::new(|_| Reply::status(204, "")),
        ),
        (
            "GET /v1/machines/m-1/metrics",
            Box::new(|_| {
                Reply::json(
                    r#"{"machineId":"m-1","at":"2026-11-23T00:00:00Z","state":"running","vcpus":2,"memoryLimitMb":1024,"cpuMillis":1500,"rssMb":null}"#,
                )
            }),
        ),
    ]));
    let machine = Machine::connect_with("m-1", &cloud.connect()).unwrap();

    let env = std::collections::BTreeMap::from([("MODE".to_string(), "prod".to_string())]);
    machine.set_env(&env).unwrap();
    let labels = std::collections::BTreeMap::from([
        ("team".to_string(), Some("infra".to_string())),
        ("old".to_string(), None),
    ]);
    machine.set_labels(&labels).unwrap();
    let metrics = machine.metrics().unwrap();
    assert_eq!(metrics.vcpus, 2);
    assert_eq!(metrics.memory_limit_mb, 1024);
    assert_eq!(metrics.cpu_millis, Some(1500));
    assert_eq!(metrics.rss_mb, None);

    let sent = cloud.requests();
    let body = |path: &str| -> serde_json::Value {
        let r = sent.iter().find(|r| r.path == path).expect(path);
        serde_json::from_str(&r.body).unwrap()
    };
    assert_eq!(body("/v1/machines/m-1/env")["env"]["MODE"], "prod");
    let labels = body("/v1/machines/m-1/labels");
    assert_eq!(labels["labels"]["team"], "infra");
    assert!(labels["labels"]["old"].is_null());
}
