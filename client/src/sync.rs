//! The sync loop: report to the server, publish mods this computer hosts, and
//! fetch everything else from any online computer that has the current version.
//!
//! A mod lives in `<mods_dir>/<mod name>/`. For a mod this client hosts, that
//! folder is the source of truth and is only ever read. For other mods, only
//! folders this client installed itself (recorded in `state.json`) are replaced
//! or removed; a pre-existing folder with the same name is left alone, so a mod
//! you are developing locally is never overwritten.
//!
//! The zip of every mod this client hosts or has downloaded is kept in the
//! cache folder, so the exact bytes can be served on to other clients.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt, fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{Heartbeat, Me, Publish, RemoteClient, RemoteMod, Server};
use crate::config::{self, Config, Identity};
use crate::p2p::{self, Served, Shared};

const MAX_MOD_SIZE: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Installed {
    sha256: String,
}

/// Mods this client has installed from peers, keyed by folder (= mod) name.
#[derive(Serialize, Deserialize, Default)]
struct State {
    mods: BTreeMap<String, Installed>,
}

#[derive(Default)]
struct Summary {
    errors: Vec<String>,
    published: Vec<String>,
    updated: Vec<String>,
    removed: Vec<String>,
    hosting: usize,
    up_to_date: usize,
    /// Mods that cannot be fetched right now: nothing published, or nobody
    /// with the current version is online.
    waiting: Vec<String>,
    /// Folders that exist locally but were not installed by this client.
    skipped_local: usize,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.errors.is_empty() {
            parts.push(format!("{} failed ({})", self.errors.len(), self.errors.join("; ")));
        }
        if !self.published.is_empty() {
            parts.push(format!("published {}", self.published.join(", ")));
        }
        if !self.updated.is_empty() {
            parts.push(format!("updated {}", self.updated.join(", ")));
        }
        if !self.removed.is_empty() {
            parts.push(format!("removed {}", self.removed.join(", ")));
        }
        if self.hosting > 0 {
            parts.push(format!("hosting {}", self.hosting));
        }
        if self.up_to_date > 0 {
            parts.push(format!("{} up to date", self.up_to_date));
        }
        if !self.waiting.is_empty() {
            parts.push(format!("no source online for {}", self.waiting.join(", ")));
        }
        if self.skipped_local > 0 {
            parts.push(format!("{} local, left alone", self.skipped_local));
        }
        if parts.is_empty() {
            parts.push("no mods on server".into());
        }
        f.write_str(&parts.join(" · "))
    }
}

