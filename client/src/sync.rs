//! Syncing: compare this computer's mods with what the server lists, upload
//! the mods this computer hosts, and download everything else from the server.
//!
//! Nothing here runs on a timer. Mods hosted here are published at startup
//! and whenever their folder changes on disk. A check (which changes nothing
//! and only reports what a sync would do) runs when the tray icon is used;
//! downloading happens only when the user asks. Meanwhile a background
//! connection to the server keeps this client listed as online on the web page.
//!
//! Each client chooses which mods it wants: only mods it is subscribed to are
//! downloaded, and a downloaded mod it unsubscribes from is removed again.
//!
//! A mod lives in `<mods_dir>/<mod name>/`. For a mod this client hosts, that
//! folder is the source of truth and is only ever read. For other mods, only
//! folders this client installed itself (recorded in `state.json`) are replaced
//! or removed; a pre-existing folder with the same name is left alone, so a mod
//! you are developing locally is never overwritten.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::api::{Announce, Me, RemoteMod, Server};
use crate::config::{self, Config, Identity};
use crate::update;
use crate::watch::Watcher;

const MAX_MOD_SIZE: u64 = 256 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Installed {
    sha256: String,
}

/// A mod hosted here, as last zipped.
#[derive(Serialize, Deserialize)]
struct Packed {
    sha256: String,
    /// The folder's fingerprint when it was zipped; a different one now means
    /// the folder has changes that are not in that zip.
    files: Fingerprint,
}

/// What this client remembers between runs, keyed by folder (= mod) name.
#[derive(Serialize, Deserialize, Default)]
struct State {
    /// Mods installed from the server.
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

