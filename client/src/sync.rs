//! Syncing: compare this computer's mods with what the server lists, publish
//! mods this computer hosts, and fetch everything else from any online
//! computer that has the current version.
//!
//! Nothing here runs on a timer. Mods hosted here are published at startup
//! and whenever their folder changes on disk. A check (which changes nothing
//! and only reports what a sync would do) runs when the tray icon is used;
//! fetching happens only when the user asks. Meanwhile a background
//! connection to the server keeps this client listed as online so peers can
//! fetch from it.
//!
//! Each client chooses which mods it wants: only mods it is subscribed to are
//! downloaded, and a downloaded mod it unsubscribes from is removed again.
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
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    thread,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{Announce, Me, Publish, RemoteClient, RemoteMod, Server};
use crate::config::{self, Config, Identity};
use crate::p2p::{self, Served, Shared};
use crate::update;
use crate::watch::Watcher;

const MAX_MOD_SIZE: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Installed {
    sha256: String,
}

/// A mod hosted here, as last zipped into the cache.
#[derive(Serialize, Deserialize)]
struct Packed {
    sha256: String,
    size: u64,
    version: Option<String>,
    /// The folder's fingerprint when it was zipped; a different one now means
    /// the folder has changes that are not in the zip.
    files: Fingerprint,
}

/// What this client remembers between runs, keyed by folder (= mod) name.
#[derive(Serialize, Deserialize, Default)]
struct State {
    /// Mods installed from peers.
    mods: BTreeMap<String, Installed>,
    /// Mods hosted here.
    #[serde(default)]
    hosted: BTreeMap<String, Packed>,
    /// Mods this client wants to receive. Absent in state written before
    /// subscriptions existed, when every mod was downloaded.
    #[serde(default)]
    subscribed: Option<BTreeSet<String>>,
}

impl State {
    fn load() -> Result<(PathBuf, State)> {
        let path = config::app_dir()?.join("state.json");
        let mut state: State = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("corrupt state.json")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e).context("cannot read state.json"),
        };
        // Coming from a version without subscriptions, keep what is installed.
        if state.subscribed.is_none() {
            state.subscribed = Some(state.mods.keys().cloned().collect());
        }
        Ok((path, state))
    }

    fn save(&self, path: &Path) -> Result<()> {
        fs::write(path, serde_json::to_vec_pretty(self)?).context("cannot write state.json")
    }

    fn is_subscribed(&self, name: &str) -> bool {
        self.subscribed.as_ref().is_some_and(|s| s.contains(name))
    }
}

/// How much a run is allowed to change.
#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    /// Only look, and report what a sync would do.
    Check,
    /// Also publish the current content of mods hosted here.
    Publish,
    /// Also download updates and remove mods deleted from the server.
    Full,
}

#[derive(Default)]
struct Summary {
    errors: Vec<String>,
    // What a sync would do but this run, by its mode, did not.
    /// Mods with a newer version to download.
    available: Vec<String>,
    /// Hosted mods whose folder differs from what is published.
    unpublished: Vec<String>,
    /// Installed mods that were deleted from the server.
    obsolete: Vec<String>,
    /// Installed mods this client has unsubscribed from, to be removed.
    unwanted: Vec<String>,
    // What this run did.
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
    /// Mods on the server this client has not subscribed to.
    not_subscribed: usize,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.errors.is_empty() {
            parts.push(format!("{} failed ({})", self.errors.len(), self.errors.join("; ")));
        }
        if !self.available.is_empty() {
            parts.push(format!("update available for {}", self.available.join(", ")));
        }
        if !self.unpublished.is_empty() {
            parts.push(format!("unpublished changes in {}", self.unpublished.join(", ")));
        }
        if !self.obsolete.is_empty() {
            parts.push(format!("deleted on server: {}", self.obsolete.join(", ")));
        }
        if !self.unwanted.is_empty() {
            parts.push(format!("unsubscribed, to remove: {}", self.unwanted.join(", ")));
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
        if self.not_subscribed > 0 {
            parts.push(format!("{} not subscribed", self.not_subscribed));
        }
        if parts.is_empty() {
            parts.push("no mods on server".into());
        }
        f.write_str(&parts.join(" · "))
    }
}

