//! One instance per session, tray icon and restart on Linux.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::time::Duration;

use ksni::blocking::TrayMethods;
use syringe::engine::{Cmd, Handle, Level};

use crate::{Ask, answer};

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(syringe::store::config_dir, PathBuf::from)
        .join("syringe.sock")
}

/// Gives the request to a running instance; Ok(false) if there is none.
pub fn hand_over(request: &str) -> Result<bool, String> {
    // As root it would use root's settings and start Roblox as root.
    if std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0) {
        return Err(
            "start it as your normal user, without sudo. Use \"Attach as \
                    administrator\" in the window; it asks for your password"
                .into(),
        );
    }
    if let Ok(mut running) = UnixStream::connect(socket_path()) {
        return writeln!(running, "{request}")
            .map(|()| true)
            .map_err(|e| format!("running instance: {e}"));
    }
    // Nobody answered: a leftover of a crashed run.
    release();
    Ok(false)
}

pub fn release() {
    let _ = std::fs::remove_file(socket_path());
}

pub fn listen(handle: Handle, tx: Sender<Ask>) {
    let path = socket_path();
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(e) => {
            handle
                .lock()
                .say(Level::Warn, format!("Links need a second window: {e}"));
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_ok() {
                answer(&line, &handle, &tx);
            }
        }
    });
}

struct Tray {
    handle: Handle,
    tx: Sender<Ask>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "syringe".into()
    }
    fn title(&self) -> String {
        "Syringe".into()
    }
    fn icon_name(&self) -> String {
        "applications-games".into()
    }
    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        let _ = self.tx.send(Ask::Show);
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let item = |label: &str, activate: fn(&mut Tray)| {
            StandardItem {
                label: label.into(),
                activate: Box::new(move |tray, _| activate(tray)),
                ..Default::default()
            }
            .into()
        };
        vec![
            item("Open Syringe", |t| {
                let _ = t.tx.send(Ask::Show);
            }),
            item("Kill switch", |t| t.handle.send(Cmd::KillSwitch)),
            item("Launch Roblox", |t| {
                t.handle.send(Cmd::Launch { link: None })
            }),
            item("Quit", |t| {
                let _ = t.tx.send(Ask::Quit);
            }),
        ]
    }
}

pub fn tray(handle: Handle, tx: Sender<Ask>) -> Option<impl Sized> {
    Tray { handle, tx }
        .spawn()
        .inspect_err(|e| eprintln!("syringe: no tray icon: {e}"))
        .ok()
}

/// Opens the window again. Replacing the program keeps the process, and with
/// it the right to read a client it started.
pub fn start_again() {
    release();
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let e = std::process::Command::new(exe).exec();
    eprintln!("syringe: cannot reopen the window: {e}");
}
