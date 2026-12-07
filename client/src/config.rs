//! Config file, per-computer key and well-known paths.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

const CONFIG_TEMPLATE: &str = r#"# sts2-modman client configuration. Re-read on every sync, no restart needed
# (except listen_port).

# Base URL of the mod server.
server = "https://mods.example.com"

# Your API token (shown at signup, or under "Show token" in the web UI).
token = ""

# Where the game loads mods from. Only needed if the game is not in the
# default Steam library location.
# mods_dir = "/path/to/Slay the Spire 2/mods"

# TCP port other clients connect to for fetching mods you host. It must be
# reachable from them: forward it on your router unless you share a network.
# listen_port = 47822

# Name shown for this computer in the web UI. Defaults to the hostname.
# name = "desktop"

# How often to contact the server.
# poll_seconds = 60
"#;

const DEFAULT_LISTEN_PORT: u16 = 47822;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: String,
    pub token: String,
    mods_dir: Option<PathBuf>,
    listen_port: Option<u16>,
    name: Option<String>,
    poll_seconds: Option<u64>,
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path()?;
        let config: Config = toml::from_str(&fs::read_to_string(&path)?)
            .with_context(|| format!("invalid config {}", path.display()))?;
        if config.token.is_empty() {
            bail!("not configured: set server and token via \"Edit config\"");
        }
        Ok(config)
    }

    pub fn server_url(&self) -> &str {
        self.server.trim_end_matches('/')
    }

    pub fn listen_port(&self) -> u16 {
        self.listen_port.unwrap_or(DEFAULT_LISTEN_PORT)
    }

    /// The game's mods folder, created if the game is installed but has no mods yet.
    pub fn mods_dir(&self) -> Result<PathBuf> {
        let dir = match &self.mods_dir {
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

    /// Display name of this computer.
    pub fn client_name(&self) -> String {
        let name = self.name.clone().or_else(hostname).unwrap_or_else(|| "unnamed".into());
        name.chars().filter(|c| !c.is_control()).take(64).collect()
    }
}

/// How long to wait between syncs; works without a valid config too.
pub fn poll_interval(config: Option<&Config>) -> Duration {
    Duration::from_secs(config.and_then(|c| c.poll_seconds).unwrap_or(60).max(5))
}

fn hostname() -> Option<String> {
    let out = std::process::Command::new("hostname").output().ok()?;
    let name = String::from_utf8(out.stdout).ok()?;
    let name = name.trim().trim_end_matches(".local");
    (!name.is_empty()).then(|| name.to_string())
}

pub fn app_dir() -> Result<PathBuf> {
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

/// This computer's long-term X25519 key pair. The public half is registered
/// with the server; peers use it to authenticate and encrypt connections.
#[derive(Serialize, Deserialize)]
pub struct Identity {
    #[serde(with = "hex")]
    pub private: Vec<u8>,
    #[serde(with = "hex")]
    pub public: Vec<u8>,
}

impl Identity {
    pub fn load_or_create() -> Result<Identity> {
        let dir = app_dir()?;
        let path = dir.join("identity.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("corrupt identity.json"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let pair = crate::p2p::generate_keypair()?;
                let identity = Identity { private: pair.private, public: pair.public };
                fs::create_dir_all(&dir)?;
                write_private(&path, &serde_json::to_vec_pretty(&identity)?)?;
                Ok(identity)
            }
            Err(e) => Err(e).context("cannot read identity.json"),
        }
    }
}

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(data)?;
    Ok(())
}