impl Summary {
    /// Number of things a sync would still do.
    fn pending(&self) -> usize {
        self.available.len() + self.unpublished.len() + self.obsolete.len() + self.unwanted.len()
    }
}

/// A mod offered as a tickable entry in a menu.
pub struct Choice {
    pub name: String,
    pub label: String,
    pub ticked: bool,
}

/// Result of one run, for display.
#[derive(Default)]
pub struct Outcome {
    pub status: String,
    /// Number of things "Sync now" would do: updates to install, changes to
    /// publish, deleted or unsubscribed mods to remove.
    pub pending: usize,
    /// Mods this computer could host, and whether it currently does.
    pub hostable: Vec<Choice>,
    /// Other people's mods (and this user's, hosted elsewhere), and whether
    /// this client is subscribed to each.
    pub subscribable: Vec<Choice>,
    /// The server offers a different build of this program.
    pub client_update: bool,
    /// An update was installed: the program should start itself again.
    pub restart: bool,
}

const RECONNECT_DELAY: Duration = Duration::from_secs(5);

/// The key pair this client currently presents to the server and to peers.
struct Key {
    /// [`Config::account`] of the account it is used for.
    account: String,
    identity: Identity,
    /// Saved as this account's, rather than the pair from before accounts
    /// had their own, which is only being tried.
    confirmed: bool,
}

impl Key {
    fn public(&self) -> String {
        hex::encode(&self.identity.public)
    }
}

/// Registers this client with the server. Shared by the sync worker and the
/// thread that keeps the client online.
#[derive(Clone)]
struct Announcer {
    /// The key pair in use, once the config has said which account to be.
    key: Arc<Mutex<Option<Key>>>,
    port: u16,
    shared: Arc<Shared>,
    /// Id the server gave this client in the latest announcement, 0 before the first.
    client_id: Arc<AtomicI64>,
}

impl Announcer {
    /// Tell the server our address and what we can serve right now.
    fn announce(&self, server: &Server, config: &Config) -> Result<Me> {
        let have: BTreeMap<String, String> = {
            let served = self.shared.served.lock().unwrap();
            served.iter().map(|(name, served)| (name.clone(), served.sha256.clone())).collect()
        };
        let account = config.account();
        let announce = |public_key: &str| {
            server.announce(&Announce {
                public_key,
                name: &config.client_name(),
                port: self.port,
                local_ip: p2p::local_ip(),
                have: have.iter().map(|(name, sha256)| (name.as_str(), sha256.as_str())).collect(),
            })
        };
        let mut public_key = self.public_key(&account)?;
        let me = match announce(&public_key)? {
            Some(me) => me,
            None => {
                // The key is another user's: the config has changed accounts
                // since it was registered. This account gets its own.
                public_key = self.replace_key(&account, &public_key)?;
                announce(&public_key)?.context("server: public key is registered to another user")?
            }
        };
        self.confirm_key(&account, &public_key)?;
        self.client_id.store(me.id, Ordering::Relaxed);
        Ok(me)
    }

    /// The public key to announce as `account`, switching key pairs if the
    /// config has changed accounts.
    fn public_key(&self, account: &str) -> Result<String> {
        let mut key = self.key.lock().unwrap();
        if key.as_ref().is_none_or(|key| key.account != account) {
            let (identity, confirmed) = Identity::load(account)?;
            *key = Some(Key { account: account.to_string(), identity, confirmed });
        }
        Ok(key.as_ref().map(Key::public).unwrap_or_default())
    }

    /// Give `account` a new key pair in place of `taken`, which the server
    /// refused, and return its public key. Both threads that announce may be
    /// refused at once; the second one gets the first one's new key.
    fn replace_key(&self, account: &str, taken: &str) -> Result<String> {
        let mut key = self.key.lock().unwrap();
        if key.as_ref().is_none_or(|key| key.account != account || key.public() == taken) {
            let identity = Identity::create(account)?;
            *key = Some(Key { account: account.to_string(), identity, confirmed: true });
        }
        Ok(key.as_ref().map(Key::public).unwrap_or_default())
    }

