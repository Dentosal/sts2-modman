//! System tray client: keeps mods in sync with the group, through the server.
//!
//! Nothing runs on a timer. Mods hosted here are published when their files
//! change; the tray checks for updates to the mods this client is subscribed
//! to when its icon is hovered or clicked, and "Sync now" installs them.
//!
//! `modman-client --once` does a single sync and exits. `--headless` runs
//! without the tray: it stays listed as online, publishes hosted mods as
//! they change, prints each status, and takes commands on stdin, one per
//! line: `check`, `sync`, `host NAME`, `unhost NAME`, `subscribe NAME`,
//! `unsubscribe NAME`, `update`.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod api;
mod autostart;
mod config;
mod sync;
mod update;
mod watch;

use std::{
    process::Command,
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButtonState, TrayIconBuilder, TrayIconEvent};

use sync::{Choice, Mode, Outcome, Syncer};

/// Sent to the event loop.
enum UserEvent {
    Menu(MenuEvent),
    Synced(Outcome),
    /// How an upload or download is going, to show until the run is over.
    Progress(String),
}

/// Sent to the sync worker.
enum Request {
    /// See what a sync would do, without changing anything. Unless forced,
    /// skipped if the previous run was only a moment ago.
    Check { force: bool },
    /// Publish hosted mods whose folder has changed.
    Publish,
    /// Publish hosted mods and install updates.
    Sync,
    SetHost(String, bool),
    /// Start or stop receiving a mod.
    Subscribe(String, bool),
    /// Replace this program with the build the server hosts, and restart.
    UpdateClient,
}

/// Checks requested sooner than this after the previous run are skipped:
/// hovering and then clicking the tray icon asks twice.
const CHECK_INTERVAL: Duration = Duration::from_secs(3);

const NO_CLIENT_UPDATE: &str = "No client update available";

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

/// Run `first`, then whatever is requested, reporting each result to
/// `report`. Returns when `requests` is closed. Given `to_self`, the sending
/// end of `requests`, it also publishes hosted mods as their files change.
fn worker(
    requests: mpsc::Receiver<Request>,
    to_self: Option<mpsc::Sender<Request>>,
    first: Mode,
    report: impl Fn(Outcome),
    progress: sync::Report,
) {
    let mut syncer = None;
    let mut next = Some(first);
    let mut note = None;
    let mut last_run = Instant::now();
    loop {
        if let Some(mode) = next.take() {
            // Starting fails only on local trouble (config dir, sockets); try again each time.
            if syncer.is_none() {
                let to_self = to_self.clone();
                let on_hosted_change = move || drop(to_self.as_ref().map(|tx| tx.send(Request::Publish)));
                syncer = Syncer::start(on_hosted_change, progress.clone()).map_err(|e| note = Some(format!("Error: {e:#}"))).ok();
            }
            let mut outcome = syncer.as_mut().map(|s| s.run(mode)).unwrap_or_default();
            // A failed request is shown ahead of the regular status.
            if let Some(note) = note.take() {
                outcome.status = [note, outcome.status].join(" · ").trim_end_matches(" · ").to_string();
            }
            report(outcome);
            last_run = Instant::now();
        }
        match requests.recv() {
            Ok(Request::Check { force }) => {
                next = (force || last_run.elapsed() > CHECK_INTERVAL).then_some(Mode::Check);
            }
            Ok(Request::Publish) => next = Some(Mode::Publish),
            Ok(Request::Sync) => next = Some(Mode::Full),
            Ok(Request::SetHost(name, host)) => {
                if let Some(Err(e)) = syncer.as_mut().map(|s| s.set_host(&name, host)) {
                    note = Some(format!("Error: {e:#}"));
                }
                // Publish the newly hosted mod, but leave installing updates to "Sync now".
                next = Some(Mode::Publish);
            }
            Ok(Request::Subscribe(name, subscribed)) => {
                if let Some(Err(e)) = syncer.as_ref().map(|s| s.set_subscribed(&name, subscribed)) {
                    note = Some(format!("Error: {e:#}"));
                }
                // Show what the choice leaves to do; "Sync now" does it.
                next = Some(Mode::Check);
            }
            Ok(Request::UpdateClient) => match syncer.as_ref().map(|s| s.update_client()) {
                Some(Ok(())) => {
                    // Whoever shows our reports also knows how to shut down cleanly.
                    let status = "Update installed, restarting…".to_string();
                    return report(Outcome { status, restart: true, ..Outcome::default() });
                }
                Some(Err(e)) => {
                    note = Some(format!("Error: {e:#}"));
                    next = Some(Mode::Check);
                }
                None => {}
            },
            Err(mpsc::RecvError) => return,
        }
    }
}

