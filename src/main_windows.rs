//! One instance per user, tray icon and restart on Windows.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use syringe::engine::{Cmd, Handle, Level};
use syringe::windows;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::{Ask, answer};

/// Gives the request to a running instance; Ok(false) if there is none.
pub fn hand_over(request: &str) -> Result<bool, String> {
    if windows::claim()? {
        // Left for an instance that ended before reading them.
        windows::asked();
        return Ok(false);
    }
    windows::ask(request).map(|()| true)
}

pub fn release() {
    windows::release();
}

pub fn listen(handle: Handle, tx: Sender<Ask>) {
    std::thread::spawn(move || {
        loop {
            for request in windows::asked() {
                answer(&request, &handle, &tx);
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    });
}

/// Removes the icon when dropped.
struct Tray {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn tray(handle: Handle, tx: Sender<Ask>) -> Option<impl Sized> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    // An icon belongs to the thread that made it, which has to serve it.
    let thread = std::thread::spawn(move || {
        let _icon = match icon(&handle, &tx) {
            Ok(icon) => icon,
            Err(e) => {
                handle.lock().say(Level::Warn, format!("No tray icon: {e}"));
                return;
            }
        };
        while !stopped.load(Ordering::Relaxed) {
            windows::pump_messages();
            windows::pause();
        }
    });
    Some(Tray {
        stop,
        thread: Some(thread),
    })
}

fn icon(handle: &Handle, tx: &Sender<Ask>) -> Result<TrayIcon, String> {
    let items = ["Open Syringe", "Kill switch", "Launch Roblox", "Quit"]
        .map(|label| MenuItem::with_id(label, label, true, None));
    let menu = Menu::new();
    for item in &items {
        menu.append(item).map_err(|e| e.to_string())?;
    }
    let (h, t) = (handle.clone(), tx.clone());
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        match event.id.0.as_str() {
            "Kill switch" => h.send(Cmd::KillSwitch),
            "Launch Roblox" => h.send(Cmd::Launch { link: None }),
            "Quit" => {
                let _ = t.send(Ask::Quit);
            }
            _ => {
                let _ = t.send(Ask::Show);
            }
        }
    })));
    let t = tx.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        } = event
        {
            let _ = t.send(Ask::Show);
        }
    }));
    TrayIconBuilder::new()
        .with_tooltip("Syringe")
        .with_menu(Box::new(menu))
        .with_icon(picture()?)
        .build()
        .map_err(|e| e.to_string())
}

/// A syringe from corner to corner: plunger, barrel, needle.
fn picture() -> Result<Icon, String> {
    const SIZE: i32 = 32;
    let mut rgba = Vec::new();
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (along, across) = (x + SIZE - 1 - y, (x + y - SIZE + 1).abs());
            let inside = match along {
                6..=9 => across <= 7,
                10..=17 => across <= 2,
                18..=44 => across <= 6,
                45..=58 => across <= 1,
                _ => false,
            };
            rgba.extend(if inside { [226, 125, 52, 255] } else { [0; 4] });
        }
    }
    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).map_err(|e| e.to_string())
}

/// Opens the window again, in a new process.
pub fn start_again() {
    release();
    let started = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).spawn());
    if let Err(e) = started {
        eprintln!("syringe: cannot reopen the window: {e}");
    }
}