/// Result of one sync, for display.
pub struct Outcome {
    pub status: String,
    pub poll: Duration,
    /// Mods this computer could host, by name, and whether it currently does.
    pub hostable: Vec<(String, bool)>,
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
fn install(mods_dir: &Path, name: &str, zip: &[u8]) -> Result<()> {
    let target = mods_dir.join(name);
    let staging = mods_dir.join(format!(".modman-new-{name}"));
    let old = mods_dir.join(format!(".modman-old-{name}"));
    remove_dir_if_exists(&staging)?;
    remove_dir_if_exists(&old)?;

    zip::ZipArchive::new(Cursor::new(zip))
        .and_then(|mut archive| archive.extract(&staging))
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

/// Relative path (with `/` separators), size and modification time of every
/// file in a mod folder, sorted. Cheap to compute, and changes whenever the
/// folder's content does, so it tells us when the zip must be rebuilt.
type Fingerprint = Vec<(String, u64, SystemTime)>;

fn fingerprint(dir: &Path) -> Result<Fingerprint> {
    fn walk(dir: &Path, prefix: &str, out: &mut Fingerprint) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().context("non-UTF-8 file name")?;
            // Skip .DS_Store and other hidden clutter.
            if name.starts_with('.') {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let meta = fs::metadata(entry.path())?;
            if meta.is_dir() {
                walk(&entry.path(), &format!("{rel}/"), out)?;
            } else {
                out.push((rel, meta.len(), meta.modified()?));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out)?;
    out.sort();
    Ok(out)
}

/// A hosted mod's zip, as written to the cache.
struct Packed {
    sha256: String,
    size: u64,
    version: Option<String>,
}

fn cache_path(cache_dir: &Path, name: &str) -> PathBuf {
    cache_dir.join(format!("{name}.zip"))
}

/// Write via a temporary file so a peer being served never reads half a zip.
fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
}

/// Zip a mod folder into the cache. The output depends only on file names and
/// contents, so the same folder always yields the same hash.
fn pack(dir: &Path, name: &str, files: &Fingerprint, cache_dir: &Path) -> Result<Packed> {
    ensure!(!files.is_empty(), "folder is empty");
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (rel, ..) in files {
        writer.start_file(rel.as_str(), options)?;
        writer.write_all(&fs::read(dir.join(rel))?)?;
    }
    let zip = writer.finish()?.into_inner();
    ensure!(zip.len() as u64 <= MAX_MOD_SIZE, "mod is larger than {} MiB", MAX_MOD_SIZE >> 20);

    // The game's manifest, `<name>.json`, carries the version (after a UTF-8 BOM).
    let version = fs::read_to_string(dir.join(format!("{name}.json")))
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')).ok())
        .and_then(|manifest| Some(manifest.get("version")?.as_str()?.chars().take(64).collect()));

    write_atomic(&cache_path(cache_dir, name), &zip)?;
    Ok(Packed { sha256: hex::encode(Sha256::digest(&zip)), size: zip.len() as u64, version })
}

/// What to offer in the "host" menu: every folder in the mods directory that
/// the user could publish, i.e. whose name is unregistered or registered to
/// them. That leaves out other people's mods synced to this computer. Mods
/// already hosted here are always listed, so they can be unticked even if the
/// folder has gone missing.
fn hostable_mods(mods_dir: &Path, mods: &[RemoteMod], me: &Me) -> Result<Vec<(String, bool)>> {
    let mut hostable = BTreeMap::new();
    for entry in fs::read_dir(mods_dir)?.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !valid_name(&name) || !entry.path().is_dir() {
            continue;
        }
        if mods.iter().find(|m| m.name == name).is_none_or(|m| m.user == me.username) {
            hostable.insert(name, false);
        }
    }
    for m in mods.iter().filter(|m| m.host == Some(me.id)) {
        hostable.insert(m.name.clone(), true);
    }
    Ok(hostable.into_iter().collect())
}

pub struct Syncer {
    identity: Identity,
    public_key: String,
    port: u16,
    shared: Arc<Shared>,
    /// Hosted mods already zipped into the cache, valid until the folder's
    /// fingerprint changes.
    packed: HashMap<String, (Fingerprint, Arc<Packed>)>,
    /// From the last successful heartbeat.
    client_id: Option<i64>,
}

impl Syncer {
    /// Load this computer's identity and start accepting peers.
    pub fn start() -> Result<Syncer> {
        let identity = Identity::load_or_create()?;
        // The port only matters once configured, but the listener must exist
        // before the first heartbeat advertises it.
        let preferred = Config::load().map(|c| c.listen_port()).unwrap_or(0);
        let (listener, port) = p2p::listen(preferred)?;
        let shared = Arc::new(Shared::default());
        {
            let (key, shared) = (identity.private.clone(), shared.clone());
            thread::spawn(move || p2p::serve(listener, key, shared));
        }
        Ok(Syncer {
            public_key: hex::encode(&identity.public),
            identity,
            port,
            shared,
            packed: HashMap::new(),
            client_id: None,
        })
    }

    /// Make this computer the canonical source of a mod in its mods folder,
    /// registering the name for the user if needed; or stop being the source.
    pub fn set_host(&mut self, name: &str, host: bool) -> Result<()> {
        let config = Config::load()?;
        let id = self.client_id.context("not connected to the server yet")?;
        let server = Server::new(&config);
        if host {
            let dir = config.mods_dir()?.join(name);
            ensure!(dir.is_dir(), "cannot host {name}: no folder {}", dir.display());
            server.register(name)?;
        }
        server.set_host(name, host.then_some(id))
    }

    pub fn run(&mut self) -> Outcome {
        let config = Config::load();
        let poll = config::poll_interval(config.as_ref().ok());
        let mut hostable = Vec::new();
        let status = match config.and_then(|config| self.sync(&config, &mut hostable)) {
            Ok(summary) => summary.to_string(),
            Err(e) => format!("Error: {e:#}"),
        };
        Outcome { status, poll, hostable }
    }

