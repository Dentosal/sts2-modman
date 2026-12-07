//! Fetches the mod list from the server and mirrors it into the game's mods folder.
//!
//! Each mod is a zip archive that is unpacked into `<mods_dir>/<mod name>/`.
//! Only folders this client installed itself (recorded in `state.json`) are ever
//! replaced or removed; a pre-existing folder with the same name is left alone,
//! so a mod you are developing locally is never overwritten.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::Cursor,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MAX_MOD_SIZE: u64 = 256 * 1024 * 1024;
const DEFAULT_POLL_MINUTES: u64 = 10;

const CONFIG_TEMPLATE: &str = r#"# sts2-modman client configuration. Re-read on every sync, no restart needed.

# Base URL of the mod server.
server = "https://mods.example.com"

# Your API token (shown at signup, or under "Show token" in the web UI).
token = ""

# Where the game loads mods from. Only needed if the game is not in the
# default Steam library location.
# mods_dir = "/path/to/Slay the Spire 2/mods"

# How often to check for updates.
# poll_minutes = 10
"#;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    server: String,
    token: String,
    mods_dir: Option<PathBuf>,
    poll_minutes: Option<u64>,
}

/// One entry of the server's `GET /api/mods` response.
#[derive(Deserialize)]
struct RemoteMod {
    user: String,
    name: String,
    sha256: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Installed {
    user: String,
    sha256: String,
}

/// Mods this client has installed, keyed by folder (= mod) name.
#[derive(Serialize, Deserialize, Default)]
struct State {
    mods: BTreeMap<String, Installed>,
}

#[derive(Default)]
pub struct Summary {
    up_to_date: usize,
    updated: Vec<String>,
    removed: Vec<String>,
    /// Folders that exist locally but were not installed by this client.
    skipped_local: Vec<String>,
    errors: Vec<String>,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.errors.is_empty() {
            parts.push(format!("{} failed ({})", self.errors.len(), self.errors.join("; ")));
        }
        if !self.updated.is_empty() {
            parts.push(format!("updated {}", self.updated.join(", ")));
        }
        if !self.removed.is_empty() {
            parts.push(format!("removed {}", self.removed.join(", ")));
        }
        if self.up_to_date > 0 {
            parts.push(format!("{} up to date", self.up_to_date));
        }
        if !self.skipped_local.is_empty() {
            parts.push(format!("{} local, left alone", self.skipped_local.len()));
        }
        if parts.is_empty() {
            parts.push("no mods on server".into());
        }
        f.write_str(&parts.join(" · "))
    }
}

fn app_dir() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("no config directory on this platform")?
        .join("sts2-modman"))
}

/// Path of the config file, creating it from a template if it does not exist.
pub fn config_path() -> Result<PathBuf> {
    let dir = app_dir()?;
    let path = dir.join("config.toml");
    if !path.exists() {
        fs::create_dir_all(&dir)?;
        fs::write(&path, CONFIG_TEMPLATE)?;
    }
    Ok(path)
}

fn load_config() -> Result<Config> {
    let path = config_path()?;
    let config: Config = toml::from_str(&fs::read_to_string(&path)?)
        .with_context(|| format!("invalid config {}", path.display()))?;
    if config.token.is_empty() {
        bail!("not configured: set server and token via \"Edit config\"");
    }
    Ok(config)
}

fn default_mods_dir() -> Option<PathBuf> {
    let game = "steamapps/common/Slay the Spire 2";
    if cfg!(target_os = "macos") {
        let steam = dirs::data_dir()?.join("Steam");
        Some(steam.join(game).join("SlayTheSpire2.app/Contents/MacOS/mods"))
    } else if cfg!(windows) {
        Some(PathBuf::from(r"C:\Program Files (x86)\Steam").join(game).join("mods"))
    } else {
        Some(dirs::data_dir()?.join("Steam").join(game).join("mods"))
    }
}

/// The game's mods folder, created if the game is installed but has no mods yet.
pub fn mods_dir() -> Result<PathBuf> {
    resolve_mods_dir(&load_config()?)
}

fn resolve_mods_dir(config: &Config) -> Result<PathBuf> {
    let dir = match &config.mods_dir {
        Some(dir) => dir.clone(),
        None => default_mods_dir().context("cannot guess the mods folder; set mods_dir in the config")?,
    };
    if !dir.is_dir() {
        // Don't create a game directory out of thin air: the parent must exist.
        if !dir.parent().is_some_and(Path::is_dir) {
            bail!("game not found at {}; set mods_dir in the config", dir.display());
        }
        fs::create_dir(&dir)?;
    }
    Ok(dir)
}

