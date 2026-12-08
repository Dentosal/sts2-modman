//! Notices when the folder of a mod hosted here changes, so it can be published.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use notify::{RecursiveMode, Watcher as _};

/// A build writes several files over a moment; wait for it to go quiet so the
/// mod is published once, whole.
const QUIET: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Target {
    /// The watched mods directory, canonical, so it matches reported paths.
    mods_dir: Option<PathBuf>,
    /// Names of the folders in it whose changes matter.
    hosted: BTreeSet<String>,
}

impl Target {
    /// Whether `path` is a visible file or folder inside a hosted mod's folder.
    fn concerns(&self, path: &Path) -> bool {
        let Some(relative) = self.mods_dir.as_ref().and_then(|dir| path.strip_prefix(dir).ok()) else {
            return false;
        };
        let mut parts = relative.iter().map(|part| part.to_string_lossy());
        // Hidden files (.DS_Store and the like) are not part of the mod.
        parts.next().is_some_and(|folder| self.hosted.contains(folder.as_ref())) && !parts.any(|p| p.starts_with('.'))
    }
}

pub struct Watcher {
    inner: notify::RecommendedWatcher,
    target: Arc<Mutex<Target>>,
}

impl Watcher {
    /// `on_change` is called, from another thread, shortly after files of a
    /// hosted mod stop changing.
    pub fn new(on_change: impl Fn() + Send + 'static) -> Result<Watcher> {
        let target = Arc::new(Mutex::new(Target::default()));
        let (changed, changes) = mpsc::channel();
        let inner = {
            let target = target.clone();
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                let Ok(event) = event else { return };
                // Reading a file, as zipping the mod does, is not a change.
                if !event.kind.is_access() && event.paths.iter().any(|p| target.lock().unwrap().concerns(p)) {
                    let _ = changed.send(());
                }
            })
            .context("cannot watch for file changes")?
        };
        thread::spawn(move || {
            while changes.recv().is_ok() {
                while changes.recv_timeout(QUIET).is_ok() {}
                on_change();
            }
        });
        Ok(Watcher { inner, target })
    }

    /// Watch the folders named `hosted` inside `mods_dir`, and nothing else.
    ///
    /// The whole mods directory is watched rather than each folder, so a
    /// hosted folder that is deleted and recreated, as some build scripts do,
    /// stays covered.
    pub fn watch(&mut self, mods_dir: &Path, hosted: BTreeSet<String>) -> Result<()> {
        let wanted = match hosted.is_empty() {
            true => None,
            false => Some(mods_dir.canonicalize().context("cannot resolve the mods folder")?),
        };
        let mut target = self.target.lock().unwrap();
        target.hosted = hosted;
        if target.mods_dir != wanted {
            if let Some(old) = target.mods_dir.take() {
                let _ = self.inner.unwatch(&old);
            }
            if let Some(new) = &wanted {
                self.inner.watch(new, RecursiveMode::Recursive).context("cannot watch the mods folder")?;
            }
            target.mods_dir = wanted;
        }
        Ok(())
    }
}