    /// Everything this client can serve right now: mods it hosts, plus
    /// downloaded mods whose zip is still in the cache.
    fn servable(&self, state: &State, cache_dir: &Path) -> HashMap<String, Served> {
        let hosted = self.packed.iter().map(|(name, (_, packed))| (name, &packed.sha256));
        let downloaded = state.mods.iter().map(|(name, installed)| (name, &installed.sha256));
        hosted
            .chain(downloaded)
            .map(|(name, sha256)| (name.clone(), Served { sha256: sha256.clone(), path: cache_path(cache_dir, name) }))
            .filter(|(_, served)| served.path.is_file())
            .collect()
    }

    /// Tell the server we are online and what we can serve.
    fn heartbeat(&mut self, server: &Server, config: &Config, servable: &HashMap<String, Served>) -> Result<Me> {
        let me = server.heartbeat(&Heartbeat {
            public_key: &self.public_key,
            name: &config.client_name(),
            port: self.port,
            local_ip: p2p::local_ip(),
            have: servable.iter().map(|(name, served)| (name.as_str(), served.sha256.as_str())).collect(),
        })?;
        self.client_id = Some(me.id);
        Ok(me)
    }

    /// The zip for a hosted mod, rebuilt only if the folder changed.
    fn packed(&mut self, dir: &Path, name: &str, cache_dir: &Path) -> Result<Arc<Packed>> {
        ensure!(dir.is_dir(), "hosted here, but {} is missing", dir.display());
        let files = fingerprint(dir)?;
        if let Some((cached, packed)) = self.packed.get(name)
            && *cached == files
            && cache_path(cache_dir, name).is_file()
        {
            return Ok(packed.clone());
        }
        let packed = Arc::new(pack(dir, name, &files, cache_dir)?);
        self.packed.insert(name.to_string(), (files, packed.clone()));
        Ok(packed)
    }

    /// Download a mod from whichever source answers first with the right bytes.
    fn fetch(&self, m: &RemoteMod, sha256: &str, size: u64, clients: &[RemoteClient], me: &Me) -> Result<Option<Vec<u8>>> {
        ensure!(size <= MAX_MOD_SIZE, "mod is too large ({size} bytes)");
        let mut sources: Vec<&RemoteClient> =
            clients.iter().filter(|c| c.id != me.id && m.sources.contains(&c.id)).collect();
        // Prefer the host; the rest are other clients' downloaded copies.
        sources.sort_by_key(|c| Some(c.id) != m.host);
        let mut last_error = None;
        for source in sources {
            let attempt = hex::decode(&source.public_key).context("bad peer key").and_then(|key| {
                let addrs = p2p::candidate_addrs(source, me.public_ip);
                p2p::fetch(&addrs, &self.identity.private, &key, &m.name, sha256, size)
            });
            match attempt {
                Ok(zip) => return Ok(Some(zip)),
                Err(e) => last_error = Some(e),
            }
        }
        // No error means there was nobody to ask.
        last_error.map_or(Ok(None), Err)
    }

    fn sync(&mut self, config: &Config, hostable: &mut Vec<(String, bool)>) -> Result<Summary> {
        let mods_dir = config.mods_dir()?;
        let cache_dir = config::app_dir()?.join("cache");
        fs::create_dir_all(&cache_dir)?;
        let state_path = config::app_dir()?.join("state.json");
        let mut state: State = match fs::read(&state_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("corrupt state.json")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).context("cannot read state.json"),
        };
        let save = |state: &State| -> Result<()> {
            fs::write(&state_path, serde_json::to_vec_pretty(state)?).context("cannot write state.json")
        };

        let server = Server::new(config);
        let me = self.heartbeat(&server, config, &self.servable(&state, &cache_dir))?;
        let clients = server.clients()?;
        let mods = server.mods()?;
        *self.shared.peers.lock().unwrap() = clients.iter().map(|c| c.public_key.clone()).collect();
        {
            // Hand the listener the current server settings, keeping its rate limit.
            let mut lookup = self.shared.lookup.lock().unwrap();
            let last = lookup.take().and_then(|(_, last)| last);
            *lookup = Some((Server::new(config), last));
        }

