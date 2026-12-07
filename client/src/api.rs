//! HTTP client for the coordination server.

use std::{collections::BTreeMap, net::IpAddr, time::Duration};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::config::Config;

#[derive(Serialize)]
pub struct Heartbeat<'a> {
    pub public_key: &'a str,
    pub name: &'a str,
    pub port: u16,
    pub local_ip: Option<IpAddr>,
    /// Mods this client can serve right now: name -> sha256 of its copy.
    pub have: BTreeMap<&'a str, &'a str>,
}

/// What the server tells a client about itself in reply to a heartbeat.
#[derive(Deserialize)]
pub struct Me {
    pub id: i64,
    pub username: String,
    pub public_ip: IpAddr,
}

#[derive(Deserialize)]
pub struct RemoteMod {
    pub name: String,
    pub user: String,
    /// Client id of the canonical source, which defines the current version.
    pub host: Option<i64>,
    /// Ids of online clients that hold the current version.
    pub sources: Vec<i64>,
    pub sha256: Option<String>,
    pub size: Option<u64>,
}

#[derive(Deserialize)]
pub struct RemoteClient {
    pub id: i64,
    pub public_key: String,
    pub public_ip: IpAddr,
    pub local_ip: Option<IpAddr>,
    pub port: u16,
}

#[derive(Serialize)]
pub struct Publish<'a> {
    pub client_id: i64,
    pub sha256: &'a str,
    pub size: u64,
    pub version: Option<&'a str>,
}

pub struct Server {
    agent: ureq::Agent,
    base: String,
    auth: String,
}

impl Server {
    pub fn new(config: &Config) -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(30)))
            // Handle error statuses ourselves so the server's message can be shown.
            .http_status_as_error(false)
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .root_certs(RootCerts::PlatformVerifier)
                    .build(),
            )
            .build()
            .new_agent();
        Server {
            agent,
            base: config.server_url().to_string(),
            auth: format!("Bearer {}", config.token),
        }
    }

    fn check(result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<ureq::Body> {
        let mut res = result.context("server request failed")?;
        let status = res.status();
        if status == 401 {
            bail!("server rejected the token");
        }
        if !status.is_success() {
            let message = res.body_mut().read_to_string().unwrap_or_default();
            bail!("server: {} ({status})", message.trim());
        }
        Ok(res.into_body())
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let req = self.agent.get(format!("{}{path}", self.base)).header("Authorization", &self.auth);
        Ok(Self::check(req.call())?.read_json()?)
    }

    fn put(&self, path: &str, body: impl Serialize) -> Result<ureq::Body> {
        let req = self.agent.put(format!("{}{path}", self.base)).header("Authorization", &self.auth);
        Self::check(req.send_json(body))
    }

    pub fn heartbeat(&self, hb: &Heartbeat) -> Result<Me> {
        Ok(self.put("/api/clients", hb)?.read_json()?)
    }

    pub fn mods(&self) -> Result<Vec<RemoteMod>> {
        self.get("/api/mods")
    }

    pub fn clients(&self) -> Result<Vec<RemoteClient>> {
        self.get("/api/clients")
    }

    /// Claim a mod name for this user. Succeeds if they already own it.
    pub fn register(&self, name: &str) -> Result<()> {
        let req = self.agent.put(format!("{}/api/mods/{name}", self.base)).header("Authorization", &self.auth);
        Self::check(req.send_empty())?;
        Ok(())
    }

    pub fn set_host(&self, name: &str, client_id: Option<i64>) -> Result<()> {
        self.put(&format!("/api/mods/{name}/host"), serde_json::json!({ "client_id": client_id }))?;
        Ok(())
    }

    pub fn publish(&self, name: &str, publish: &Publish) -> Result<()> {
        self.put(&format!("/api/mods/{name}/version"), publish)?;
        Ok(())
    }
}