    /// The server accepted `public_key` for `account`: if that was the pair
    /// from before accounts had their own, it is this account's from now on.
    fn confirm_key(&self, account: &str, public_key: &str) -> Result<()> {
        let mut key = self.key.lock().unwrap();
        if let Some(key) = key.as_mut().filter(|key| !key.confirmed && key.account == account && key.public() == public_key) {
            Identity::adopt(account)?;
            key.confirmed = true;
        }
        Ok(())
    }

    fn private_key(&self) -> Option<Vec<u8>> {
        self.key.lock().unwrap().as_ref().map(|key| key.identity.private.clone())
    }

    /// Keep this client listed as online, forever: hold a connection to the
    /// server open, and re-establish it whenever it drops or stops matching
    /// the config.
    fn stay_online(self) {
        loop {
            let _ = (|| {
                let config = Config::load()?;
                let server = Server::for_presence(&config);
                let me = self.announce(&server, &config)?;
                server.hold_presence(me.id, || {
                    // Reconnect if the user switched server or account, or if the
                    // server gave us a new id (after being removed in the web UI).
                    self.client_id.load(Ordering::Relaxed) == me.id
                        && Config::load().is_ok_and(|now| now.server == config.server && now.token == config.token)
                })
            })();
            thread::sleep(RECONNECT_DELAY);
        }
    }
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
fn pack(dir: &Path, name: &str, files: Fingerprint, cache_dir: &Path) -> Result<Packed> {
    ensure!(!files.is_empty(), "folder is empty");
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default())
        .unix_permissions(0o644);
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (rel, ..) in &files {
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
    Ok(Packed { sha256: hex::encode(Sha256::digest(&zip)), size: zip.len() as u64, version, files })
}

/// What to offer in the "host" menu: every folder in the mods directory that
/// the user could publish, i.e. whose name is unregistered or registered to
/// them. That leaves out other people's mods synced to this computer. Mods
/// already hosted here are always listed, so they can be unticked even if the
/// folder has gone missing.
fn hostable_mods(mods_dir: &Path, mods: &[RemoteMod], me: &Me) -> Result<Vec<Choice>> {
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
    Ok(hostable.into_iter().map(|(name, ticked)| Choice { label: name.clone(), name, ticked }).collect())
}

pub struct Syncer {
    announcer: Announcer,
    shared: Arc<Shared>,
    /// Reports changes to the folders of mods hosted here.
    watcher: Watcher,
}

impl Syncer {
    /// Start accepting peers, and go online.
    /// `on_hosted_change` is called, from another thread, when the folder of a
    /// mod hosted here has changed and should be published.
    pub fn start(on_hosted_change: impl Fn() + Send + 'static) -> Result<Syncer> {
        // The port only matters once configured, but the listener must exist
        // before the first announcement advertises it.
        let preferred = Config::load().map(|c| c.listen_port()).unwrap_or(0);
        let (listener, port) = p2p::listen(preferred)?;
        let shared = Arc::new(Shared::default());
        let announcer = Announcer {
            key: Arc::default(),
            port,
            shared: shared.clone(),
            client_id: Arc::default(),
        };
        {
            let (announcer, shared) = (announcer.clone(), shared.clone());
            thread::spawn(move || p2p::serve(listener, move || announcer.private_key(), shared));
        }
        {
            let announcer = announcer.clone();
            thread::spawn(move || announcer.stay_online());
        }
        Ok(Syncer {
            announcer,
            shared,
            watcher: Watcher::new(on_hosted_change)?,
        })
    }

    /// Make this computer the canonical source of a mod in its mods folder,
    /// registering the name for the user if needed; or stop being the source.
    pub fn set_host(&mut self, name: &str, host: bool) -> Result<()> {
        let config = Config::load()?;
        let server = Server::new(&config);
        let id = self.announcer.announce(&server, &config)?.id;
        if host {
            let dir = config.mods_dir()?.join(name);
            ensure!(dir.is_dir(), "cannot host {name}: no folder {}", dir.display());
            server.register(name)?;
        }
        server.set_host(name, host.then_some(id))
    }

