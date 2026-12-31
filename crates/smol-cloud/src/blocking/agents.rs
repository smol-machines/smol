//! Managed agents: series, their versions, and sessions.

use super::*;
use crate::types::{
    Agent, AgentSeries, AgentTurn, AgentVersion, AgentVersionSpec, CreateAgentSeries,
    UpdateAgentSeries,
};

/// One connection to a turn's events. A turn can stay quiet for longer, so
/// the stream is reopened from the last event and a dead link is noticed.
const EVENTS_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Wait before an event stream is reopened.
const REOPEN_WAIT: Duration = Duration::from_secs(1);
/// Failed reopens in a row before a turn is given up on.
const REOPEN_ATTEMPTS: u32 = 30;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    items: Vec<T>,
    /// A session's name, or a version's number.
    next_cursor: Option<serde_json::Value>,
}

fn series_path(name: &str) -> String {
    format!("/v1/agent-series/{}", percent_encode(name))
}

fn agent_path(name: &str) -> String {
    format!("/v1/agents/{}", percent_encode(name))
}

impl Client {
    /// Every item of a paged list, narrowed by `filter`, more of its query.
    fn pages<T: DeserializeOwned>(&self, path: &str, filter: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut after = String::new();
        loop {
            let page: Page<T> = self.json(
                reqwest::Method::GET,
                &format!("{path}?limit=100{filter}{after}"),
                Body::None,
                REQUEST_TIMEOUT,
            )?;
            items.extend(page.items);
            let cursor = match page.next_cursor {
                Some(serde_json::Value::String(name)) => name,
                Some(number) => number.to_string(),
                None => return Ok(items),
            };
            after = format!("&after={}", percent_encode(&cursor));
        }
    }

