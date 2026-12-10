//! Updating this program from the client build the server hosts.
//!
//! There are no version numbers: the server's build for this platform is an
//! update if it is not byte-for-byte the executable that is running.

use std::{fs, process::Command, sync::OnceLock};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::api::Server;

/// How the server names this computer's kind of build, e.g. `macos-aarch64`.
pub fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// SHA-256 of the running executable, as it was when first asked.
fn running_sha256() -> Result<&'static str> {
    static HASH: OnceLock<String> = OnceLock::new();
    if let Some(hash) = HASH.get() {
        return Ok(hash);
    }
    let exe = std::env::current_exe().context("cannot locate this program")?;
    let hash = hex::encode(Sha256::digest(fs::read(&exe).context("cannot read this program")?));
    Ok(HASH.get_or_init(|| hash))
}

/// Whether the server offers a build for this platform that differs from the
/// running one.
pub fn available(server: &Server) -> Result<bool> {
    let running = running_sha256()?;
    Ok(server.client_builds()?.iter().any(|b| b.platform == platform() && b.sha256 != running))
}

/// Download the server's build and put it in place of the running executable.
/// It takes effect at the next start; see [`restart`]. `report` is given the
/// download's progress, as status text.
pub fn install(server: &Server, report: &dyn Fn(String)) -> Result<()> {
    let platform = platform();
    let builds = server.client_builds()?;
    let Some(build) = builds.iter().find(|b| b.platform == platform) else {
        bail!("the server has no client build for {platform}");
    };
    if build.sha256 == running_sha256()? {
        bail!("already up to date");
    }
    let progress = crate::sync::meter(report, "Downloading client update", build.size);
    let data = server.download_client_build(&platform, build.size, &progress)?;
    if hex::encode(Sha256::digest(&data)) != build.sha256 {
        bail!("the downloaded update is corrupt");
    }

    // Stage it next to the executable, which is on the same volume and
    // writable if updating is possible at all.
    let exe = std::env::current_exe().context("cannot locate this program")?;
    let staged = exe.with_extension("update");
    fs::write(&staged, &data).with_context(|| format!("cannot write {}", staged.display()))?;
    // Swaps the file rather than overwriting it, which is what makes this work
    // for a running program on Windows and keeps macOS code signing happy.
    let replaced = self_replace::self_replace(&staged).context("cannot replace this program");
    let _ = fs::remove_file(&staged);
    replaced
}

/// Start the (updated) executable with the same arguments, then exit.
pub fn restart() -> ! {
    let started = std::env::current_exe()
        .and_then(|exe| Command::new(exe).args(std::env::args_os().skip(1)).spawn());
    std::process::exit(if started.is_ok() { 0 } else { 1 });
}
