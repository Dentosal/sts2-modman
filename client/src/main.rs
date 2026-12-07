//! System tray client: periodically syncs mods from the server into the game.
//!
//! `modman-client --once` runs a single sync without the tray and prints the result.

// No console window on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod sync;

use std::{
    process::Command,
    sync::{Arc, mpsc},
    thread,
};

use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};

enum UserEvent {
    Menu(MenuEvent),
    Status(String),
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
    let path = sync::config_path()?;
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

fn main() {
    if std::env::args().any(|a| a == "--once") {
        println!("{}", sync::run().0);
        return;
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

    // Sync worker: runs at startup, then on every poll interval or "Sync now".
    let (sync_now, wake) = mpsc::channel::<()>();
    let proxy = event_loop.create_proxy();
    thread::spawn(move || {
        loop {
            let _ = proxy.send_event(UserEvent::Status("Syncing…".into()));
            let (status, poll) = sync::run();
            let _ = proxy.send_event(UserEvent::Status(status));
            if wake.recv_timeout(poll) == Err(mpsc::RecvTimeoutError::Disconnected) {
                break;
            }
            while wake.try_recv().is_ok() {}
        }
    });

    let status_item = MenuItem::new("Starting…", false, None);
    let sync_item = MenuItem::new("Sync now", true, None);
    let mods_item = MenuItem::new("Open mods folder", true, None);
    let config_item = MenuItem::new("Edit config", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    let menu = Menu::with_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &sync_item,
        &mods_item,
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
            Event::UserEvent(UserEvent::Status(status)) => {
                if let Some(tray) = &tray {
                    let _ = tray.set_tooltip(Some(format!("sts2-modman: {status}")));
                }
                status_item.set_text(status);
            }
            Event::UserEvent(UserEvent::Menu(event)) => {
                let result = if event.id == *sync_item.id() {
                    let _ = sync_now.send(());
                    Ok(())
                } else if event.id == *mods_item.id() {
                    sync::mods_dir().and_then(|dir| Ok(open::that(dir)?))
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