    /// Choose whether this client receives a mod. Takes effect at the next sync.
    pub fn set_subscribed(&self, name: &str, subscribed: bool) -> Result<()> {
        let (path, mut state) = State::load()?;
        let set = state.subscribed.get_or_insert_default();
        if subscribed {
            set.insert(name.to_string());
        } else {
            set.remove(name);
        }
        state.save(&path)
    }

    /// Replace this program with the build the server hosts.
    pub fn update_client(&self) -> Result<()> {
        update::install(&Server::for_download(&Config::load()?))
    }

    pub fn run(&mut self, mode: Mode) -> Outcome {
        let mut outcome = Outcome::default();
        let config = Config::load();
        // Looked up on its own so that trouble with mods does not hide it, or the reverse.
        outcome.client_update = config.as_ref().is_ok_and(|c| update::available(&Server::new(c)).unwrap_or(false));
        let result = config.and_then(|config| self.sync(&config, mode, &mut outcome));
        match result {
            Ok(summary) => {
                outcome.pending = summary.pending();
                outcome.status = summary.to_string();
            }
            Err(e) => outcome.status = format!("Error: {e:#}"),
        }
        outcome
    }

    /// Serve exactly what `state` says this client holds: the published zips
    /// of mods it hosts, plus downloaded mods, as far as the zip is still in
    /// the cache. Returns whether that differs from what was served before.
    fn serve(&self, state: &State, cache_dir: &Path) -> bool {
        let hosted = state.hosted.iter().map(|(name, packed)| (name, &packed.sha256));
        let downloaded = state.mods.iter().map(|(name, installed)| (name, &installed.sha256));
        let servable: HashMap<String, Served> = hosted
            .chain(downloaded)
            .map(|(name, sha256)| (name.clone(), Served { sha256: sha256.clone(), path: cache_path(cache_dir, name) }))
            .filter(|(_, served)| served.path.is_file())
            .collect();

        let mut served = self.shared.served.lock().unwrap();
        let same = served.len() == servable.len()
            && servable.iter().all(|(name, new)| served.get(name).is_some_and(|old| old.sha256 == new.sha256));
        *served = servable;
        !same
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
                let mine = self.announcer.private_key().context("no key pair yet")?;
                p2p::fetch(&addrs, &mine, &key, &m.name, sha256, size)
            });
            match attempt {
                Ok(zip) => return Ok(Some(zip)),
                Err(e) => last_error = Some(e),
            }
        }
        // No error means there was nobody to ask.
        last_error.map_or(Ok(None), Err)
    }

    fn sync(&mut self, config: &Config, mode: Mode, outcome: &mut Outcome) -> Result<Summary> {
        let mods_dir = config.mods_dir()?;
        let cache_dir = config::app_dir()?.join("cache");
        fs::create_dir_all(&cache_dir)?;
        let (state_path, mut state) = State::load()?;
        let save = |state: &State| state.save(&state_path);

        self.serve(&state, &cache_dir);
        let server = Server::new(config);
        let me = self.announcer.announce(&server, config)?;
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
        outcome.hostable = hostable_mods(&mods_dir, &mods, &me)?;
        let (hosted_here, others): (Vec<_>, Vec<_>) =
            mods.iter().filter(|m| valid_name(&m.name)).partition(|m| is_hosted_here(m));
        outcome.subscribable = others
            .iter()
            .map(|m| Choice {
                name: m.name.clone(),
                label: format!("{} ({})", m.name, m.user),
                ticked: state.is_subscribed(&m.name),
            })
            .collect();

        // Mods hosted here. Watch their folders, so changes get published. The
        // published zip stays in the cache, and is what peers get, until then.
        let hosted_names = hosted_here.iter().map(|m| m.name.clone()).collect();
        if let Err(e) = self.watcher.watch(&mods_dir, hosted_names) {
            summary.errors.push(format!("changes will not be published automatically: {e:#}"));
        }
        for m in &hosted_here {
            // The folder is now the source; never treat it as a synced copy again.
            if state.mods.remove(&m.name).is_some() {
                save(&state)?;
            }
            let hosted = (|| {
                let dir = mods_dir.join(&m.name);
                ensure!(dir.is_dir(), "hosted here, but {} is missing", dir.display());
                let files = fingerprint(&dir)?;
                let zipped = state.hosted.get(&m.name).filter(|_| cache_path(&cache_dir, &m.name).is_file());
                let unchanged = zipped.is_some_and(|z| z.files == files);
                if unchanged && zipped.map(|z| &z.sha256) == m.sha256.as_ref() {
                    summary.hosting += 1;
                    return Ok(());
                }
                if mode == Mode::Check {
                    summary.unpublished.push(m.name.clone());
                    return Ok(());
                }
                if !unchanged {
                    state.hosted.insert(m.name.clone(), pack(&dir, &m.name, files, &cache_dir)?);
                    save(&state)?;
                }
                let packed = &state.hosted[&m.name];
                // A folder that was only touched zips to the same bytes as before.
                if m.sha256.as_ref() == Some(&packed.sha256) {
                    summary.hosting += 1;
                    return Ok(());
                }
                server.publish(&m.name, &Publish {
                    client_id: me.id,
                    sha256: &packed.sha256,
                    size: packed.size,
                    version: packed.version.as_deref(),
                })?;
                summary.published.push(m.name.clone());
                Ok(())
            })();
            if let Err(e) = hosted {
                summary.errors.push(format!("{}: {e:#}", m.name));
            }
        }
        let before = state.hosted.len();
        state.hosted.retain(|name, _| hosted_here.iter().any(|m| m.name == *name));
        if state.hosted.len() != before {
            save(&state)?;
        }
        // Peers get a newly published version while our own downloads run.
        self.serve(&state, &cache_dir);

        // Everything else: fetch if our copy is missing or stale.
        for m in others {
            let installed = state.mods.get(&m.name);
            let exists = mods_dir.join(&m.name).exists();
            if installed.is_none() && exists {
                summary.skipped_local += 1;
                continue;
            }
            if !state.is_subscribed(&m.name) {
                if installed.is_none() {
                    summary.not_subscribed += 1;
                } else if mode != Mode::Full {
                    summary.unwanted.push(m.name.clone());
                } else {
                    // A copy from before unsubscribing: take it out again.
                    match remove_dir_if_exists(&mods_dir.join(&m.name)) {
                        Ok(()) => {
                            state.mods.remove(&m.name);
                            save(&state)?;
                            summary.removed.push(m.name.clone());
                        }
                        Err(e) => summary.errors.push(format!("{}: {e:#}", m.name)),
                    }
                }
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
            if mode != Mode::Full {
                let obtainable = m.sources.iter().any(|id| *id != me.id);
                if obtainable { &mut summary.available } else { &mut summary.waiting }.push(m.name.clone());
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
            if mode != Mode::Full {
                summary.obsolete.push(name);
                continue;
            }
            match remove_dir_if_exists(&mods_dir.join(&name)) {
                Ok(()) => {
                    state.mods.remove(&name);
                    save(&state)?;
                    summary.removed.push(name);
                }
                Err(e) => summary.errors.push(format!("{name}: {e:#}")),
            }
        }

        // Serve what we now hold, and tell the server if that changed, so
        // peers can find this client as a source.
        if self.serve(&state, &cache_dir) {
            self.announcer.announce(&server, config)?;
        }
        // Drop cached zips nothing refers to any more.
        let served = self.shared.served.lock().unwrap();
        for entry in fs::read_dir(&cache_dir)?.flatten() {
            let path = entry.path();
            let known = path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|name| served.contains_key(name));
            if !known || path.extension().is_none_or(|ext| ext != "zip") {
                let _ = fs::remove_file(&path);
            }
        }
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
