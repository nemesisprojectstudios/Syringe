//! What only the Windows version needs from the system.

use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use crate::store::{config_dir, write_atomic};

const HKEY_CURRENT_USER: isize = 0x8000_0001_u32 as i32 as isize;
const RRF_RT_REG_SZ: u32 = 2;
const REG_SZ: u32 = 1;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_SHARING_VIOLATION: i32 = 32;
const SW_SHOWNORMAL: i32 = 1;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
const PM_REMOVE: u32 = 1;

#[repr(C)]
#[derive(Default)]
struct Message {
    window: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    x: i32,
    y: i32,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        key: isize,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        kind: *mut u32,
        data: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn RegSetKeyValueW(
        key: isize,
        subkey: *const u16,
        value: *const u16,
        kind: u32,
        data: *const u16,
        size: u32,
    ) -> i32;
    fn RegDeleteTreeW(key: isize, subkey: *const u16) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        window: isize,
        verb: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> isize;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetAsyncKeyState(key: i32) -> i16;
    fn MessageBeep(kind: u32) -> i32;
    fn PeekMessageW(m: *mut Message, window: isize, min: u32, max: u32, remove: u32) -> i32;
    fn TranslateMessage(m: *const Message) -> i32;
    fn DispatchMessageW(m: *const Message) -> isize;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn AttachConsole(pid: u32) -> i32;
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Shows printed text in the console Syringe was started from, if any. As a
/// window program it gets none of its own.
pub fn attach_console() {
    unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

pub fn key_down(key: u8) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key)) < 0 }
}

pub fn beep() {
    unsafe { MessageBeep(0) };
}

/// Handles the waiting window messages of this thread.
pub fn pump_messages() {
    let mut m = Message::default();
    unsafe {
        while PeekMessageW(&mut m, 0, 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

/// A command that opens no console window.
pub fn quiet(program: &str) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

// ---- one instance ---------------------------------------------------------

/// Nobody else can open this file while it is held.
static LOCK: Mutex<Option<File>> = Mutex::new(None);

fn requests() -> PathBuf {
    config_dir().join("requests")
}

/// Becomes the one running instance; Ok(false) if there is one already.
pub fn claim() -> Result<bool, String> {
    let path = config_dir().join("running.lock");
    let fail = |e| format!("{}: {e}", path.display());
    std::fs::create_dir_all(config_dir()).map_err(fail)?;
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(&path);
    match file {
        Ok(f) => {
            *LOCK.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
            Ok(true)
        }
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(false),
        Err(e) => Err(fail(e)),
    }
}

/// Lets another instance take over.
pub fn release() {
    *LOCK.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Leaves a request for the running instance.
pub fn ask(request: &str) -> Result<(), String> {
    let path = requests().join(format!("{}.txt", std::process::id()));
    write_atomic(&path, request.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// Takes the requests other instances left.
pub fn asked() -> Vec<String> {
    std::fs::read_dir(requests())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "txt"))
        .filter_map(|p| {
            let text = std::fs::read_to_string(&p).ok()?;
            // One that cannot be removed would come back forever.
            std::fs::remove_file(&p).ok()?;
            Some(text)
        })
        .collect()
}

/// Starts Syringe again with administrator rights and ends this instance.
/// Returns only if Windows or the user refuses.
pub fn restart_as_admin() -> String {
    let exe = match std::env::current_exe() {
        Ok(exe) => wide(&exe.to_string_lossy()),
        Err(e) => return format!("cannot find Syringe's own file: {e}"),
    };
    release();
    let verb = wide("runas");
    let none = std::ptr::null();
    let result =
        unsafe { ShellExecuteW(0, verb.as_ptr(), exe.as_ptr(), none, none, SW_SHOWNORMAL) };
    if result > 32 {
        std::process::exit(0);
    }
    // Nobody can have taken it: the other instance never started.
    let _ = claim();
    "Windows did not give Syringe administrator rights".into()
}

/// Waits a little between two looks at keys or requests.
pub fn pause() {
    std::thread::sleep(Duration::from_millis(15));
}

// ---- roblox: links --------------------------------------------------------

const SCHEMES: [&str; 2] = ["roblox", "roblox-player"];

fn class(scheme: &str) -> String {
    format!("Software\\Classes\\{scheme}")
}

fn command_key(scheme: &str) -> String {
    class(scheme) + "\\shell\\open\\command"
}

fn check(code: i32) -> Result<(), String> {
    match code {
        0 => Ok(()),
        e => Err(format!(
            "registry: {}",
            std::io::Error::from_raw_os_error(e)
        )),
    }
}

/// The default value of a key of the current user.
fn read_key(key: &str) -> Option<String> {
    let key = wide(key);
    let mut data = vec![0u16; 4096];
    let mut size = (data.len() * 2) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            std::ptr::null(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            data.as_mut_ptr(),
            &mut size,
        )
    };
    let end = data.iter().position(|c| *c == 0)?;
    (code == 0).then(|| String::from_utf16_lossy(&data[..end]))
}

/// Creates the key if needed. An empty name is the key's default value.
fn write_key(key: &str, name: &str, text: &str) -> Result<(), String> {
    let (key, name, text) = (wide(key), wide(name), wide(text));
    check(unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            text.as_ptr(),
            (text.len() * 2) as u32,
        )
    })
}

/// What Windows runs for roblox: links now.
pub fn link_commands() -> Vec<String> {
    let commands = SCHEMES.iter().filter_map(|s| read_key(&command_key(s)));
    commands.collect()
}

/// Makes Syringe open roblox: links; returns the commands it replaced, one
/// line per scheme, or nothing if it had them already.
pub fn take_links() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let ours = format!("\"{}\" \"%1\"", exe.display());
    let earlier = SCHEMES.map(|s| read_key(&command_key(s)).unwrap_or_default());
    for scheme in SCHEMES {
        write_key(&class(scheme), "", "URL:Roblox Protocol")?;
        write_key(&class(scheme), "URL Protocol", "")?;
        write_key(&command_key(scheme), "", &ours)?;
    }
    Ok(if earlier.contains(&ours) {
        String::new()
    } else {
        earlier.join("\n")
    })
}

/// Hands roblox: links back to the previous commands.
pub fn release_links(previous: &str) -> Result<(), String> {
    // Taken when nobody had them, it is a line break: then ours just go.
    if previous.is_empty() {
        return Err("no earlier link handler is known; start Roblox once to set its own".into());
    }
    for (scheme, command) in SCHEMES.into_iter().zip(previous.split('\n')) {
        if command.is_empty() {
            let key = wide(&class(scheme));
            match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) } {
                ERROR_FILE_NOT_FOUND => {}
                code => check(code)?,
            }
        } else {
            write_key(&command_key(scheme), "", command)?;
        }
    }
    Ok(())
}