    /// Define a series. It has no version until one is published.
    pub fn create_agent_series(&self, request: &CreateAgentSeries) -> Result<AgentSeries> {
        self.json(
            reqwest::Method::POST,
            "/v1/agent-series",
            Body::Json(serde_json::to_value(request).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// The series this credential reaches.
    pub fn all_agent_series(&self) -> Result<Vec<AgentSeries>> {
        self.json(
            reqwest::Method::GET,
            "/v1/agent-series",
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// One series, with its sessions counted by version.
    pub fn agent_series(&self, name: &str) -> Result<AgentSeries> {
        self.json(
            reqwest::Method::GET,
            &series_path(name),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Change a series' switches.
    pub fn update_agent_series(
        &self,
        name: &str,
        switches: &UpdateAgentSeries,
    ) -> Result<AgentSeries> {
        self.json(
            reqwest::Method::PATCH,
            &series_path(name),
            Body::Json(serde_json::to_value(switches).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a series. Refused while a session started from it exists.
    pub fn delete_agent_series(&self, name: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &series_path(name),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Start building a version. It becomes current once ready, if `promote`.
    pub fn publish_agent_version(
        &self,
        series: &str,
        spec: &AgentVersionSpec,
        promote: bool,
    ) -> Result<AgentVersion> {
        let query = if promote { "" } else { "?promote=false" };
        self.json(
            reqwest::Method::POST,
            &format!("{}/versions{query}", series_path(series)),
            Body::Json(serde_json::to_value(spec).map_err(serialize_error)?),
            REQUEST_TIMEOUT,
        )
    }

    /// A series' versions, newest first.
    pub fn agent_versions(&self, series: &str) -> Result<Vec<AgentVersion>> {
        self.pages(&format!("{}/versions", series_path(series)), "")
    }

    /// One version of a series.
    pub fn agent_version(&self, series: &str, version: u64) -> Result<AgentVersion> {
        self.json(
            reqwest::Method::GET,
            &format!("{}/versions/{version}", series_path(series)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Make a ready version the one new sessions start from.
    pub fn promote_agent_version(&self, series: &str, version: u64) -> Result<AgentVersion> {
        self.json(
            reqwest::Method::POST,
            &format!("{}/promote", series_path(series)),
            Body::Json(serde_json::json!({ "version": version })),
            REQUEST_TIMEOUT,
        )
    }

    /// Start a session of a series, from its current version unless `version`
    /// names another. A session of that series already under `name` is returned.
    pub fn start_agent(&self, name: &str, series: &str, version: Option<u64>) -> Result<Agent> {
        let mut body = serde_json::json!({ "name": name, "series": series });
        if let Some(version) = version {
            body["version"] = version.into();
        }
        self.json(
            reqwest::Method::POST,
            "/v1/agents",
            Body::Json(body),
            REQUEST_TIMEOUT,
        )
    }

    /// The sessions this credential reaches, without their turns: those of `series` when given.
    pub fn agents(&self, series: Option<&str>) -> Result<Vec<Agent>> {
        let of = series.map_or(String::new(), |s| format!("&series={}", percent_encode(s)));
        self.pages("/v1/agents", &of)
    }

    /// One session with its turns.
    pub fn agent(&self, name: &str) -> Result<Agent> {
        self.json(
            reqwest::Method::GET,
            &agent_path(name),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Delete a session, its machine and its checkpoints. Refused during a turn.
    pub fn delete_agent(&self, name: &str) -> Result<()> {
        self.empty(
            reqwest::Method::DELETE,
            &agent_path(name),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Start session `new_name` from the state right after `turn`.
    pub fn branch_agent(&self, name: &str, turn: u64, new_name: &str) -> Result<Agent> {
        self.json(
            reqwest::Method::POST,
            &format!("{}/branch", agent_path(name)),
            Body::Json(serde_json::json!({ "turn": turn, "name": new_name })),
            START_TIMEOUT,
        )
    }

    /// Put a session back to the state right after `turn`, losing later turns.
    pub fn rewind_agent(&self, name: &str, turn: u64) -> Result<Agent> {
        self.json(
            reqwest::Method::POST,
            &format!("{}/rewind", agent_path(name)),
            Body::Json(serde_json::json!({ "turn": turn })),
            START_TIMEOUT,
        )
    }

    /// Checkpoint and stop a session's machine. The next turn resumes it.
    pub fn pause_agent(&self, name: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("{}/pause", agent_path(name)),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Start the machine of a paused or stopped session.
    pub fn resume_agent(&self, name: &str) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("{}/resume", agent_path(name)),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Take a session's machine out of management, as a plain machine.
    pub fn detach_agent(&self, name: &str) -> Result<Agent> {
        self.json(
            reqwest::Method::POST,
            &format!("{}/detach", agent_path(name)),
            Body::None,
            REQUEST_TIMEOUT,
        )
    }

    /// Start a turn and return its number. It runs whether or not anyone follows.
    pub fn send_agent_turn(
        &self,
        name: &str,
        prompt: &str,
        timeout_seconds: Option<u64>,
    ) -> Result<u64> {
        #[derive(serde::Deserialize)]
        struct Accepted {
            turn: u64,
        }
        let mut body = serde_json::json!({ "prompt": prompt });
        if let Some(seconds) = timeout_seconds {
            body["timeoutSeconds"] = seconds.into();
        }
        let accepted: Accepted = self.json(
            reqwest::Method::POST,
            &format!("{}/turns", agent_path(name)),
            Body::Json(body),
            START_TIMEOUT,
        )?;
        Ok(accepted.turn)
    }

    /// Stop a running turn, and the machine with it.
    pub fn cancel_agent_turn(&self, name: &str, turn: u64) -> Result<()> {
        self.empty(
            reqwest::Method::POST,
            &format!("{}/turns/{turn}/cancel", agent_path(name)),
            Body::None,
            START_TIMEOUT,
        )
    }

    /// Hand each event of a turn to `on_event` as it arrives, and return the
    /// finished turn. A dropped stream is reopened after the last event seen.
    pub fn follow_agent_turn(
        &self,
        name: &str,
        turn: u64,
        on_event: &mut dyn FnMut(serde_json::Value),
    ) -> Result<AgentTurn> {
        let path = format!("{}/turns/{turn}/events", agent_path(name));
        let mut after = String::new();
        let mut failures = 0;
        loop {
            let failure = match self.send(
                reqwest::Method::GET,
                &format!("{path}{after}"),
                Body::None,
                EVENTS_TIMEOUT,
            ) {
                Ok(response) => {
                    let mut failure = None;
                    // A read error, or a frame cut short, ends this connection only.
                    for frame in SseFrames::new(response).map_while(|frame| frame.ok()) {
                        match frame.kind.as_str() {
                            "event" => match serde_json::from_str(&frame.data) {
                                Ok(event) => on_event(event),
                                Err(_) => break,
                            },
                            "done" => match serde_json::from_str(&frame.data) {
                                Ok(turn) => return Ok(turn),
                                Err(_) => break,
                            },
                            "error" => {
                                failure = Some(Error::new(ErrorKind::Other, frame.data));
                                break;
                            }
                            _ => continue,
                        }
                        after = format!("?after={}", frame.id);
                    }
                    failure
                }
                Err(error)
                    if error.retryable()
                        || matches!(error.kind(), ErrorKind::Connection | ErrorKind::Timeout) =>
                {
                    Some(error)
                }
                Err(error) => return Err(error),
            };
            match failure {
                None => failures = 0,
                Some(error) if failures == REOPEN_ATTEMPTS => return Err(error),
                Some(_) => failures += 1,
            }
            std::thread::sleep(REOPEN_WAIT);
        }
    }
}