/// Same rule the server enforces; re-checked here because the name becomes a path.
fn valid_name(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Unpack `zip` to `<mods_dir>/<name>`, replacing any previous version.
///
/// The new version is fully extracted next to the target before the old one is
/// moved out of the way, so a failure (e.g. files locked by a running game on
/// Windows) leaves the old version in place.
fn install(mods_dir: &Path, name: &str, zip: Vec<u8>) -> Result<()> {
    let target = mods_dir.join(name);
    let staging = mods_dir.join(format!(".modman-new-{name}"));
    let old = mods_dir.join(format!(".modman-old-{name}"));
    remove_dir_if_exists(&staging)?;
    remove_dir_if_exists(&old)?;

    // Accepts both a zip of the mod's files and a zip of a single folder holding them.
    zip::ZipArchive::new(Cursor::new(zip))
        .and_then(|mut archive| archive.extract_unwrapped_root_dir(&staging, zip::read::root_dir_common_filter))
        .context("not a valid zip archive")?;

    let had_old = target.exists();
    if had_old {
        fs::rename(&target, &old).context("cannot replace the installed version (is the game running?)")?;
    }
    if let Err(e) = fs::rename(&staging, &target) {
        if had_old {
            let _ = fs::rename(&old, &target);
        }
        return Err(e).context("cannot move the new version into place");
    }
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

struct Server {
    agent: ureq::Agent,
    base: String,
    auth: String,
}

impl Server {
    fn new(config: &Config) -> Self {
        use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(300)))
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
            base: config.server.trim_end_matches('/').to_string(),
            auth: format!("Bearer {}", config.token),
        }
    }

    fn get(&self, path: &str) -> Result<ureq::Body> {
        let res = self
            .agent
            .get(format!("{}{path}", self.base))
            .header("Authorization", &self.auth)
            .call()
            .map_err(|e| match e {
                ureq::Error::StatusCode(401) => anyhow::anyhow!("server rejected the token"),
                e => anyhow::Error::new(e).context("server request failed"),
            })?;
        Ok(res.into_body())
    }

    fn list(&self) -> Result<Vec<RemoteMod>> {
        Ok(self.get("/api/mods")?.read_json()?)
    }

    fn download(&self, m: &RemoteMod) -> Result<Vec<u8>> {
        let data = self
            .get(&format!("/api/mods/{}/{}", m.user, m.name))?
            .with_config()
            .limit(MAX_MOD_SIZE)
            .read_to_vec()?;
        if hex::encode(Sha256::digest(&data)) != m.sha256 {
            bail!("checksum mismatch");
        }
        Ok(data)
    }
}

/// Run one sync. Returns the status line and how long to wait before the next one.
pub fn run() -> (String, Duration) {
    let poll = |minutes: Option<u64>| {
        Duration::from_secs(60 * minutes.unwrap_or(DEFAULT_POLL_MINUTES).max(1))
    };
    let config = match load_config() {
        Ok(config) => config,
        Err(e) => return (format!("Error: {e:#}"), poll(None)),
    };
    let status = match sync(&config) {
        Ok(summary) => summary.to_string(),
        Err(e) => format!("Error: {e:#}"),
    };
    (status, poll(config.poll_minutes))
}

fn sync(config: &Config) -> Result<Summary> {
    let mods_dir = resolve_mods_dir(config)?;
    let state_path = app_dir()?.join("state.json");
    let mut state: State = match fs::read(&state_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("corrupt state.json")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
        Err(e) => return Err(e).context("cannot read state.json"),
    };
    let save = |state: &State| -> Result<()> {
        fs::write(&state_path, serde_json::to_vec_pretty(state)?).context("cannot write state.json")
    };

    let server = Server::new(config);
    let remote = server.list()?;
    let mut summary = Summary::default();
    let mut seen = BTreeSet::new();

    for m in &remote {
        if !valid_name(&m.name) || !valid_name(&m.user) {
            summary.errors.push(format!("{}: invalid name", m.name));
            continue;
        }
        // Two users can upload mods with the same name, but there is only one
        // folder; the first one in the server's (user-sorted) list wins.
        if !seen.insert(m.name.as_str()) {
            summary.errors.push(format!("{}: also uploaded by {}, ignored", m.name, m.user));
            continue;
        }
        let wanted = Installed { user: m.user.clone(), sha256: m.sha256.clone() };
        let exists = mods_dir.join(&m.name).exists();
        match state.mods.get(&m.name) {
            Some(installed) if *installed == wanted && exists => {
                summary.up_to_date += 1;
                continue;
            }
            None if exists => {
                summary.skipped_local.push(m.name.clone());
                continue;
            }
            _ => {}
        }
        match server.download(m).and_then(|zip| install(&mods_dir, &m.name, zip)) {
            Ok(()) => {
                state.mods.insert(m.name.clone(), wanted);
                save(&state)?;
                summary.updated.push(m.name.clone());
            }
            Err(e) => summary.errors.push(format!("{}: {e:#}", m.name)),
        }
    }

    // Mods we installed that have since been deleted from the server.
    let gone: Vec<String> = state.mods.keys().filter(|name| !seen.contains(name.as_str())).cloned().collect();
    for name in gone {
        match remove_dir_if_exists(&mods_dir.join(&name)) {
            Ok(()) => {
                state.mods.remove(&name);
                save(&state)?;
                summary.removed.push(name);
            }
            Err(e) => summary.errors.push(format!("{name}: {e:#}")),
        }
    }
    Ok(summary)
}