    /// Which version of which mod this client holds: what it last zipped of
    /// the mods it hosts, and what it has installed of the others.
    fn holdings(&self) -> BTreeMap<String, String> {
        let hosted = self.hosted.iter().map(|(name, packed)| (name.clone(), packed.sha256.clone()));
        let installed = self.mods.iter().map(|(name, installed)| (name.clone(), installed.sha256.clone()));
        hosted.chain(installed).collect()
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
    /// Subscribed mods of which nothing has been published yet.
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
            parts.push(format!("not published yet: {}", self.waiting.join(", ")));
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

/// The key this client currently presents to the server.
struct Key {
    /// [`Config::account`] of the account it is used for.
    account: String,
    identity: Identity,
    /// Saved as this account's, rather than the key from before accounts had
    /// their own, which is only being tried.
    confirmed: bool,
}

/// Registers this client with the server. Shared by the sync worker and the
/// thread that keeps the client online.
#[derive(Clone)]
struct Announcer {
    /// The key in use, once the config has said which account to be.
    key: Arc<Mutex<Option<Key>>>,
    /// Which version of which mod this client holds, as of the last sync.
    have: Arc<Mutex<BTreeMap<String, String>>>,
    /// Id the server gave this client in the latest announcement, 0 before the first.
    client_id: Arc<AtomicI64>,
}

impl Announcer {
    /// Tell the server our name and which mods we hold right now.
    fn announce(&self, server: &Server, config: &Config) -> Result<Me> {
        let have = self.have.lock().unwrap().clone();
        let account = config.account();
        let name = config.client_name();
        let announce = |key: &str| server.announce(&Announce { key, name: &name, have: &have });
        let mut key = self.key(&account)?;
        let me = match announce(&key)? {
            Some(me) => me,
            None => {
                // The key is another user's: the config has changed accounts
                // since it was registered. This account gets its own.
                key = self.replace_key(&account, &key)?;
                announce(&key)?.context("server: client key is registered to another user")?
            }
        };
        self.confirm_key(&account, &key)?;
        self.client_id.store(me.id, Ordering::Relaxed);
        Ok(me)
    }

    /// The key to announce as `account`, switching keys if the config has
    /// changed accounts.
    fn key(&self, account: &str) -> Result<String> {
        let mut key = self.key.lock().unwrap();
        if key.as_ref().is_none_or(|key| key.account != account) {
            let (identity, confirmed) = Identity::load(account)?;
            *key = Some(Key { account: account.to_string(), identity, confirmed });
        }
        Ok(key.as_ref().map(|key| key.identity.key.clone()).unwrap_or_default())
    }

    /// Give `account` a new key in place of `taken`, which the server
    /// refused, and return it. Both threads that announce may be refused at
    /// once; the second one gets the first one's new key.
    fn replace_key(&self, account: &str, taken: &str) -> Result<String> {
        let mut key = self.key.lock().unwrap();
        if key.as_ref().is_none_or(|key| key.account != account || key.identity.key == taken) {
            let identity = Identity::create(account)?;
            *key = Some(Key { account: account.to_string(), identity, confirmed: true });
        }
        Ok(key.as_ref().map(|key| key.identity.key.clone()).unwrap_or_default())
    }

    /// The server accepted `accepted` for `account`: if that was the key from
    /// before accounts had their own, it is this account's from now on.
    fn confirm_key(&self, account: &str, accepted: &str) -> Result<()> {
        let mut key = self.key.lock().unwrap();
        let tried = key.as_mut().filter(|key| !key.confirmed && key.account == account && key.identity.key == accepted);
        if let Some(key) = tried {
            Identity::adopt(account)?;
            key.confirmed = true;
        }
        Ok(())
    }

    /// Note what this client now holds. Returns whether that is news to the
    /// server, which is told at the next announcement.
    fn set_have(&self, have: BTreeMap<String, String>) -> bool {
        let mut current = self.have.lock().unwrap();
        let changed = *current != have;
        *current = have;
        changed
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

/// Zip a mod folder. The output depends only on file names and contents, so
/// the same folder always yields the same hash. Returns the zip and the
/// version it carries, if any.
fn pack(dir: &Path, name: &str, files: &Fingerprint) -> Result<(Vec<u8>, Option<String>)> {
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
    Ok((zip, version))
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

/// Shows how a transfer is going, as status text. Called from the sync worker.
pub type Report = Arc<dyn Fn(String) + Send + Sync>;

/// How often at most a transfer's progress is reported.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

/// Formats a byte count in MiB, as the status shows it.
fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// A progress callback for a transfer of `total` bytes, which hands `report`
/// lines like "Downloading X: 42% (3.9 of 9.4 MiB)". It speaks when the
/// percentage changes, but not more often than a few times a second, except
/// to say that the transfer is complete.
pub fn meter<'a>(report: &'a dyn Fn(String), what: &'a str, total: u64) -> impl Fn(u64) + 'a {
    let last: Cell<Option<(Instant, u64)>> = Cell::new(None);
    move |done| {
        let percent = done.min(total) * 100 / total.max(1);
        let quiet = last.get().is_some_and(|(at, shown)| shown == percent || at.elapsed() < PROGRESS_INTERVAL);
        if quiet && done < total {
            return;
        }
        last.set(Some((Instant::now(), percent)));
        report(format!("{what}: {percent}% ({} of {})", mib(done), mib(total)));
    }
}

pub struct Syncer {
    announcer: Announcer,
    /// Shows how uploads and downloads are going.
    report: Report,
    /// Reports changes to the folders of mods hosted here.
    watcher: Watcher,
    /// Why the last attempt to install a mod failed, by mod name. Kept so
    /// that later checks, which only see that the update is still waiting,
    /// can go on saying why.
    failed: BTreeMap<String, String>,
}

impl Syncer {
    /// Go online.
    /// `on_hosted_change` is called, from another thread, when the folder of a
    /// mod hosted here has changed and should be published.
    /// `report` is given the progress of uploads and downloads.
    pub fn start(on_hosted_change: impl Fn() + Send + 'static, report: Report) -> Result<Syncer> {
        let announcer = Announcer { key: Arc::default(), have: Arc::default(), client_id: Arc::default() };
        // What is held is known from the start, for the announcement that
        // going online makes.
        if let Ok((_, state)) = State::load() {
            announcer.set_have(state.holdings());
        }
        {
            let announcer = announcer.clone();
            thread::spawn(move || announcer.stay_online());
        }
        Ok(Syncer { announcer, report, watcher: Watcher::new(on_hosted_change)?, failed: BTreeMap::new() })
    }

    /// Make this computer the one that publishes a mod in its mods folder,
    /// registering the name for the user if needed; or stop being that.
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
        update::install(&Server::for_transfer(&Config::load()?), &*self.report)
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

    fn sync(&mut self, config: &Config, mode: Mode, outcome: &mut Outcome) -> Result<Summary> {
        let mods_dir = config.mods_dir()?;
        let (state_path, mut state) = State::load()?;
        let save = |state: &State| state.save(&state_path);
        // Zips were kept here when clients served them to each other.
        let _ = fs::remove_dir_all(config::app_dir()?.join("cache"));

        self.announcer.set_have(state.holdings());
        let server = Server::new(config);
        // Mods take longer to send and fetch than the short requests allow.
        let transfers = Server::for_transfer(config);
        let me = self.announcer.announce(&server, config)?;
        let mods = server.mods()?;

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

        // Mods hosted here. Watch their folders, so changes get published.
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
                // Unchanged since it was zipped, and that zip is what the server has.
                let zipped = state.hosted.get(&m.name).filter(|z| z.files == files);
                if zipped.is_some_and(|z| Some(&z.sha256) == m.sha256.as_ref()) {
                    summary.hosting += 1;
                    return Ok(());
                }
                if mode == Mode::Check {
                    summary.unpublished.push(m.name.clone());
                    return Ok(());
                }
                let (zip, version) = pack(&dir, &m.name, &files)?;
                let sha256 = hex::encode(Sha256::digest(&zip));
                state.hosted.insert(m.name.clone(), Packed { sha256: sha256.clone(), files });
                save(&state)?;
                // A folder that was only touched zips to the same bytes as before.
                if m.sha256.as_ref() == Some(&sha256) {
                    summary.hosting += 1;
                    return Ok(());
                }
                let what = format!("Uploading {}", m.name);
                let progress = meter(&*self.report, &what, zip.len() as u64);
                transfers.upload_mod(&m.name, me.id, &sha256, version.as_deref(), &zip, &progress)?;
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

        // Everything else: download if our copy is missing or stale.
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
                self.failed.remove(&m.name);
                continue;
            }
            if mode != Mode::Full {
                summary.available.push(m.name.clone());
                // Still not installed after a sync that tried: keep saying why.
                summary.errors.extend(self.failed.get(&m.name).cloned());
                continue;
            }
            let installing = (|| {
                ensure!(size <= MAX_MOD_SIZE, "mod is too large ({size} bytes)");
                let what = format!("Downloading {}", m.name);
                let progress = meter(&*self.report, &what, size);
                let zip = transfers.download_mod(&m.name, sha256, size, &progress)?;
                ensure!(hex::encode(Sha256::digest(&zip)) == *sha256, "the download is corrupt");
                install(&mods_dir, &m.name, &zip)
            })();
            match installing {
                Ok(()) => {
                    state.mods.insert(m.name.clone(), Installed { sha256: sha256.clone() });
                    save(&state)?;
                    self.failed.remove(&m.name);
                    summary.updated.push(m.name.clone());
                }
                Err(e) => {
                    let error = format!("{}: {e:#}", m.name);
                    self.failed.insert(m.name.clone(), error.clone());
                    summary.errors.push(error);
                }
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

        // Tell the server if what we hold has changed, for the web page.
        if self.announcer.set_have(state.holdings()) {
            self.announcer.announce(&server, config)?;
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
