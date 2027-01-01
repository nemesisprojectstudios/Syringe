//! Global hotkeys. On Linux they are read from /dev/input: Wayland gives
//! applications no other way to see keys while the game has focus. Needs the
//! `input` group. On Windows the state of the bound keys is asked for.

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::engine::Level;
use crate::engine::{Capture, Cmd, Handle};

/// Names as the original tool stores them, with their evdev and Windows codes.
const KEYS: [(&str, u16, u8); 88] = [
    ("Digit1", 2, 0x31),
    ("Digit2", 3, 0x32),
    ("Digit3", 4, 0x33),
    ("Digit4", 5, 0x34),
    ("Digit5", 6, 0x35),
    ("Digit6", 7, 0x36),
    ("Digit7", 8, 0x37),
    ("Digit8", 9, 0x38),
    ("Digit9", 10, 0x39),
    ("Digit0", 11, 0x30),
    ("Minus", 12, 0xbd),
    ("Equal", 13, 0xbb),
    ("Tab", 15, 0x09),
    ("KeyQ", 16, 0x51),
    ("KeyW", 17, 0x57),
    ("KeyE", 18, 0x45),
    ("KeyR", 19, 0x52),
    ("KeyT", 20, 0x54),
    ("KeyY", 21, 0x59),
    ("KeyU", 22, 0x55),
    ("KeyI", 23, 0x49),
    ("KeyO", 24, 0x4f),
    ("KeyP", 25, 0x50),
    ("BracketLeft", 26, 0xdb),
    ("BracketRight", 27, 0xdd),
    ("KeyA", 30, 0x41),
    ("KeyS", 31, 0x53),
    ("KeyD", 32, 0x44),
    ("KeyF", 33, 0x46),
    ("KeyG", 34, 0x47),
    ("KeyH", 35, 0x48),
    ("KeyJ", 36, 0x4a),
    ("KeyK", 37, 0x4b),
    ("KeyL", 38, 0x4c),
    ("Semicolon", 39, 0xba),
    ("Quote", 40, 0xde),
    ("Backquote", 41, 0xc0),
    ("Backslash", 43, 0xdc),
    ("KeyZ", 44, 0x5a),
    ("KeyX", 45, 0x58),
    ("KeyC", 46, 0x43),
    ("KeyV", 47, 0x56),
    ("KeyB", 48, 0x42),
    ("KeyN", 49, 0x4e),
    ("KeyM", 50, 0x4d),
    ("Comma", 51, 0xbc),
    ("Period", 52, 0xbe),
    ("Slash", 53, 0xbf),
    ("AltLeft", 56, 0xa4),
    ("CapsLock", 58, 0x14),
    ("F1", 59, 0x70),
    ("F2", 60, 0x71),
    ("F3", 61, 0x72),
    ("F4", 62, 0x73),
    ("F5", 63, 0x74),
    ("F6", 64, 0x75),
    ("F7", 65, 0x76),
    ("F8", 66, 0x77),
    ("F9", 67, 0x78),
    ("F10", 68, 0x79),
    ("F11", 87, 0x7a),
    ("F12", 88, 0x7b),
    ("Numpad7", 71, 0x67),
    ("Numpad8", 72, 0x68),
    ("Numpad9", 73, 0x69),
    ("Numpad4", 75, 0x64),
    ("Numpad5", 76, 0x65),
    ("Numpad6", 77, 0x66),
    ("Numpad1", 79, 0x61),
    ("Numpad2", 80, 0x62),
    ("Numpad3", 81, 0x63),
    ("Numpad0", 82, 0x60),
    ("ControlRight", 97, 0xa3),
    ("AltRight", 100, 0xa5),
    ("Home", 102, 0x24),
    ("ArrowUp", 103, 0x26),
    ("PageUp", 104, 0x21),
    ("ArrowLeft", 105, 0x25),
    ("ArrowRight", 106, 0x27),
    ("End", 107, 0x23),
    ("ArrowDown", 108, 0x28),
    ("PageDown", 109, 0x22),
    ("Insert", 110, 0x2d),
    ("Delete", 111, 0x2e),
    ("Pause", 119, 0x13),
    ("MouseMiddle", 0x112, 0x04),
    ("MouseX1", 0x113, 0x05),
    ("MouseX2", 0x114, 0x06),
];

