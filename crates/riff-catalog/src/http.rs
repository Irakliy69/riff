use crate::{Error, wire::Raw};
use std::time::{Duration, Instant};
use ureq::Agent;
use url::Url;

/// A full page of 100 tracks is about 250 KiB.
pub(crate) const MAX_BODY: u64 = 2 * 1024 * 1024;

/// Lives for one call, so nothing (including idle sockets) outlasts it.
pub(crate) struct Client {
    agent: Agent,
    base: Url,
    deadline: Instant,
}

impl Client {
    pub fn new(base: &str, https_only: bool, budget: Duration) -> Self {
        let config = Agent::config_builder()
            .https_only(https_only)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_connections(1)
            .max_idle_connections_per_host(1)
            .input_buffer_size(32 * 1024)
            .output_buffer_size(8 * 1024)
            .max_response_header_size(32 * 1024)
            .user_agent("Riff")
            .accept("application/json")
            .build();
        Self {
            agent: Agent::new_with_config(config),
            base: Url::parse(base).expect("constant API address"),
            deadline: Instant::now() + budget,
        }
    }

    /// Same connection, but never later than the original deadline.
    pub fn capped(&self, budget: Duration) -> Self {
        Self {
            agent: self.agent.clone(),
            base: self.base.clone(),
            deadline: self.deadline.min(Instant::now() + budget),
        }
    }

    /// Addresses are always built here; links found in responses are never followed.
    pub fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Url {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .expect("API address has a path")
            .clear()
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        url
    }

    pub fn get(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Raw, Error> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Timeout);
        }
        let mut response = self
            .agent
            .get(self.url(path, query).as_str())
            .config()
            .timeout_global(Some(left))
            .build()
            .call()
            .map_err(failure)?;
        match response.status().as_u16() {
            200 => {}
            404 => return Err(Error::NotFound),
            401 | 403 => return Err(Error::Private),
            429 => return Err(Error::RateLimited),
            code => return Err(Error::Http(code)),
        }
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_vec()
            .map_err(failure)?;
        Raw::parse(&body)
    }
}

fn failure(error: ureq::Error) -> Error {
    match error {
        ureq::Error::Timeout(_) => Error::Timeout,
        ureq::Error::Io(e) if e.kind() == std::io::ErrorKind::TimedOut => Error::Timeout,
        ureq::Error::BodyExceedsLimit(_) | ureq::Error::LargeResponseHeader(..) => Error::TooLarge,
        other => Error::Network(other.to_string()),
    }
}
