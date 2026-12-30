//! Global hotkeys, read from /dev/input: Wayland gives applications no other
//! way to see keys while the game has focus. Needs the `input` group.

use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::engine::{Capture, Cmd, Handle, Level};

/// Names as the original tool stores them, with their evdev codes.
const KEYS: [(&str, u16); 88] = [
    ("Digit1", 2),
    ("Digit2", 3),
    ("Digit3", 4),
    ("Digit4", 5),
    ("Digit5", 6),
    ("Digit6", 7),
    ("Digit7", 8),
    ("Digit8", 9),
    ("Digit9", 10),
    ("Digit0", 11),
    ("Minus", 12),
    ("Equal", 13),
    ("Tab", 15),
    ("KeyQ", 16),
    ("KeyW", 17),
    ("KeyE", 18),
    ("KeyR", 19),
    ("KeyT", 20),
    ("KeyY", 21),
    ("KeyU", 22),
    ("KeyI", 23),
    ("KeyO", 24),
    ("KeyP", 25),
    ("BracketLeft", 26),
    ("BracketRight", 27),
    ("KeyA", 30),
    ("KeyS", 31),
    ("KeyD", 32),
    ("KeyF", 33),
    ("KeyG", 34),
    ("KeyH", 35),
    ("KeyJ", 36),
    ("KeyK", 37),
    ("KeyL", 38),
    ("Semicolon", 39),
    ("Quote", 40),
    ("Backquote", 41),
    ("Backslash", 43),
    ("KeyZ", 44),
    ("KeyX", 45),
    ("KeyC", 46),
    ("KeyV", 47),
    ("KeyB", 48),
    ("KeyN", 49),
    ("KeyM", 50),
    ("Comma", 51),
    ("Period", 52),
    ("Slash", 53),
    ("AltLeft", 56),
    ("CapsLock", 58),
    ("F1", 59),
    ("F2", 60),
    ("F3", 61),
    ("F4", 62),
    ("F5", 63),
    ("F6", 64),
    ("F7", 65),
    ("F8", 66),
    ("F9", 67),
    ("F10", 68),
    ("F11", 87),
    ("F12", 88),
    ("Numpad7", 71),
    ("Numpad8", 72),
    ("Numpad9", 73),
    ("Numpad4", 75),
    ("Numpad5", 76),
    ("Numpad6", 77),
    ("Numpad1", 79),
    ("Numpad2", 80),
    ("Numpad3", 81),
    ("Numpad0", 82),
    ("ControlRight", 97),
    ("AltRight", 100),
    ("Home", 102),
    ("ArrowUp", 103),
    ("PageUp", 104),
    ("ArrowLeft", 105),
    ("ArrowRight", 106),
    ("End", 107),
    ("ArrowDown", 108),
    ("PageDown", 109),
    ("Insert", 110),
    ("Delete", 111),
    ("Pause", 119),
    ("MouseMiddle", 0x112),
    ("MouseX1", 0x113),
    ("MouseX2", 0x114),
];

const EVENT_SIZE: usize = 24;
const O_NONBLOCK: i32 = 0o4000;

/// Key presses (not releases or repeats) in a batch of input events.
fn presses(raw: &[u8]) -> impl Iterator<Item = &'static str> + '_ {
    raw.as_chunks::<EVENT_SIZE>().0.iter().filter_map(|ev| {
        let field = |i: usize| u16::from_ne_bytes([ev[i], ev[i + 1]]);
        let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
        let code = field(18);
        (field(16) == 1 && value == 1)
            .then(|| KEYS.iter().find(|(_, c)| *c == code).map(|(n, _)| *n))
            .flatten()
    })
}

fn open_devices(open: &mut Vec<(PathBuf, File)>) {
    for entry in std::fs::read_dir("/dev/input")
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        let is_event = entry.file_name().to_string_lossy().starts_with("event");
        if !is_event || open.iter().any(|(p, _)| *p == path) {
            continue;
        }
        let file = File::options()
            .read(true)
            .custom_flags(O_NONBLOCK)
            .open(&path);
        open.extend(file.ok().map(|f| (path, f)));
    }
}

pub fn start(handle: Handle) {
    std::thread::spawn(move || {
        let mut devices = Vec::new();
        let mut look_again = Instant::now();
        let mut first = true;
        let mut raw = [0u8; EVENT_SIZE * 64];
        loop {
            if Instant::now() >= look_again {
                look_again = Instant::now() + Duration::from_secs(5);
                open_devices(&mut devices);
                let mut s = handle.lock();
                s.hotkeys_available = !devices.is_empty();
                if first && devices.is_empty() {
                    s.say(
                        Level::Warn,
                        "Hotkeys are off: add yourself to the input group and log in again",
                    );
                }
                first = false;
            }
            let mut pressed = Vec::new();
            devices.retain_mut(|(_, device)| {
                loop {
                    match device.read(&mut raw) {
                        Ok(0) => return true,
                        Ok(n) => pressed.extend(presses(&raw[..n])),
                        // Anything but "no input yet" means it was unplugged.
                        Err(e) => return e.kind() == std::io::ErrorKind::WouldBlock,
                    }
                }
            });
            for key in pressed {
                dispatch(&handle, key);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    });
}

fn dispatch(handle: &Handle, key: &str) {
    let mut s = handle.lock();
    if s.capture != Capture::Off {
        s.capture = Capture::Got(key.to_string());
        return;
    }
    // Only bound keys leave this function.
    let bound = s.store.settings.killswitch_bind == key
        || s.store
            .flags
            .iter()
            .any(|f| f.bind == key || f.unapply_bind == key);
    drop(s);
    if bound {
        handle.send(Cmd::Key(key.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_presses_only() {
        let event = |kind: u16, code: u16, value: i32| {
            let mut ev = vec![0u8; 16];
            ev.extend(kind.to_ne_bytes());
            ev.extend(code.to_ne_bytes());
            ev.extend(value.to_ne_bytes());
            ev
        };
        let raw = [
            event(1, 64, 1),
            event(1, 64, 2),
            event(1, 64, 0),
            event(2, 64, 1),
            event(1, 0x114, 1),
            event(1, 9999, 1),
        ]
        .concat();
        assert_eq!(presses(&raw).collect::<Vec<_>>(), ["F6", "MouseX2"]);
    }
}
