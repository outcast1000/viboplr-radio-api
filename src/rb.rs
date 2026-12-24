//! Radio Browser API client. Tries each configured server in turn.

use serde::Deserialize;

use crate::metrics::Meter;

#[derive(Debug, Clone, Deserialize)]
pub struct RbStation {
    pub stationuuid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub url_resolved: String,
    pub homepage: Option<String>,
    pub favicon: Option<String>,
    pub countrycode: Option<String>,
    pub codec: Option<String>,
    pub bitrate: Option<i64>,
    pub tags: Option<String>,
}

impl RbStation {
    pub fn stream_url(&self) -> &str {
        if self.url_resolved.trim().is_empty() { self.url.trim() } else { self.url_resolved.trim() }
    }
}

pub struct Rb {
    client: reqwest::Client,
    servers: Vec<String>,
    /// Bytes received from Radio Browser (response bodies).
    pub bytes: Meter,
}

impl Rb {
    pub fn new(client: reqwest::Client, servers: Vec<String>) -> Self {
        Rb { client, servers, bytes: Meter::default() }
    }

    async fn get(&self, path: &str) -> Result<Vec<RbStation>, String> {
        let mut last = String::from("no Radio Browser server configured");
        // Start at a random server to spread the load.
        let n = self.servers.len();
        let off = if n > 0 { fastrand::usize(..n) } else { 0 };
        for i in 0..n {
            let base = &self.servers[(off + i) % n];
            match self.client.get(format!("{base}{path}")).send().await {
                Ok(r) if r.status().is_success() => match r.bytes().await {
                    Ok(body) => {
                        self.bytes.add(body.len() as u64, crate::now_ts());
                        match serde_json::from_slice::<Vec<RbStation>>(&body) {
                            Ok(v) => return Ok(v),
                            Err(e) => last = format!("{base}: {e}"),
                        }
                    }
                    Err(e) => last = format!("{base}: {e}"),
                },
                Ok(r) => last = format!("{base}: http {}", r.status()),
                Err(e) => last = format!("{base}: {e}"),
            }
        }
        Err(last)
    }

    pub async fn top(&self, n: usize) -> Result<Vec<RbStation>, String> {
        self.get(&format!("/json/stations/topclick/{n}?hidebroken=true")).await
    }

    pub async fn by_uuid(&self, uuid: &str) -> Result<Option<RbStation>, String> {
        Ok(self.get(&format!("/json/stations/byuuid/{uuid}")).await?.into_iter().next())
    }
}
