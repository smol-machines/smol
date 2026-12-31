//! Managed agents on Smol Cloud: agents and their versions.
//! The API calls an agent a series, and a session an agent.
use anyhow::{anyhow, bail, Result};
use clap::{Args, Subcommand};
use smol_cloud::blocking::Client;
use smol_cloud::types::{
    AgentIdlePause, AgentRollout, AgentSeries, AgentVersion, AgentVersionSpec, CreateAgentSeries,
    UpdateAgentSeries,
};
use std::{path::PathBuf, thread::sleep, time::Duration};

/// Wait between two reads of a build.
const POLL: Duration = Duration::from_secs(1);
#[derive(Args)]
pub struct AgentCmd {
    /// Select an organization by its Smol tenant ID
    #[arg(long, global = true)]
    tenant: Option<String>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Create an agent in a project
    Create {
        name: String,
        /// Project its machines belong to, by name or ID
        #[arg(long)]
        project: String,
        /// Stored credential every session binds (repeatable)
        #[arg(long = "credential", value_name = "NAME")]
        credentials: Vec<String>,
        /// Image the `command` harness runs
        #[arg(long)]
        image: Option<String>,
        #[command(flatten)]
        switches: Switches,
    },
    /// List agents
    #[command(alias = "list")]
    Ls {
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Show an agent, its versions and the sessions on each
    Get {
        name: String,
        /// Output in JSON format
        #[arg(long)]
        json: bool,
    },
    /// Change the switches given and keep the rest
    Set {
        name: String,
        #[command(flatten)]
        switches: Switches,
    },
    /// Delete an agent that has no sessions left
    #[command(alias = "delete")]
    Rm { name: String },
    /// Build a version of an agent and make it current
    Publish(Box<PublishArgs>),
    /// Make a ready version the one new sessions start from
    Promote { agent: String, version: u64 },
}

#[derive(Args)]
struct Switches {
    /// Who continues a failed session: the platform or you
    #[arg(long, value_parser = ["auto", "manual"])]
    recovery: Option<String>,
    /// Whether sessions on a replaced version are retired
    #[arg(long, value_parser = ["gradual", "manual"])]
    rollout: Option<String>,
    /// Days a gradual rollout keeps sessions on a replaced version
    #[arg(long, value_name = "DAYS")]
    grace_days: Option<u64>,
    /// Pause a session's machine after this many idle seconds, or `off`
    #[arg(long, value_name = "SECONDS|off", value_parser = idle_pause)]
    idle_pause: Option<IdlePause>,
}

#[derive(Clone, Copy)]
enum IdlePause {
    After(u64),
    Off,
}

fn idle_pause(value: &str) -> Result<IdlePause, String> {
    match value {
        "off" => Ok(IdlePause::Off),
        _ => (value.parse().map(IdlePause::After)).map_err(|_| "Use seconds, or off".into()),
    }
}

impl Switches {
    /// The change to `series`, or `None` when no switch was given. The API takes
    /// a rollout or idle pause whole, so the half not given keeps its value.
    fn change(self, series: &AgentSeries) -> Option<UpdateAgentSeries> {
        let rollout = &series.rollout;
        let change = UpdateAgentSeries {
            recovery: self.recovery,
            rollout: (self.rollout.is_some() || self.grace_days.is_some()).then(|| AgentRollout {
                mode: self.rollout.unwrap_or_else(|| rollout.mode.clone()),
                grace_days: self.grace_days.unwrap_or(rollout.grace_days),
            }),
            idle_pause: self.idle_pause.map(|pause| match pause {
                IdlePause::After(seconds) => AgentIdlePause {
                    mode: "platform".into(),
                    seconds,
                },
                IdlePause::Off => AgentIdlePause {
                    mode: "off".into(),
                    seconds: series.idle_pause.seconds,
                },
            }),
        };
        (change != UpdateAgentSeries::default()).then_some(change)
    }
}

#[derive(Args)]
struct PublishArgs {
    agent: String,
    /// Agent program: claude-code, codex, opencode or command
    #[arg(long)]
    harness: Option<String>,
    /// Model, for the codex and opencode harnesses
    #[arg(long)]
    model: Option<String>,
    /// Program the `command` harness runs, with the prompt as its last argument
    #[arg(long, value_name = "COMMAND")]
    program: Option<String>,
    /// File with the agent's instructions
    #[arg(long, value_name = "FILE")]
    instructions: Option<PathBuf>,
    /// Shell script run once, when the version is built
    #[arg(long, value_name = "FILE")]
    setup: Option<PathBuf>,
    /// Allow all outbound traffic
    #[arg(long)]
    net: bool,
    /// Host sessions may reach besides the model provider (repeatable)
    #[arg(long = "allow-host", value_name = "HOSTNAME")]
    allow_hosts: Vec<String>,
    /// Host only the build may reach (repeatable)
    #[arg(long = "build-host", value_name = "HOSTNAME")]
    build_hosts: Vec<String>,
    /// Number of virtual CPUs
    #[arg(long, value_name = "N")]
    cpus: Option<u32>,
    /// Memory allocation in MiB
    #[arg(long, value_name = "MiB")]
    mem: Option<u32>,
    /// Machine architecture: arm64 or amd64
    #[arg(long)]
    arch: Option<String>,
    /// Give sessions a desktop
    #[arg(long)]
    desktop: bool,
    /// Do not checkpoint sessions after each turn; a failed one cannot be continued
    #[arg(long)]
    no_checkpoints: bool,
    /// Longest the build may run
    #[arg(long, value_name = "SECONDS")]
    build_timeout: Option<u32>,
    /// Build the version without making it current
    #[arg(long)]
    no_promote: bool,
    /// Return once the build has started
    #[arg(long)]
    no_wait: bool,
    /// Output in JSON format
    #[arg(long)]
    json: bool,
}

impl AgentCmd {
    pub fn run(self) -> Result<()> {
        let api = &super::fs::client(self.tenant.as_deref())?;
        match self.command {
            Action::Create {
                name,
                project,
                credentials,
                image,
                switches,
            } => {
                let created = api
                    .create_agent_series(&CreateAgentSeries {
                        name,
                        project,
                        credentials,
                        image,
                    })
                    .map_err(|e| match e.to_string().split_once("; store it with PUT ") {
                        Some((unknown, _)) => anyhow!(
                            "{unknown}; store it with `smol credential set NAME=ENV_VAR@HOST`"
                        ),
                        None => e.into(),
                    })?;
                println!("Created {} ({})", created.name, created.id);
                if let Some(change) = switches.change(&created) {
                    api.update_agent_series(&created.name, &change)
                        .map_err(|e| anyhow!("The agent was created without its switches: {e}"))?;
                }
            }
            Action::Ls { json } => {
                let all = api.all_agent_series()?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&all)?);
                    return Ok(());
                }
                println!("{:<48} {:<20} {:<8} CREATED", "NAME", "PROJECT", "CURRENT");
                for s in all {
                    println!(
                        "{:<48} {:<20} {:<8} {}",
                        s.name,
                        s.project.name,
                        version(s.current_version),
                        s.created_at
                    );
                }
            }
            Action::Get { name, json } => {
                let series = api.agent_series(&name)?;
                let versions = api.agent_versions(&name)?;
                if json {
                    let mut value = serde_json::to_value(&series)?;
                    value["versions"] = serde_json::to_value(&versions)?;
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    print_series(&series, &versions);
                }
            }
            Action::Set { name, switches } => {
                let Some(change) = switches.change(&api.agent_series(&name)?) else {
                    bail!(
                    "Nothing to change: pass --recovery, --rollout, --grace-days or --idle-pause"
                );
                };
                print_switches(&api.update_agent_series(&name, &change)?);
            }
            Action::Rm { name } => {
                api.delete_agent_series(&name)?;
                println!("Deleted {name}");
            }
            Action::Publish(args) => publish(api, *args)?,
            Action::Promote { agent, version } => {
                api.promote_agent_version(&agent, version)?;
                println!("New sessions of {agent} start from version {version}");
            }
        }
        Ok(())
    }
}

