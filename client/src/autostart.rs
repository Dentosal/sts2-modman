//! Starting the client when the user logs in.
//!
//! macOS: a launch agent in `~/Library/LaunchAgents`. Windows: an entry under
//! the current user's `Run` registry key. Neither needs admin rights.

use anyhow::{Context, Result};
use auto_launch::{AutoLaunch, AutoLaunchBuilder, MacOSLaunchMode, WindowsEnableMode};

fn entry() -> Result<AutoLaunch> {
    // The entry points at wherever this executable is now. Self-updates keep
    // the path, but moving the file means registering again.
    let exe = std::env::current_exe().context("cannot locate this program")?;
    // macOS runs a freshly downloaded app from a temporary copy until it has
    // been moved, and that copy's path is gone by the next login.
    if exe.components().any(|c| c.as_os_str() == "AppTranslocation") {
        anyhow::bail!("move the app to Applications and open it from there first");
    }
    AutoLaunchBuilder::new()
        .set_app_name("sts2-modman")
        .set_app_path(exe.to_str().context("this program's path is not valid UTF-8")?)
        .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
        .set_windows_enable_mode(WindowsEnableMode::CurrentUser)
        .build()
        .context("start at login is not available")
}

pub fn is_enabled() -> bool {
    entry().and_then(|e| Ok(e.is_enabled()?)).unwrap_or(false)
}

pub fn set_enabled(enabled: bool) -> Result<()> {
    let entry = entry()?;
    if enabled {
        entry.enable().context("cannot register to start at login")
    } else {
        entry.disable().context("cannot unregister from starting at login")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Changes the login items of whoever runs it, so it only runs on request,
    /// and then with HOME pointing somewhere disposable.
    #[test]
    #[ignore]
    fn registering_and_unregistering() {
        assert!(!is_enabled());
        set_enabled(true).unwrap();
        assert!(is_enabled());
        set_enabled(false).unwrap();
        assert!(!is_enabled());
    }
}
