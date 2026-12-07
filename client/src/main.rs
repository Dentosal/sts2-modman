//! System tray client: keeps mods in sync with the group, peer to peer.
//!
//! `modman-client --headless` runs the same loop without the tray and prints
//! each status line; `--once` does a single sync and exits. With `--headless`,
//! `--host NAME` and `--unhost NAME` do what ticking a mod in the tray does.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod config;
mod p2p;
mod sync;

use std::{
    process::Command,
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, TrayIconBuilder};

use sync::{Outcome, Syncer};

/// Sent to the event loop.
enum UserEvent {
    Menu(MenuEvent),
    Synced(Outcome),
}

/// Sent to the sync worker.
enum Request {
    SyncNow,
    SetHost(String, bool),
}

/// A plain orange spire (triangle), drawn in code to avoid shipping an image.
fn icon() -> Icon {
    const SIZE: u32 = 32;
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let half_width = (y as f32 - 2.0) * 0.5;
            let inside = (3..30).contains(&y) && (x as f32 - 15.5).abs() <= half_width;
            rgba.extend_from_slice(&[0xE8, 0x8A, 0x1D, if inside { 0xFF } else { 0 }]);
        }
    }
    Icon::from_rgba(rgba, SIZE, SIZE).expect("valid icon")
}

fn edit_config() -> anyhow::Result<()> {
    let path = config::config_path()?;
    // .toml often has no associated application, so name a text editor.
    if cfg!(target_os = "macos") {
        Command::new("open").arg("-t").arg(&path).spawn()?;
    } else if cfg!(windows) {
        Command::new("notepad").arg(&path).spawn()?;
    } else {
        open::that(&path)?;
    }
    Ok(())
}

