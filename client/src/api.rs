//! HTTP client for the server.

use std::{collections::BTreeMap, io::Read, time::Duration};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::config::Config;

#[derive(Serialize)]
pub struct Announce<'a> {
    pub key: &'a str,
    pub name: &'a str,
    /// Mods this client holds right now: name -> sha256 of its copy.
    pub have: &'a BTreeMap<String, String>,
}

/// What the server tells a client about itself in reply to an announcement.
#[derive(Deserialize)]
pub struct Me {
    pub id: i64,
    pub username: String,
}

#[derive(Deserialize)]
pub struct RemoteMod {
    pub name: String,
    pub user: String,
    /// Client id of the computer that publishes the mod.
    pub host: Option<i64>,
    /// Hash and size of the zip the server holds; none until first published.
    pub sha256: Option<String>,
    pub size: Option<u64>,
}

/// A client executable the server offers for download.
#[derive(Deserialize)]
pub struct ClientBuild {
    pub platform: String,
    pub sha256: String,
    pub size: u64,
}

pub struct Server {
    agent: ureq::Agent,
    base: String,
    auth: String,
}

impl Server {
    /// For ordinary, short requests.
    pub fn new(config: &Config) -> Self {
        Self::with_timeouts(config, Some(Duration::from_secs(30)))
    }

    /// For sending or fetching a mod or a client build, which are much larger
    /// than anything else exchanged with the server.
    pub fn for_transfer(config: &Config) -> Self {
        Self::with_timeouts(config, Some(Duration::from_secs(15 * 60)))
    }

    /// For [`Server::hold_presence`], which stays open indefinitely. The
    /// server sends a keep-alive every 15 seconds, so a link that stays silent
    /// for much longer than that is dead.
    pub fn for_presence(config: &Config) -> Self {
        Self::with_timeouts(config, None)
    }

    fn with_timeouts(config: &Config, total: Option<Duration>) -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let agent = ureq::Agent::config_builder()
            .timeout_global(total)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_per_read(Some(Duration::from_secs(45)))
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

    /// Register this client, or update its name and which mods it holds.
    /// `None` if the key is registered to another user.
    pub fn announce(&self, announce: &Announce) -> Result<Option<Me>> {
        let req = self.agent.put(format!("{}/api/clients", self.base)).header("Authorization", &self.auth);
        let result = req.send_json(announce);
        if result.as_ref().is_ok_and(|res| res.status() == 409) {
            return Ok(None);
        }
        Ok(Some(Self::check(result)?.read_json()?))
    }

    /// Show as online by keeping a connection to the server open. Blocks until
    /// the connection ends, or `keep_going` (asked at every keep-alive, so
    /// about four times a minute) says to stop.
    pub fn hold_presence(&self, client_id: i64, keep_going: impl Fn() -> bool) -> Result<()> {
        let req = self
            .agent
            .get(format!("{}/api/clients/{client_id}/presence", self.base))
            .header("Authorization", &self.auth);
        let mut stream = Self::check(req.call())?.into_reader();
        let mut buf = [0u8; 256];
        while keep_going() {
            if stream.read(&mut buf).context("connection to the server was lost")? == 0 {
                bail!("the server closed the connection");
            }
        }
        Ok(())
    }

    pub fn mods(&self) -> Result<Vec<RemoteMod>> {
        self.get("/api/mods")
    }

    pub fn client_builds(&self) -> Result<Vec<ClientBuild>> {
        self.get("/api/client-builds")
    }

    /// The executable of the client build for `platform`. `progress` is told
    /// how many bytes have arrived, as they do.
    pub fn download_client_build(&self, platform: &str, size: u64, progress: &dyn Fn(u64)) -> Result<Vec<u8>> {
        let req = self
            .agent
            .get(format!("{}/api/client-builds/{platform}", self.base))
            .header("Authorization", &self.auth);
        read_counting(Self::check(req.call())?, size, progress)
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

    /// Publish `zip`, whose hash is `sha256`, as the current version of a mod
    /// that the client `client_id` hosts. `progress` is told how many bytes
    /// have been sent, as they go.
    pub fn upload_mod(
        &self,
        name: &str,
        client_id: i64,
        sha256: &str,
        version: Option<&str>,
        zip: &[u8],
        progress: &dyn Fn(u64),
    ) -> Result<()> {
        let mut req = self
            .agent
            .put(format!("{}/api/mods/{name}/zip", self.base))
            .header("Authorization", &self.auth)
            .header("Content-Type", "application/zip")
            // Sent as it is read, which would otherwise make it chunked.
            .header("Content-Length", zip.len().to_string())
            .query("client_id", client_id.to_string())
            .query("sha256", sha256);
        if let Some(version) = version {
            req = req.query("version", version);
        }
        let mut body = Counting { data: zip, sent: 0, progress };
        Self::check(req.send(ureq::SendBody::from_reader(&mut body)))?;
        Ok(())
    }

    /// The zip of a mod's current version, provided that is still `sha256`.
    /// Checking that the bytes match the hash is left to the caller.
    /// `progress` is told how many bytes have arrived, as they do.
    pub fn download_mod(&self, name: &str, sha256: &str, size: u64, progress: &dyn Fn(u64)) -> Result<Vec<u8>> {
        let req = self
            .agent
            .get(format!("{}/api/mods/{name}/zip", self.base))
            .header("Authorization", &self.auth)
            .query("sha256", sha256);
        read_counting(Self::check(req.call())?, size, progress)
    }
}

/// Pieces a transfer is counted in.
const PIECE: usize = 64 * 1024;

/// Read a response body of at most `size` bytes, telling `progress` the
/// number read so far after every piece.
fn read_counting(mut body: ureq::Body, size: u64, progress: &dyn Fn(u64)) -> Result<Vec<u8>> {
    let mut reader = body.with_config().limit(size).reader();
    let mut data = Vec::with_capacity(size as usize);
    let mut piece = vec![0u8; PIECE];
    loop {
        let n = reader.read(&mut piece)?;
        if n == 0 {
            return Ok(data);
        }
        data.extend_from_slice(&piece[..n]);
        progress(data.len() as u64);
    }
}

/// A request body that reports how much of it has been sent.
struct Counting<'a> {
    data: &'a [u8],
    sent: usize,
    progress: &'a dyn Fn(u64),
}

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rest = &self.data[self.sent..];
        let n = rest.len().min(buf.len()).min(PIECE);
        buf[..n].copy_from_slice(&rest[..n]);
        self.sent += n;
        if n > 0 {
            (self.progress)(self.sent as u64);
        }
        Ok(n)
    }
}
