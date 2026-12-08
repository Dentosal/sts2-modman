//! Config file, per-account keys and well-known paths.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CONFIG_TEMPLATE: &str = r#"# sts2-modman client configuration. Changes apply without a restart, except
# for listen_port.

# Base URL of the mod server, and your API token. The easy way to set both:
# press "Copy client config" in the web UI, then choose "Apply config from
# clipboard" in the tray menu.
server = "https://mods.example.com"
token = ""

# Where the game loads mods from. Only needed if the game is not in the
# default Steam library location.
# mods_dir = "/path/to/Slay the Spire 2/mods"

# TCP port other clients connect to for fetching mods you host. It must be
# reachable from them: forward it on your router unless you share a network.
# listen_port = 47822

# Name shown for this computer in the web UI. Defaults to the hostname.
# name = "desktop"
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
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = config_path()?;
        let config: Config = toml::from_str(&fs::read_to_string(&path)?)
            .with_context(|| format!("invalid config {}", path.display()))?;
        if config.token.is_empty() {
            bail!("not configured: copy the client config in the web UI, then choose \"Apply config from clipboard\"");
        }
        Ok(config)
    }

    pub fn server_url(&self) -> &str {
        self.server.trim_end_matches('/')
    }

    /// Names the account this config signs in to, without giving the token
    /// away: it becomes a file name.
    pub fn account(&self) -> String {
        let digest = Sha256::digest(format!("{}\n{}", self.server_url(), self.token));
        hex::encode(&digest[..8])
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

/// Asked of the system once: the name is sent with every announcement.
fn hostname() -> Option<String> {
    static NAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let mut command = std::process::Command::new("hostname");
        // The client has no console on Windows, so one would be opened for
        // the command, and flash on screen.
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000); // CREATE_NO_WINDOW
        let out = command.output().ok()?;
        let name = String::from_utf8(out.stdout).ok()?;
        let name = name.trim().trim_end_matches(".local");
        (!name.is_empty()).then(|| name.to_string())
    })
    .clone()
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

/// The server URL and token, as copied by the web UI's "Copy client config" button.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pasted {
    server: String,
    token: String,
}

/// Set `server` and `token` in the config text from a pasted snippet, leaving
/// every other setting and comment as it is.
fn merge_pasted(config: &str, pasted: &str) -> Result<String> {
    let pasted = toml::from_str::<Pasted>(pasted)
        .ok()
        .filter(|p| p.server.starts_with("http://") || p.server.starts_with("https://"))
        .filter(|p| !p.token.is_empty() && p.token.bytes().all(|b| b.is_ascii_alphanumeric()))
        .context("the clipboard does not hold a config copied from the web UI")?;
    let mut doc: toml_edit::DocumentMut = config.parse().context("the existing config is not valid TOML")?;
    for (key, new) in [("server", pasted.server), ("token", pasted.token)] {
        let mut new = toml_edit::Value::from(new);
        // Carry over spacing and any trailing comment of the value being replaced.
        if let Some(old) = doc.get(key).and_then(|item| item.as_value()) {
            *new.decor_mut() = old.decor().clone();
        }
        doc[key] = toml_edit::Item::Value(new);
    }
    Ok(doc.to_string())
}

/// Take the server URL and token from the clipboard and save them to the config file.
pub fn apply_clipboard() -> Result<()> {
    let text = arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .context("the clipboard holds no text")?;
    let path = config_path()?;
    let merged = merge_pasted(&fs::read_to_string(&path)?, &text)?;
    fs::write(&path, merged)?;
    Ok(())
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

/// A long-term X25519 key pair. The public half is registered with the
/// server; peers use it to authenticate and encrypt connections.
///
/// The server ties a key to the user who registered it, so this computer
/// keeps one pair per account, in `identities/`. Before that it had a single
/// pair, in `identity.json`, which goes to whichever account it turns out to
/// be registered to.
#[derive(Serialize, Deserialize)]
pub struct Identity {
    #[serde(with = "hex")]
    pub private: Vec<u8>,
    #[serde(with = "hex")]
    pub public: Vec<u8>,
}

impl Identity {
    fn path(account: &str) -> Result<PathBuf> {
        Ok(app_dir()?.join("identities").join(format!("{account}.json")))
    }

    fn legacy_path() -> Result<PathBuf> {
        Ok(app_dir()?.join("identity.json"))
    }

    fn read(path: &Path) -> Result<Option<Identity>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).with_context(|| format!("corrupt {}", path.display()))?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// The key pair to use for `account`, and whether it is known to be that
    /// account's. If not, it is the single pair from before: try it, then
    /// either [`adopt`](Self::adopt) it or [`create`](Self::create) another.
    pub fn load(account: &str) -> Result<(Identity, bool)> {
        if let Some(identity) = Self::read(&Self::path(account)?)? {
            return Ok((identity, true));
        }
        match Self::read(&Self::legacy_path()?)? {
            Some(identity) => Ok((identity, false)),
            None => Ok((Self::create(account)?, true)),
        }
    }

    /// Make a new key pair for `account`, replacing any it had.
    pub fn create(account: &str) -> Result<Identity> {
        let pair = crate::p2p::generate_keypair()?;
        let identity = Identity { private: pair.private, public: pair.public };
        let path = Self::path(account)?;
        fs::create_dir_all(path.parent().context("no parent")?)?;
        let _ = fs::remove_file(&path);
        write_private(&path, &serde_json::to_vec_pretty(&identity)?)?;
        Ok(identity)
    }

    /// The single key pair from before turned out to be `account`'s: file it as such.
    pub fn adopt(account: &str) -> Result<()> {
        let path = Self::path(account)?;
        fs::create_dir_all(path.parent().context("no parent")?)?;
        fs::rename(Self::legacy_path()?, path).context("cannot move identity.json")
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

#[cfg(test)]
mod tests {
    use super::*;

    const PASTED: &str = "server = \"https://mods.test\"\ntoken = \"abc123\"\n";

    #[test]
    fn pasting_into_the_template_yields_a_working_config() {
        let merged = merge_pasted(CONFIG_TEMPLATE, PASTED).unwrap();
        let config: Config = toml::from_str(&merged).unwrap();
        assert_eq!((config.server.as_str(), config.token.as_str()), ("https://mods.test", "abc123"));
        // Nothing but the two values changed.
        let expected = CONFIG_TEMPLATE
            .replace("\"https://mods.example.com\"", "\"https://mods.test\"")
            .replace("token = \"\"", "token = \"abc123\"");
        assert_eq!(merged, expected);
    }

    #[test]
    fn pasting_keeps_other_settings_and_adds_missing_keys() {
        let existing = "# mine\nmods_dir = \"/games/mods\"\ntoken = \"old\" # note\n";
        let merged = merge_pasted(existing, PASTED).unwrap();
        assert!(merged.contains("# mine\nmods_dir = \"/games/mods\"\n"), "{merged}");
        assert!(merged.contains("token = \"abc123\" # note"), "{merged}");
        assert!(merged.contains("server = \"https://mods.test\""), "{merged}");
    }

    #[test]
    fn unrelated_clipboard_content_is_rejected() {
        for text in [
            "",
            "hello world",
            "server = \"https://mods.test\"",
            "server = \"ftp://mods.test\"\ntoken = \"abc\"",
            "server = \"https://mods.test\"\ntoken = \"a b\"",
            "server = \"https://mods.test\"\ntoken = \"abc\"\nmods_dir = \"/\"",
        ] {
            assert!(merge_pasted(CONFIG_TEMPLATE, text).is_err(), "{text:?}");
        }
    }
}