/// A submenu of tickable mods, such as the ones this computer could host.
struct ModMenu {
    submenu: Submenu,
    /// Shown, greyed out, when there is nothing to tick.
    placeholder: MenuItem,
    items: Vec<(String, CheckMenuItem)>,
}

impl ModMenu {
    fn new(title: &str, placeholder: &str) -> Self {
        let submenu = Submenu::new(title, true);
        let placeholder = MenuItem::new(placeholder, false, None);
        let _ = submenu.append(&placeholder);
        ModMenu { submenu, placeholder, items: Vec::new() }
    }

    fn update(&mut self, choices: &[Choice]) {
        let unchanged = self.items.len() == choices.len()
            && self.items.iter().zip(choices).all(|((name, item), c)| *name == c.name && item.text() == c.label);
        if !unchanged {
            let _ = self.submenu.remove(&self.placeholder);
            for (_, item) in self.items.drain(..) {
                let _ = self.submenu.remove(&item);
            }
            for choice in choices {
                let item = CheckMenuItem::new(&choice.label, true, choice.ticked, None);
                let _ = self.submenu.append(&item);
                self.items.push((choice.name.clone(), item));
            }
            if choices.is_empty() {
                let _ = self.submenu.append(&self.placeholder);
            }
        }
        // Always re-apply: a click toggles the tick before it has taken effect.
        for ((_, item), choice) in self.items.iter().zip(choices) {
            item.set_checked(choice.ticked);
        }
    }

    /// If `event` is a click on one of the mods, its name and new ticked state.
    fn clicked(&self, event: &MenuEvent) -> Option<(String, bool)> {
        let (name, item) = self.items.iter().find(|(_, item)| event.id == *item.id())?;
        Some((name.clone(), item.is_checked()))
    }
}

