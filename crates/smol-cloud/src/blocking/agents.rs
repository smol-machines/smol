//! Managed agents: series and their versions.

use super::*;
use crate::types::{
    AgentSeries, AgentVersion, AgentVersionSpec, CreateAgentSeries, UpdateAgentSeries,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<u64>,
}

fn series_path(name: &str) -> String {
    format!("/v1/agent-series/{}", percent_encode(name))
}

impl Client {
    /// Every item of a paged list.
    fn pages<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>> {
        let mut items = Vec::new();
        let mut after = String::new();
        loop {
            let page: Page<T> = self.json(
                reqwest::Method::GET,
                &format!("{path}?limit=100{after}"),
                Body::None,
                REQUEST_TIMEOUT,
            )?;
            items.extend(page.items);
            let Some(cursor) = page.next_cursor else {
                return Ok(items);
            };
            after = format!("&after={cursor}");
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
        self.pages(&format!("{}/versions", series_path(series)))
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
}