#[cfg(unix)]
const EVENT_SIZE: usize = 24;
#[cfg(unix)]
const O_NONBLOCK: i32 = 0o4000;
#[cfg(unix)]
const EV_KEY: u16 = 1;

/// The kernel's struct pollfd.
#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

/// The kernel's struct input_mask: which events a reader gets.
#[cfg(unix)]
#[repr(C)]
struct InputMask {
    kind: u32,
    size: u32,
    bits: u64,
}

#[cfg(unix)]
unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: std::ffi::c_ulong, timeout: i32) -> i32;
    fn ioctl(fd: i32, request: std::ffi::c_ulong, ...) -> i32;
}

/// Lets only keys through, so that moving the mouse does not wake Syringe a
/// thousand times a second. Old kernels refuse; then it only costs time.
#[cfg(unix)]
fn only_keys(device: &File) {
    const EVIOCSMASK: std::ffi::c_ulong = 0x4010_4593;
    let kinds = [1u8 << EV_KEY, 0, 0, 0];
    let mask = InputMask {
        kind: 0,
        size: kinds.len() as u32,
        bits: kinds.as_ptr() as u64,
    };
    unsafe { ioctl(device.as_raw_fd(), EVIOCSMASK, &mask) };
}

/// Sleeps until a device has something to read, at most this long.
#[cfg(unix)]
fn wait(devices: &[(PathBuf, File)], timeout: Duration) {
    const POLLIN: i16 = 1;
    let mut fds: Vec<PollFd> = devices
        .iter()
        .map(|(_, device)| PollFd {
            fd: device.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        })
        .collect();
    // Rounded up, or the last part of a millisecond would be spent spinning.
    let timeout = timeout.as_millis() as i32 + 1;
    if unsafe { poll(fds.as_mut_ptr(), fds.len() as _, timeout) } < 0 {
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Key presses (not releases or repeats) in a batch of input events.
#[cfg(unix)]
fn presses(raw: &[u8]) -> impl Iterator<Item = &'static str> + '_ {
    raw.as_chunks::<EVENT_SIZE>().0.iter().filter_map(|ev| {
        let field = |i: usize| u16::from_ne_bytes([ev[i], ev[i + 1]]);
        let value = i32::from_ne_bytes([ev[20], ev[21], ev[22], ev[23]]);
        let code = field(18);
        (field(16) == EV_KEY && value == 1)
            .then(|| KEYS.iter().find(|(_, c, _)| *c == code).map(|(n, ..)| *n))
            .flatten()
    })
}

#[cfg(unix)]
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
        if let Ok(file) = file {
            only_keys(&file);
            open.push((path, file));
        }
    }
}

#[cfg(windows)]
pub fn start(handle: Handle) {
    handle.lock().hotkeys_available = true;
    std::thread::spawn(move || {
        // Keys that are down already when Syringe starts are no presses.
        let mut down = KEYS.map(|_| true);
        loop {
            for ((name, _, code), was) in KEYS.iter().zip(&mut down) {
                let is = crate::windows::key_down(*code);
                if is && !*was {
                    dispatch(&handle, name);
                }
                *was = is;
            }
            crate::windows::pause();
        }
    });
}

#[cfg(unix)]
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
                if s.hotkeys_available == devices.is_empty() {
                    s.hotkeys_available = !devices.is_empty();
                }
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
            wait(
                &devices,
                look_again.saturating_duration_since(Instant::now()),
            );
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

#[cfg(all(test, unix))]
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