/// Without the tray, transfers' progress goes to stderr, apart from the
/// statuses on stdout.
fn progress_to_stderr() -> sync::Report {
    Arc::new(|text: String| eprintln!("{text}"))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let print = |outcome: Outcome| {
        println!("{}", outcome.status);
        let list = |choices: &[Choice]| -> String {
            let names: Vec<String> =
                choices.iter().map(|c| format!("{}{}", if c.ticked { "+" } else { "-" }, c.name)).collect();
            names.join(" ")
        };
        println!(
            "  hosting: [{}] | subscribed: [{}] | pending: {} | client update: {}",
            list(&outcome.hostable),
            list(&outcome.subscribable),
            outcome.pending,
            outcome.client_update
        );
        if outcome.restart {
            update::restart();
        }
    };
    if args.iter().any(|a| a == "--once") {
        // With no sender left the worker returns after its first run.
        let (_, requests) = mpsc::channel();
        return worker(requests, None, Mode::Full, print, progress_to_stderr());
    }
    if args.iter().any(|a| a == "--headless") {
        let (to_worker, requests) = mpsc::channel();
        // The worker's own sender keeps the client online after stdin closes.
        let commands = to_worker.clone();
        thread::spawn(move || {
            for line in std::io::stdin().lines().map_while(Result::ok) {
                let request = match line.split_whitespace().collect::<Vec<_>>()[..] {
                    ["check"] => Request::Check { force: true },
                    ["sync"] => Request::Sync,
                    ["host", name] => Request::SetHost(name.to_string(), true),
                    ["unhost", name] => Request::SetHost(name.to_string(), false),
                    ["subscribe", name] => Request::Subscribe(name.to_string(), true),
                    ["unsubscribe", name] => Request::Subscribe(name.to_string(), false),
                    ["update"] => Request::UpdateClient,
                    _ => continue,
                };
                let _ = commands.send(request);
            }
        });
        return worker(requests, Some(to_worker), Mode::Publish, print, progress_to_stderr());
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
    let to_self = to_worker.clone();
    thread::spawn(move || {
        let progress: sync::Report = {
            let proxy = proxy.clone();
            Arc::new(move |text: String| drop(proxy.send_event(UserEvent::Progress(text))))
        };
        worker(requests, Some(to_self), Mode::Publish, |outcome| {
            let _ = proxy.send_event(UserEvent::Synced(outcome));
        }, progress)
    });

    // Look for updates as the user reaches for the menu. Hovering comes first,
    // which gives the check a head start on the menu opening.
    let on_tray = to_worker.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if matches!(
            event,
            TrayIconEvent::Enter { .. } | TrayIconEvent::Click { button_state: MouseButtonState::Down, .. }
        ) {
            let _ = on_tray.send(Request::Check { force: false });
        }
    }));

    let status_item = MenuItem::new("Starting…", false, None);
    let sync_item = MenuItem::new("Sync now", true, None);
    let mut subscribe_menu = ModMenu::new("Subscribed mods", "No mods from others on the server");
    let mut host_menu = ModMenu::new("Host mods from this computer", "No mods of your own in the mods folder");
    let web_item = MenuItem::new("Open web UI", true, None);
    let mods_item = MenuItem::new("Open mods folder", true, None);
    let autostart_item = CheckMenuItem::new("Start at login", true, autostart::is_enabled(), None);
    let update_item = MenuItem::new(NO_CLIENT_UPDATE, false, None);
    let paste_item = MenuItem::new("Apply config from clipboard", true, None);
    let config_item = MenuItem::new("Edit config", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let menu = Menu::with_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &sync_item,
        &subscribe_menu.submenu,
        &host_menu.submenu,
        &PredefinedMenuItem::separator(),
        &web_item,
        &mods_item,
        &PredefinedMenuItem::separator(),
        &paste_item,
        &config_item,
        &autostart_item,
        &update_item,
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
            Event::UserEvent(UserEvent::Progress(text)) => {
                if let Some(tray) = &tray {
                    let _ = tray.set_tooltip(Some(format!("sts2-modman: {text}")));
                }
                status_item.set_text(&text);
            }
            Event::UserEvent(UserEvent::Synced(outcome)) => {
                if let Some(tray) = &tray {
                    let _ = tray.set_tooltip(Some(format!("sts2-modman: {}", outcome.status)));
                }
                status_item.set_text(&outcome.status);
                sync_item.set_text(match outcome.pending {
                    0 => "Sync now".to_string(),
                    n => format!("Sync now ({n} pending)"),
                });
                subscribe_menu.update(&outcome.subscribable);
                host_menu.update(&outcome.hostable);
                update_item.set_enabled(outcome.client_update);
                update_item.set_text(if outcome.client_update { "Install client update" } else { NO_CLIENT_UPDATE });
                if outcome.restart {
                    // Dropping the icon first keeps a dead one out of the Windows tray.
                    tray = None;
                    update::restart();
                }
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                let result = if event.id == *sync_item.id() {
                    let _ = to_worker.send(Request::Sync);
                    Ok(())
                } else if let Some((name, subscribed)) = subscribe_menu.clicked(&event) {
                    let _ = to_worker.send(Request::Subscribe(name, subscribed));
                    Ok(())
                } else if let Some((name, host)) = host_menu.clicked(&event) {
                    let _ = to_worker.send(Request::SetHost(name, host));
                    Ok(())
                } else if event.id == *web_item.id() {
                    sync::server_url().and_then(|url| Ok(open::that(url)?))
                } else if event.id == *mods_item.id() {
                    sync::mods_dir().and_then(|dir| Ok(open::that(dir)?))
                } else if event.id == *autostart_item.id() {
                    // The click has already flipped the tick; make it true, or flip it back.
                    let wanted = autostart_item.is_checked();
                    let result = autostart::set_enabled(wanted);
                    autostart_item.set_checked(autostart::is_enabled());
                    result
                } else if event.id == *update_item.id() {
                    status_item.set_text("Downloading client update…");
                    let _ = to_worker.send(Request::UpdateClient);
                    Ok(())
                } else if event.id == *paste_item.id() {
                    // Check straight away so the status line shows whether it worked.
                    config::apply_clipboard().map(|()| drop(to_worker.send(Request::Check { force: true })))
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