        let mut summary = Summary::default();
        let is_hosted_here = |m: &RemoteMod| m.host == Some(me.id);
        *hostable = hostable_mods(&mods_dir, &mods, &me)?;
        let (hosted_here, others): (Vec<_>, Vec<_>) =
            mods.iter().filter(|m| valid_name(&m.name)).partition(|m| is_hosted_here(m));

        // Mods hosted here: publish the folder's current content. Done first so
        // peers are served the new version while our own downloads run.
        let mut hosted = BTreeSet::new();
        for m in hosted_here {
            // The folder is now the source; never treat it as a synced copy again.
            if state.mods.remove(&m.name).is_some() {
                save(&state)?;
            }
            let published = self.packed(&mods_dir.join(&m.name), &m.name, &cache_dir).and_then(|p| {
                if m.sha256.as_deref() != Some(&p.sha256) {
                    server.publish(&m.name, &Publish {
                        client_id: me.id,
                        sha256: &p.sha256,
                        size: p.size,
                        version: p.version.as_deref(),
                    })?;
                    summary.published.push(m.name.clone());
                } else {
                    summary.hosting += 1;
                }
                Ok(())
            });
            match published {
                Ok(()) => drop(hosted.insert(m.name.as_str())),
                Err(e) => summary.errors.push(format!("{}: {e:#}", m.name)),
            }
        }
        self.packed.retain(|name, _| hosted.contains(name.as_str()));
        *self.shared.served.lock().unwrap() = self.servable(&state, &cache_dir);

        // Everything else: fetch if our copy is missing or stale.
        for m in others {
            let installed = state.mods.get(&m.name);
            let exists = mods_dir.join(&m.name).exists();
            if installed.is_none() && exists {
                summary.skipped_local += 1;
                continue;
            }
            let (Some(sha256), Some(size)) = (&m.sha256, m.size) else {
                summary.waiting.push(m.name.clone());
                continue;
            };
            if exists && installed.is_some_and(|i| i.sha256 == *sha256) {
                summary.up_to_date += 1;
                continue;
            }
            let fetched = self.fetch(m, sha256, size, &clients, &me).and_then(|zip| {
                let Some(zip) = zip else { return Ok(false) };
                install(&mods_dir, &m.name, &zip)?;
                // Keep the zip so this client can pass the mod on. Failing to
                // only costs the group a source, so the install still counts.
                let cached = cache_path(&cache_dir, &m.name);
                if write_atomic(&cached, &zip).is_err() {
                    // Never leave an older zip behind under the new hash.
                    let _ = fs::remove_file(&cached);
                }
                Ok(true)
            });
            match fetched {
                Ok(true) => {
                    state.mods.insert(m.name.clone(), Installed { sha256: sha256.clone() });
                    save(&state)?;
                    summary.updated.push(m.name.clone());
                }
                Ok(false) => summary.waiting.push(m.name.clone()),
                Err(e) => summary.errors.push(format!("{}: {e:#}", m.name)),
            }
        }

        // Mods we installed that have since been deleted from the server.
        let listed: BTreeSet<&str> = mods.iter().map(|m| m.name.as_str()).collect();
        let gone: Vec<String> = state.mods.keys().filter(|name| !listed.contains(name.as_str())).cloned().collect();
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

        // Serve what we now hold, and drop cached zips nothing refers to any more.
        let servable = self.servable(&state, &cache_dir);
        for entry in fs::read_dir(&cache_dir)?.flatten() {
            let path = entry.path();
            let known = path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|name| servable.contains_key(name));
            if !known || path.extension().is_none_or(|ext| ext != "zip") {
                let _ = fs::remove_file(&path);
            }
        }
        *self.shared.served.lock().unwrap() = servable;
        Ok(summary)
    }
}

/// The game's mods folder according to the current config.
pub fn mods_dir() -> Result<PathBuf> {
    Config::load()?.mods_dir()
}

/// Base URL of the server according to the current config.
pub fn server_url() -> Result<String> {
    let config = Config::load()?;
    if !config.server.starts_with("http://") && !config.server.starts_with("https://") {
        bail!("server in the config is not an http(s) URL");
    }
    Ok(config.server_url().to_string())
}