fn version(number: Option<u64>) -> String {
    number.map_or("-".into(), |n| n.to_string())
}

fn print_switches(series: &AgentSeries) {
    println!("recovery:    {}", series.recovery);
    let rollout = &series.rollout;
    println!(
        "rollout:     {}, {} grace days",
        rollout.mode, rollout.grace_days
    );
    let pause = &series.idle_pause;
    println!("idle pause:  {}, {} seconds", pause.mode, pause.seconds);
}

fn print_series(series: &AgentSeries, versions: &[AgentVersion]) {
    println!("name:        {}", series.name);
    println!("id:          {}", series.id);
    println!("project:     {}", series.project.name);
    if !series.credentials.is_empty() {
        println!("credentials: {}", series.credentials.join(", "));
    }
    if let Some(image) = &series.image {
        println!("image:       {image}");
    }
    print_switches(series);
    println!(
        "\n{:<8} {:<10} {:<8} {:<9} PUBLISHED",
        "VERSION", "STATUS", "CURRENT", "SESSIONS"
    );
    for v in versions {
        let sessions = (series.sessions_by_version.as_ref())
            .and_then(|counts| counts.get(&v.version))
            .unwrap_or(&0);
        println!(
            "{:<8} {:<10} {:<8} {:<9} {}",
            v.version,
            v.status,
            if v.current { "yes" } else { "" },
            sessions,
            v.created_at
        );
    }
}