/// Sync at startup, then on every poll interval or request, reporting each
/// result to `report`. Returns when `requests` is closed, or after one sync if
/// there is no request channel at all.
fn sync_loop(requests: Option<mpsc::Receiver<Request>>, report: impl Fn(Outcome)) {
    let mut syncer = None;
    let mut note = None;
    loop {
        // Starting fails only on local trouble (config dir, sockets); keep trying.
        if syncer.is_none() {
            syncer = Syncer::start().map_err(|e| note = Some(format!("Error: {e:#}"))).ok();
        }
        let mut outcome = match &mut syncer {
            Some(syncer) => syncer.run(),
            None => Outcome { status: String::new(), poll: Duration::from_secs(60), hostable: Vec::new() },
        };
        // A failed request is shown ahead of the regular status.
        if let Some(note) = note.take() {
            outcome.status = [note, outcome.status].join(" · ").trim_end_matches(" · ").to_string();
        }
        let poll = outcome.poll;
        report(outcome);

        let Some(requests) = &requests else { return };
        match requests.recv_timeout(poll) {
            Ok(Request::SetHost(name, host)) => {
                if let Some(Err(e)) = syncer.as_mut().map(|s| s.set_host(&name, host)) {
                    note = Some(format!("Error: {e:#}"));
                }
            }
            Ok(Request::SyncNow) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The "Host mods from this computer" submenu: one tickable entry per folder
/// in the game's mods directory that the user could publish.
struct HostMenu {
    submenu: Submenu,
    placeholder: MenuItem,
    items: Vec<(String, CheckMenuItem)>,
}

impl HostMenu {
    fn new() -> Self {
        let submenu = Submenu::new("Host mods from this computer", true);
        let placeholder = MenuItem::new("No mods of your own in the mods folder", false, None);
        let _ = submenu.append(&placeholder);
        HostMenu { submenu, placeholder, items: Vec::new() }
    }

    fn update(&mut self, mods: &[(String, bool)]) {
        let unchanged = self.items.iter().map(|(name, _)| name).eq(mods.iter().map(|(name, _)| name));
        if !unchanged {
            let _ = self.submenu.remove(&self.placeholder);
            for (_, item) in self.items.drain(..) {
                let _ = self.submenu.remove(&item);
            }
            for (name, hosted) in mods {
                let item = CheckMenuItem::new(name, true, *hosted, None);
                let _ = self.submenu.append(&item);
                self.items.push((name.clone(), item));
            }
            if mods.is_empty() {
                let _ = self.submenu.append(&self.placeholder);
            }
        }
        // Always re-apply: a click toggles the tick before the server has agreed.
        for ((_, item), (_, hosted)) in self.items.iter().zip(mods) {
            item.set_checked(*hosted);
        }
    }

    /// If `event` is a click on one of the mods, its name and new ticked state.
    fn clicked(&self, event: &MenuEvent) -> Option<(String, bool)> {
        let (name, item) = self.items.iter().find(|(_, item)| event.id == *item.id())?;
        Some((name.clone(), item.is_checked()))
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let print = |outcome: Outcome| {
        println!("{}", outcome.status);
        let hostable: Vec<String> = outcome
            .hostable
            .iter()
            .map(|(name, hosted)| format!("{name}{}", if *hosted { " (hosting)" } else { "" }))
            .collect();
        println!("  can host: {}", hostable.join(", "));
    };
    if args.iter().any(|a| a == "--once") {
        return sync_loop(None, print);
    }
    if args.iter().any(|a| a == "--headless") {
        // Holding the sender keeps the loop running until the process is killed.
        let (to_worker, requests) = mpsc::channel();
        for pair in args.windows(2) {
            match pair[0].as_str() {
                "--host" => drop(to_worker.send(Request::SetHost(pair[1].clone(), true))),
                "--unhost" => drop(to_worker.send(Request::SetHost(pair[1].clone(), false))),
                _ => {}
            }
        }
        return sync_loop(Some(requests), print);
    }

    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    {
        // Tray only: no dock icon.
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |event| {
        let _ = proxy.send_event(UserEvent::Menu(event));
    })));

    let (to_worker, requests) = mpsc::channel();
    let proxy = event_loop.create_proxy();
    thread::spawn(move || {
        sync_loop(Some(requests), |outcome| {
            let _ = proxy.send_event(UserEvent::Synced(outcome));
        })
    });

    let status_item = MenuItem::new("Starting…", false, None);
    let sync_item = MenuItem::new("Sync now", true, None);
    let mut host_menu = HostMenu::new();
    let web_item = MenuItem::new("Open web UI", true, None);
    let mods_item = MenuItem::new("Open mods folder", true, None);
    let paste_item = MenuItem::new("Apply config from clipboard", true, None);
    let config_item = MenuItem::new("Edit config", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let menu = Menu::with_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &sync_item,
        &host_menu.submenu,
        &PredefinedMenuItem::separator(),
        &web_item,
        &mods_item,
        &PredefinedMenuItem::separator(),
        &paste_item,
        &config_item,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])
    .expect("build menu");

    let mut tray = None;
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            // On macOS the tray icon must be created once the event loop is running.
            Event::NewEvents(StartCause::Init) => {
                let builder = TrayIconBuilder::new()
                    .with_menu(Box::new(menu.clone()))
                    .with_tooltip("sts2-modman");
                // macOS recolours a template icon to suit a light or dark menu bar.
                #[cfg(target_os = "macos")]
                let builder = builder.with_icon_templated(icon());
                #[cfg(not(target_os = "macos"))]
                let builder = builder.with_icon(icon());
                tray = Some(builder.build().expect("create tray icon"));
            }
            Event::UserEvent(UserEvent::Synced(outcome)) => {
                if let Some(tray) = &tray {
                    let _ = tray.set_tooltip(Some(format!("sts2-modman: {}", outcome.status)));
                }
                status_item.set_text(&outcome.status);
                host_menu.update(&outcome.hostable);
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                let result = if event.id == *sync_item.id() {
                    let _ = to_worker.send(Request::SyncNow);
                    Ok(())
                } else if let Some((name, host)) = host_menu.clicked(&event) {
                    let _ = to_worker.send(Request::SetHost(name, host));
                    Ok(())
                } else if event.id == *web_item.id() {
                    sync::server_url().and_then(|url| Ok(open::that(url)?))
                } else if event.id == *mods_item.id() {
                    sync::mods_dir().and_then(|dir| Ok(open::that(dir)?))
                } else if event.id == *paste_item.id() {
                    // Sync straight away so the status line shows whether it worked.
                    config::apply_clipboard().map(|()| drop(to_worker.send(Request::SyncNow)))
                } else if event.id == *config_item.id() {
                    edit_config()
                } else {
                    if event.id == *quit_item.id() {
                        *control_flow = ControlFlow::Exit;
                    }
                    Ok(())
                };
                if let Err(e) = result {
                    status_item.set_text(format!("Error: {e:#}"));
                }
            }
            _ => {}
        }
    });
}