/// A publish refusal naming the flags to change instead of the API's fields.
fn in_flags(refusal: &str) -> String {
    [
        ("openNetwork=true", "--net"),
        ("allowHosts", "--allow-host"),
        ("buildHosts", "--build-host"),
        ("buildTimeoutSeconds", "--build-timeout"),
        ("memoryMb", "--mem"),
    ]
    .iter()
    .fold(refusal.to_string(), |said, (field, flag)| {
        said.replace(field, flag)
    })
}

fn publish(api: &Client, args: PublishArgs) -> Result<()> {
    let read = |path: Option<PathBuf>| {
        path.map(|path| {
            std::fs::read_to_string(&path)
                .map_err(|e| anyhow!("Cannot read {}: {e}", path.display()))
        })
        .transpose()
    };
    let spec = AgentVersionSpec {
        harness: args.harness,
        model: args.model,
        program: (args.program.as_deref())
            .map(super::pack::split_command)
            .unwrap_or_default(),
        instructions: read(args.instructions)?,
        setup: read(args.setup)?,
        allow_hosts: args.allow_hosts,
        build_hosts: args.build_hosts,
        open_network: args.net,
        build_timeout_seconds: args.build_timeout,
        checkpoints: args.no_checkpoints.then_some(false),
        desktop: args.desktop,
        cpus: args.cpus,
        memory_mb: args.mem,
        arch: args.arch,
    };
    let series = args.agent;
    let mut built = api
        .publish_agent_version(&series, &spec, !args.no_promote)
        .map_err(|e| anyhow!(in_flags(&e.to_string())))?;
    let number = built.version;
    eprintln!("Building version {number} of {series}");
    while built.status == "building" && !args.no_wait {
        sleep(POLL);
        built = api.agent_version(&series, number)?;
    }
    // A version is promoted just after it reads `ready`.
    if built.status == "ready" && !built.current && !args.no_promote {
        sleep(POLL);
        built = api.agent_version(&series, number)?;
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&built)?);
    }
    match built.status.as_str() {
        "building" => {}
        "ready" if args.json => {}
        "ready" if built.current => {
            println!("Published version {number}; new sessions of {series} start from it")
        }
        "ready" => println!(
            "Built version {number}. To start new sessions from it: smol agent promote {series} {number}"
        ),
        _ => {
            if !args.json {
                eprintln!("{}", built.error.unwrap_or_default());
            }
            bail!("Version {number} of {series} failed to build; the current version did not change");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A switch given alone must not reset the other half of its pair, and one
    /// not given must not be sent.
    #[test]
    fn a_switch_given_alone_keeps_every_other_setting() {
        let series: AgentSeries = serde_json::from_value(serde_json::json!({
            "id": "as-1", "name": "web", "project": {"id": "p-1", "name": "app"},
            "recovery": "auto", "rollout": {"mode": "manual", "graceDays": 3},
            "idlePause": {"mode": "platform", "seconds": 90}, "createdAt": "t"
        }))
        .unwrap();
        for (flags, sent) in [
            (&[][..], serde_json::Value::Null),
            (
                &["--grace-days", "9"],
                serde_json::json!({"rollout": {"mode": "manual", "graceDays": 9}}),
            ),
            (
                &["--idle-pause", "off"],
                serde_json::json!({"idlePause": {"mode": "off", "seconds": 90}}),
            ),
        ] {
            #[derive(clap::Parser)]
            struct Flags {
                #[command(flatten)]
                switches: Switches,
            }
            let args = std::iter::once(&"set").chain(flags);
            let parsed = <Flags as clap::Parser>::try_parse_from(args).unwrap();
            let change = parsed.switches.change(&series);
            assert_eq!(serde_json::to_value(change).unwrap(), sent, "{flags:?}");
        }
    }

    /// A control plane that expects these requests in order and gives these answers.
    fn control(
        script: Vec<(&'static str, u16, serde_json::Value)>,
    ) -> (Client, std::thread::JoinHandle<()>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (route, status, body) in script {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut length) = (String::new(), 0);
                reader.read_line(&mut line).unwrap();
                assert_eq!(line.trim_end(), format!("{route} HTTP/1.1"));
                while line != "\r\n" {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; length]).unwrap();
                let body = body.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let credentials = smol_cloud::Credentials::new(url, "test");
        (Client::new(credentials).unwrap(), server)
    }

    /// The server words a refusal in its own fields, which no one can type here.
    #[test]
    fn a_refused_publish_names_the_flags_to_change() {
        let said = "the command harness needs allowHosts or openNetwork=true";
        let refused = serde_json::json!({"detail": said});
        let (api, server) = control(vec![("POST /v1/agent-series/web/versions", 422, refused)]);
        #[derive(clap::Parser)]
        struct Flags {
            #[command(flatten)]
            publish: PublishArgs,
        }
        let args = <Flags as clap::Parser>::try_parse_from(["publish", "web"]).unwrap();
        let error = super::publish(&api, args.publish).unwrap_err().to_string();
        let reads = "the command harness needs --allow-host or --net";
        assert!(error.contains(reads), "{error}");
        server.join().unwrap();
    }
}
