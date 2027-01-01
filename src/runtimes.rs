//! The Roblox runtimes: where each keeps its flags and settings, how it
//! is started, and how its running client is recognised.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::time::{Duration, Instant};

use ramona::platform::{self, MemRegion, Process};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::flags::{Flag, Type, parse_bool};
use crate::scan::{read_u32, read_u64};
use crate::store::{config_dir, write_atomic};
#[cfg(unix)]
use crate::store::{home, xdg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Closed source, flags under "fflags" in its config.json.
    Sober,
    /// Mocktail and its Flatpak forks, flags in config/mocktail/fflags.json.
    Mocktail,
    /// Native binary with XDG directories.
    Tophat,
    /// The Windows player, or a launcher that installs its own copy of it.
    Windows,
}

#[derive(Clone, Debug)]
pub struct Runtime {
    pub id: String,
    pub name: String,
    pub family: Family,
    pub flag_file: PathBuf,
    /// Roblox's own settings folder (GlobalBasicSettings_*.xml).
    pub app_data: PathBuf,
    /// Describes the installed Roblox package, where the runtime has one. On
    /// Windows the version folder itself.
    current: PathBuf,
    /// Program and arguments that start the player.
    pub command: Vec<String>,
}

#[cfg(unix)]
const SOBER: &str = "org.vinegarhq.Sober";
#[cfg(unix)]
const MOCKTAIL: &str = "space.bigrat.mocktail";
#[cfg(unix)]
const NIGHTCAP: &str = "io.github.CoderDayton.nightcap";

/// A Flatpak runtime by its application id.
#[cfg(unix)]
pub fn sandboxed(id: &str) -> Runtime {
    let var = home().join(".var/app").join(id);
    let mut command: Vec<String> = ["flatpak", "run", id].map(String::from).into();
    if id == SOBER {
        return Runtime {
            id: id.into(),
            name: "Sober".into(),
            family: Family::Sober,
            flag_file: var.join("config/sober/config.json"),
            app_data: var.join("data/sober/appData"),
            current: PathBuf::new(),
            command,
        };
    }
    if id == NIGHTCAP {
        // Without it Nightcap opens its launcher window first.
        command.push("--play".into());
    }
    Runtime {
        id: id.into(),
        name: match id {
            MOCKTAIL => "Mocktail".into(),
            NIGHTCAP => "Nightcap".into(),
            other => other.rsplit('.').next().unwrap_or(other).to_string(),
        },
        family: Family::Mocktail,
        flag_file: var.join("config/mocktail/fflags.json"),
        app_data: var.join("data/mocktail/android/data/files/appData"),
        current: var.join("data/mocktail/current.json"),
        command,
    }
}

/// `config` and `data` are Tophat's own folders.
fn tophat(program: String, config: &Path, data: &Path) -> Runtime {
    Runtime {
        id: "tophat".into(),
        name: "Tophat".into(),
        family: Family::Tophat,
        flag_file: config.join("fflags.json"),
        app_data: data.join("android/data/files/appData"),
        current: data.join("payload_store/current.json"),
        command: vec![program, "launch".into()],
    }
}

/// Tophat on PATH, else the program its menu entry starts.
#[cfg(unix)]
fn find_tophat() -> Option<String> {
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|d| d.join("tophat"))
            .find(|p| p.is_file())
    });
    if let Some(p) = on_path {
        return Some(p.to_string_lossy().into_owned());
    }
    let entry = xdg("XDG_DATA_HOME", ".local/share").join("applications/tophat.desktop");
    let text = std::fs::read_to_string(entry).ok()?;
    program_of(text.lines().find_map(|l| l.strip_prefix("Exec="))?)
}

/// The program a command line starts, if it exists.
fn program_of(command: &str) -> Option<String> {
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => command.split_whitespace().next()?,
    };
    Path::new(program).is_file().then(|| program.to_string())
}

/// Every installed runtime. Unknown Mocktail forks are recognised by their
/// config folder.
#[cfg(unix)]
pub fn detect() -> Vec<Runtime> {
    let installed = |id: &str| {
        [
            PathBuf::from("/var/lib/flatpak/app"),
            home().join(".local/share/flatpak/app"),
        ]
        .iter()
        .any(|d| d.join(id).is_dir())
    };
    let mut ids: Vec<String> = [SOBER, MOCKTAIL, NIGHTCAP].map(String::from).into();
    if let Ok(apps) = std::fs::read_dir(home().join(".var/app")) {
        for app in apps.flatten() {
            let id = app.file_name().to_string_lossy().into_owned();
            if app.path().join("config/mocktail").is_dir() && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    let mut out: Vec<Runtime> = ids
        .iter()
        .filter(|id| installed(id))
        .map(|id| sandboxed(id))
        .collect();
    out.extend(find_tophat().map(|program| {
        tophat(
            program,
            &xdg("XDG_CONFIG_HOME", ".config").join("Tophat"),
            &xdg("XDG_DATA_HOME", ".local/share").join("Tophat"),
        )
    }));
    out
}

/// Every installed runtime.
#[cfg(windows)]
pub fn detect() -> Vec<Runtime> {
    let mut out =
        std::env::var_os("LOCALAPPDATA").map_or_else(Vec::new, |d| windows_runtimes(Path::new(&d)));
    if let Some(roaming) = std::env::var_os("APPDATA") {
        // Tophat has no installer. What opens Roblox links tells where it is,
        // or what did before Syringe took them.
        let mut commands = crate::windows::link_commands();
        let settings = std::fs::read_to_string(config_dir().join("settings.json"));
        let settings: Value =
            serde_json::from_str(&settings.unwrap_or_default()).unwrap_or_default();
        let earlier = settings["previous_handler"].as_str().unwrap_or_default();
        commands.extend(earlier.lines().map(String::from));
        out.extend(windows_tophat(Path::new(&roaming), &commands));
    }
    out
}

/// Tophat below %APPDATA%, where it makes its folder at the first start.
/// `commands` may start it; otherwise it has to be on PATH to be launched.
pub fn windows_tophat(roaming: &Path, commands: &[String]) -> Option<Runtime> {
    let folder = roaming.join("Tophat");
    let program = commands
        .iter()
        .filter_map(|c| program_of(c))
        .find(|p| is_tophat(p.rsplit(['\\', '/']).next().unwrap_or_default()))
        .unwrap_or_else(|| "tophat.exe".into());
    folder.is_dir().then(|| tophat(program, &folder, &folder))
}

fn is_tophat(file_name: &str) -> bool {
    let name = file_name.to_ascii_lowercase();
    name.starts_with("tophat") && name.ends_with(".exe")
}

const PLAYER: &str = "RobloxPlayerBeta.exe";
/// Folder in %LOCALAPPDATA%, and the folder in it that holds the versions.
/// The first is Roblox itself, the others replace its launcher.
const LAUNCHERS: [(&str, &str); 6] = [
    ("Roblox", "Versions"),
    ("Bloxstrap", "Versions"),
    ("Fishstrap", "Versions"),
    ("Froststrap", "Versions"),
    ("Voidstrap", "RblxVersions"),
    ("Plexity", "Versions"),
];

/// The Windows installs below %LOCALAPPDATA%, each at its newest version.
pub fn windows_runtimes(local: &Path) -> Vec<Runtime> {
    let newest = |versions: PathBuf| {
        let folders = std::fs::read_dir(versions).ok()?.flatten();
        // Folder times change with every flag file, the player's does not.
        let dated = folders.filter_map(|e| {
            let player = std::fs::metadata(e.path().join(PLAYER)).ok()?;
            Some((player.modified().ok()?, e.path()))
        });
        dated.max().map(|(_, path)| path)
    };
    let runtime = |(name, versions): (&str, &str)| {
        let home = local.join(name);
        let current = newest(home.join(versions))?;
        let launcher = home.join(format!("{name}.exe"));
        // Launchers copy this folder over every version they start.
        let modifications = home.join("Modifications");
        let settings = if modifications.is_dir() {
            &modifications
        } else {
            &current
        };
        let (program, argument) = if launcher.is_file() {
            (launcher, "-player")
        } else {
            (current.join(PLAYER), "-app")
        };
        Some(Runtime {
            id: name.to_lowercase(),
            name: name.into(),
            family: Family::Windows,
            flag_file: settings.join("ClientSettings/ClientAppSettings.json"),
            app_data: local.join("Roblox"),
            command: vec![program.to_string_lossy().into_owned(), argument.into()],
            current,
        })
    };
    LAUNCHERS.into_iter().filter_map(runtime).collect()
}

/// A process that has the Roblox client loaded.
#[derive(Clone, Debug, PartialEq)]
pub struct Game {
    pub pid: u32,
    pub runtime: String,
}

impl Runtime {
    /// Version name of the Roblox package it will start.
    pub fn roblox_version(&self) -> Option<String> {
        if self.family == Family::Windows {
            return Some(self.current.file_name()?.to_string_lossy().into_owned());
        }
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&self.current).ok()?).ok()?;
        Some(v.get("version_name")?.as_str()?.to_string())
    }

    pub fn launch(&self, link: Option<&str>) -> Result<std::process::Child, String> {
        let mut args = self.command[1..].to_vec();
        if link.is_some() {
            // Opens the start page; a link takes its place.
            args.retain(|a| a != "-app");
        }
        args.extend(link.map(String::from));
        platform::launch(&self.command[0], &args)
    }

    /// The command that updates the runtime, for Flatpak ones.
    pub fn update_command(&self) -> Option<Command> {
        matches!(self.family, Family::Sober | Family::Mocktail).then(|| {
            let mut c = Command::new("flatpak");
            c.args(["update", "-y", "--noninteractive", &self.id]);
            c
        })
    }

    /// Writes the wanted flags into the runtime's flag file. Entries Syringe
    /// did not write stay as they are; `managed` remembers what it replaced.
    /// Returns whether the file changed.
    pub fn write_flags(&self, wanted: &[&Flag], managed: &mut Managed) -> Result<bool, String> {
        let shown = self.flag_file.display();
        let text = std::fs::read_to_string(&self.flag_file);
        // Sober's own file opens with comments; they stay.
        let header = match &text {
            Ok(text) => split_header(text).0.to_string(),
            Err(_) => String::new(),
        };
        let mut root: Map<String, Value> = match text {
            Ok(text) if text.trim().is_empty() => Map::new(),
            Ok(text) => serde_json::from_str(split_header(&text).1)
                .map_err(|e| format!("{shown} is not valid JSON, left alone: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if wanted.is_empty() {
                    managed.remove(&self.id);
                    return Ok(false);
                }
                Map::new()
            }
            Err(e) => return Err(format!("cannot read {shown}: {e}")),
        };
        let wanted: Vec<(String, Value)> = wanted
            .iter()
            .map(|f| (f.name.clone(), self.file_value(f)))
            .collect();
        let before = root.clone();
        let entries = managed.entry(self.id.clone()).or_default();
        if self.family == Family::Sober {
            let had_section = root.contains_key("fflags");
            let section = root.entry("fflags").or_insert_with(|| json!({}));
            let map = section
                .as_object_mut()
                .ok_or_else(|| format!("\"fflags\" in {shown} is not an object"))?;
            merge_flags(map, &wanted, entries);
            if map.is_empty() && !had_section {
                root.remove("fflags");
            }
        } else {
            merge_flags(&mut root, &wanted, entries);
        }
        if root == before {
            return Ok(false);
        }
        let text = header + &serde_json::to_string_pretty(&root).unwrap_or_default() + "\n";
        write_atomic(&self.flag_file, text.as_bytes())
            .map_err(|e| format!("cannot write {shown}: {e}"))?;
        Ok(true)
    }

    fn file_value(&self, flag: &Flag) -> Value {
        let value = flag.value.trim();
        match (self.family, flag.kind) {
            // Sober documents its flags as booleans and integers.
            (Family::Sober, Type::Bool) => json!(parse_bool(value) == Some(true)),
            (Family::Sober, Type::Int) => value
                .parse::<i64>()
                .map_or_else(|_| json!(value), |n| json!(n)),
            // As the launchers write them.
            (Family::Windows, Type::Bool) if parse_bool(value) == Some(true) => json!("True"),
            (Family::Windows, Type::Bool) => json!("False"),
            (_, Type::Bool) => json!(value.to_ascii_lowercase()),
            (_, Type::String) => json!(flag.value),
            _ => json!(value),
        }
    }

    fn settings_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(&self.app_data)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                name.starts_with("GlobalBasicSettings_") && name.ends_with(".xml")
            })
            .collect()
    }

    /// Unlocked: raises Roblox's own frame cap and makes the file read-only so
    /// the client cannot lower it again. Locked: makes it writable again.
    pub fn set_fps_unlock(&self, unlock: bool) -> Result<(), String> {
        for path in self.settings_files() {
            let fail = |e: std::io::Error| format!("{}: {e}", path.display());
            set_writable(&path, true).map_err(fail)?;
            if !unlock {
                continue;
            }
            let text = std::fs::read_to_string(&path).map_err(fail)?;
            if let Some(new) = with_framerate_cap(&text, 9999).filter(|new| *new != text) {
                write_atomic(&path, new.as_bytes()).map_err(fail)?;
            }
            set_writable(&path, false).map_err(fail)?;
        }
        Ok(())
    }
}

fn set_writable(path: &Path, writable: bool) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.readonly() != writable {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let mode = permissions.mode();
        permissions.set_mode(if writable {
            mode | 0o200
        } else {
            mode & !0o222
        });
    }
    #[cfg(windows)]
    permissions.set_readonly(!writable);
    std::fs::set_permissions(path, permissions)
}

/// Splits off the comment lines a JSON file starts with.
fn split_header(text: &str) -> (&str, &str) {
    let len = text
        .split_inclusive('\n')
        .take_while(|l| l.trim_start().starts_with("//"))
        .map(str::len)
        .sum();
    text.split_at(len)
}

/// Finds the running client among the runtimes' processes.
#[cfg(unix)]
pub fn find_game(runtimes: &[Runtime]) -> Option<Game> {
    Finder::default().find(runtimes)
}

/// Looks for the client again and again. Nearly all processes have nothing to
/// do with Roblox, so they are not examined every time.
#[cfg(windows)]
#[derive(Default)]
pub struct Finder;

#[cfg(windows)]
impl Finder {
    pub fn find(&mut self, runtimes: &[Runtime]) -> Option<Game> {
        find_game(runtimes)
    }
}

/// Looks for the client again and again. Nearly all processes have nothing to
/// do with Roblox, so they are not examined every time.
#[cfg(unix)]
#[derive(Default)]
pub struct Finder {
    /// The process id the kernel gave out last, also to a thread.
    newest: u32,
    /// When each process was first seen.
    seen: HashMap<u32, Instant>,
    /// Processes of a runtime, and the runtime's place in the list.
    owned: BTreeMap<u32, usize>,
    examined_all: Option<Instant>,
}

#[cfg(unix)]
impl Finder {
    pub fn find(&mut self, runtimes: &[Runtime]) -> Option<Game> {
        /// A process may still turn into another program or move to its
        /// sandbox's group while it is this young.
        const YOUNG: Duration = Duration::from_secs(2);
        /// Programs started in an old shell with `exec` keep its id.
        const ALL: Duration = Duration::from_secs(2);

        let now = Instant::now();
        let all = self.examined_all.is_none_or(|t| now - t >= ALL);
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        let newest = load.trim_end().rsplit(' ').next();
        let newest: u32 = newest.and_then(|n| n.parse().ok()).unwrap_or_default();
        let before = std::mem::replace(&mut self.newest, newest);
        if !all {
            // Ids are given out in order; below the last one they started over,
            // and the next look at all processes finds those.
            for pid in before + 1..=newest {
                self.seen.entry(pid).or_insert(now);
            }
        } else {
            let pids: HashSet<u32> = std::fs::read_dir("/proc")
                .ok()?
                .flatten()
                .filter_map(|e| e.file_name().to_str()?.parse().ok())
                .collect();
            self.seen.retain(|pid, _| pids.contains(pid));
            self.owned.retain(|pid, _| pids.contains(pid));
            for pid in pids {
                self.seen.entry(pid).or_insert(now);
            }
        }
        let groups: Vec<Option<String>> = runtimes
            .iter()
            .map(|r| (r.family != Family::Tophat).then(|| format!("app-flatpak-{}-", r.id)))
            .collect();
        for (pid, first) in &self.seen {
            if !all && now - *first >= YOUNG {
                continue;
            }
            // A thread has its process's files, but is none itself.
            match owner(*pid, &groups).filter(|_| all || leads(*pid)) {
                Some(i) => self.owned.insert(*pid, i),
                None => self.owned.remove(pid),
            };
        }
        if all {
            self.examined_all = Some(now);
        }
        self.owned.iter().find_map(|(pid, i)| {
            let maps = platform::memory_regions(*pid).ok()?;
            (!client_regions(&maps).is_empty()).then(|| Game {
                pid: *pid,
                runtime: runtimes[*i].id.clone(),
            })
        })
    }
}

/// Whether a client may still be starting.
pub fn is_young(pid: u32) -> bool {
    let started = || {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name before it may hold spaces. In hundredths of a second.
        let start: f64 = stat.rsplit(')').next()?.split(' ').nth(20)?.parse().ok()?;
        let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
        let uptime: f64 = uptime.split(' ').next()?.parse().ok()?;
        Some(uptime - start / 100.0)
    };
    // Unknown, as always on Windows: better wait for nothing.
    started().is_none_or(|age| age < 15.0)
}

/// Whether the id is a process and not one of its threads.
#[cfg(unix)]
fn leads(pid: u32) -> bool {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    status.contains(&format!("\nTgid:\t{pid}\n"))
}

/// Which runtime a process belongs to. `groups`: what the control group of
/// each contains; None for Tophat, which is known by its name.
#[cfg(unix)]
fn owner(pid: u32, groups: &[Option<String>]) -> Option<usize> {
    let mut buf = [0; 4096];
    let mut read = |f: &str| {
        let mut file = std::fs::File::open(format!("/proc/{pid}/{f}")).ok()?;
        let len = file.read(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf[..len]).into_owned())
    };
    // Empty for the kernel's own threads, often half of the list.
    let command = read("cmdline").filter(|c| !c.is_empty())?;
    let program = command.split('\0').next().unwrap_or_default();
    let tophat = program == "tophat" || program.ends_with("/tophat");
    let group = groups
        .iter()
        .any(Option::is_some)
        .then(|| read("cgroup"))
        .flatten()
        .unwrap_or_default();
    groups.iter().position(|g| match g {
        None => tophat,
        Some(name) => group.contains(name),
    })
}

/// Finds the running client. The player's path tells which install it belongs
/// to; when Windows refuses access, attaching reports why.
#[cfg(windows)]
pub fn find_game(runtimes: &[Runtime]) -> Option<Game> {
    platform::list_processes().ok()?.iter().find_map(|p| {
        let runtime = if p.name.eq_ignore_ascii_case(PLAYER) {
            player_runtime(runtimes, p.pid)
        } else if is_tophat(&p.name) {
            // Its launcher window and web pages are processes of this name too.
            let plays = match open_client(p.pid) {
                Ok(process) => client_memory(&process).is_ok_and(|r| !r.is_empty()),
                Err(_) => true,
            };
            runtimes
                .iter()
                .find(|r| plays && r.family == Family::Tophat)
        } else {
            None
        }?;
        Some(Game {
            pid: p.pid,
            runtime: runtime.id.clone(),
        })
    })
}

#[cfg(windows)]
fn player_runtime(runtimes: &[Runtime], pid: u32) -> Option<&Runtime> {
    let maps = open_client(pid)
        .and_then(|p| p.regions())
        .unwrap_or_default();
    let client = windows_client_regions(&maps);
    let path = client.first().map_or("", |r| r.name.as_str());
    let versions = |r: &&Runtime| {
        r.current
            .parent()
            .is_some_and(|dir| Path::new(path).starts_with(dir))
    };
    let mut players = runtimes.iter().filter(|r| r.family == Family::Windows);
    players.clone().find(versions).or_else(|| players.next())
}

/// Whether this is the Windows player, and not the Android client in Tophat.
pub fn is_player(pid: u32) -> bool {
    cfg!(windows) && platform::process_name(pid).is_some_and(|n| n.eq_ignore_ascii_case(PLAYER))
}

/// Access rights for the player: change, read and write its memory. Hyperion is
/// reported to refuse requests that also ask to query the process (0x400), which
/// Ramona does by default. Tophat has no such protection, and finding the client
/// in it takes that query.
const PLAYER_RIGHT: u32 = 0x38;

pub fn open_client(pid: u32) -> Result<Process, String> {
    Process::open_with(pid, is_player(pid).then_some(PLAYER_RIGHT))
}

/// The mappings of the Android client library in a runtime's process.
pub fn client_memory(process: &Process) -> Result<Vec<MemRegion>, String> {
    let all = process.regions()?;
    Ok(if cfg!(windows) {
        let read = |addr, buf: &mut [u8]| process.read(addr, buf).is_ok();
        unnamed_client_regions(&all, &read)
    } else {
        client_regions(&all)
    })
}

/// On Windows, Tophat copies the library into memory that has no name. Its own
/// header, at the start, tells how long it is.
pub fn unnamed_client_regions(
    all: &[MemRegion],
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> Vec<MemRegion> {
    // Windows places every allocation at a multiple of this.
    const GRANULARITY: u64 = 0x10000;
    let readable = |r: &&MemRegion| r.name.is_empty() && r.perms.starts_with('r');
    let starts = all
        .iter()
        .filter(readable)
        .filter(|r| r.start % GRANULARITY == 0);
    starts
        .filter_map(|r| {
            let mut head = [0; 0x1000];
            let size = read(r.start, &mut head).then(|| client_size(&head))??;
            let image = r.start..r.start.checked_add(size)?;
            let inside = all.iter().filter(|r| image.contains(&r.start));
            Some(inside.filter(readable).cloned().collect::<Vec<_>>())
        })
        // The library's file may be mapped as well, but not to run.
        .find(|image| image.iter().any(|r| r.perms.contains('x')))
        .unwrap_or_default()
}

/// Bytes an ELF library takes in memory, if its code is as large as the
/// client's. `head` is its first page.
fn client_size(head: &[u8; 0x1000]) -> Option<u64> {
    const LOAD: u32 = 1;
    const EXECUTE: u32 = 1;
    const ENTRY: usize = 56;
    if !head.starts_with(b"\x7fELF\x02\x01") {
        return None;
    }
    let table = head.get(usize::try_from(read_u64(&head[32..])).ok()?..)?;
    let count = usize::from(u16::from_le_bytes([head[56], head[57]]));
    let loads = table
        .as_chunks::<ENTRY>()
        .0
        .iter()
        .take(count)
        .filter(|e| read_u32(&e[..]) == LOAD);
    let code = loads
        .clone()
        .any(|e| read_u32(&e[4..]) & EXECUTE != 0 && read_u64(&e[40..]) >= MIN_CLIENT_CODE);
    let end = loads
        .filter_map(|e| read_u64(&e[16..]).checked_add(read_u64(&e[40..])))
        .max()?;
    code.then_some(end)
}

/// The mappings of the Windows player's own image.
pub fn windows_client_regions(all: &[MemRegion]) -> Vec<MemRegion> {
    let file = |r: &&MemRegion| {
        let name = r.name.rsplit(['\\', '/']).next().unwrap_or_default();
        name.eq_ignore_ascii_case(PLAYER)
    };
    all.iter().filter(file).cloned().collect()
}

/// Sober loads the client from a memory file, whose name differs by version.
const MEMORY_FILE: &str = "/memfd:";
/// The client's code is over 100 MiB; graphics drivers use small memory files.
const MIN_CLIENT_CODE: u64 = 64 << 20;

/// The readable mappings of the Roblox client library, with the zero-filled
/// data directly behind them. Never anything else: reading gigabytes of a
/// game's other memory can stall it.
pub fn client_regions(all: &[MemRegion]) -> Vec<MemRegion> {
    let named = |r: &MemRegion| r.name.contains("/libroblox.so");
    let has_name = all.iter().any(named);
    let mut out: Vec<MemRegion> = Vec::new();
    let mut end = None;
    let mut zeroed = false;
    for r in all {
        let follows = end == Some(r.start);
        let library = if has_name {
            named(r)
        } else if let Some(first) = out.first() {
            follows && r.name == first.name
        } else {
            r.name.starts_with(MEMORY_FILE)
                && r.perms.contains('x')
                && r.end - r.start >= MIN_CLIENT_CODE
        };
        let anonymous = follows && r.name == "[anon]";
        let zeroes = anonymous && r.perms.starts_with("rw");
        let gap = anonymous && !has_name && !zeroed && r.perms.starts_with("---");
        if library || zeroes || gap {
            end = Some(r.end);
            zeroed |= zeroes;
            if r.perms.starts_with('r') {
                out.push(r.clone());
            }
        }
    }
    out
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Replaced {
    /// What the file held before, null when the name was absent.
    prior: Option<Value>,
    ours: Value,
}

/// Per runtime: flag name -> what Syringe replaced.
pub type Managed = BTreeMap<String, BTreeMap<String, Replaced>>;

pub fn load_managed() -> Managed {
    std::fs::read_to_string(config_dir().join("managed.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_managed(managed: &Managed) -> Result<(), String> {
    let text = serde_json::to_string_pretty(managed).unwrap_or_default();
    write_atomic(&config_dir().join("managed.json"), text.as_bytes())
        .map_err(|e| format!("cannot save managed.json: {e}"))
}

fn merge_flags(
    map: &mut Map<String, Value>,
    wanted: &[(String, Value)],
    managed: &mut BTreeMap<String, Replaced>,
) {
    managed.retain(|name, entry| {
        if wanted.iter().any(|(n, _)| n == name) {
            return true;
        }
        // Edited by someone else since: theirs now.
        if map.get(name) == Some(&entry.ours) {
            match entry.prior.take() {
                Some(prior) => map.insert(name.clone(), prior),
                None => map.shift_remove(name),
            };
        }
        false
    });
    for (name, value) in wanted {
        let current = map.get(name).cloned();
        let prior = match managed.remove(name) {
            Some(entry) if current.as_ref() == Some(&entry.ours) => entry.prior,
            _ => current,
        };
        map.insert(name.clone(), value.clone());
        managed.insert(
            name.clone(),
            Replaced {
                prior,
                ours: value.clone(),
            },
        );
    }
}

fn with_framerate_cap(text: &str, cap: u32) -> Option<String> {
    const TAG: &str = "<int name=\"FramerateCap\">";
    if let Some(i) = text.find(TAG) {
        let start = i + TAG.len();
        let end = start + text[start..].find("</int>")?;
        return Some(format!("{}{cap}{}", &text[..start], &text[end..]));
    }
    let i = text.find("<Properties>")? + "<Properties>".len();
    Some(format!(
        "{}\n\t\t\t{TAG}{cap}</int>{}",
        &text[..i],
        &text[i..]
    ))
}

#[cfg(unix)]
const SCHEMES: [&str; 2] = ["x-scheme-handler/roblox", "x-scheme-handler/roblox-player"];
#[cfg(unix)]
const DESKTOP_FILE: &str = "syringe.desktop";

#[cfg(unix)]
fn xdg_mime(args: &[&str]) -> Result<String, String> {
    let out = Command::new("xdg-mime")
        .args(args)
        .output()
        .map_err(|e| format!("cannot run xdg-mime: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "xdg-mime: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(unix)]
fn desktop_entry(exe: &str) -> String {
    let mut quoted = String::new();
    for c in exe.chars() {
        match c {
            '"' | '\\' | '$' | '`' => quoted.extend(['\\', '\\', c]),
            '%' => quoted.push_str("%%"),
            c => quoted.push(c),
        }
    }
    format!(
        "[Desktop Entry]\nType=Application\nName=Syringe\nComment=Roblox FastFlag manager\n\
         Exec=\"{quoted}\" %u\nTerminal=false\nCategories=Game;Utility;\n\
         MimeType={};\n",
        SCHEMES.join(";")
    )
}

/// Makes Syringe open roblox: links; returns the handler it replaced.
#[cfg(unix)]
pub fn take_links() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path = xdg("XDG_DATA_HOME", ".local/share")
        .join("applications")
        .join(DESKTOP_FILE);
    write_atomic(&path, desktop_entry(&exe.to_string_lossy()).as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    let previous = xdg_mime(&["query", "default", SCHEMES[1]])?;
    for scheme in SCHEMES {
        xdg_mime(&["default", DESKTOP_FILE, scheme])?;
    }
    Ok(if previous == DESKTOP_FILE {
        String::new()
    } else {
        previous
    })
}

/// Hands roblox: links back to the previous handler.
#[cfg(unix)]
pub fn release_links(previous: &str) -> Result<(), String> {
    if previous.is_empty() {
        return Err("no earlier link handler is known; choose one in your desktop settings".into());
    }
    for scheme in SCHEMES {
        xdg_mime(&["default", previous, scheme])?;
    }
    Ok(())
}

#[cfg(windows)]
pub use crate::windows::{release_links, take_links};

/// Only Roblox links may reach a runtime's command line.
pub fn is_roblox_link(text: &str) -> bool {
    ["roblox:", "roblox-player:"]
        .iter()
        .any(|s| text.starts_with(s))
        && !text.contains(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime(family: Family, name: &str) -> Runtime {
        let dir = std::env::temp_dir().join(format!("syringe-rt-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Runtime {
            id: name.into(),
            name: name.into(),
            family,
            flag_file: dir.join("flags.json"),
            app_data: dir.clone(),
            current: dir.join("current.json"),
            command: vec![],
        }
    }

    #[test]
    fn keeps_the_users_own_flags() {
        let r = runtime(Family::Mocktail, "mock");
        let original = "{\n  \"FFlagMine\": \"true\",\n  \"DFIntShared\": \"3\"\n}\n";
        std::fs::write(&r.flag_file, original).unwrap();
        let read = || std::fs::read_to_string(&r.flag_file).unwrap();
        let mut managed = Managed::new();

        let (a, b) = (Flag::new("DFIntShared", "9"), Flag::new("FFlagNew", "True"));
        assert!(r.write_flags(&[&a, &b], &mut managed).unwrap());
        let v: Value = serde_json::from_str(&read()).unwrap();
        assert_eq!(
            v,
            json!({"FFlagMine": "true", "DFIntShared": "9", "FFlagNew": "true"})
        );
        // Writing twice must not mistake our value for the user's.
        assert!(!r.write_flags(&[&a, &b], &mut managed).unwrap());
        let a2 = Flag::new("DFIntShared", "10");
        r.write_flags(&[&a2], &mut managed).unwrap();
        r.write_flags(&[], &mut managed).unwrap();
        assert_eq!(read(), original);

        // An entry the user changed after us is theirs.
        r.write_flags(&[&b], &mut managed).unwrap();
        std::fs::write(&r.flag_file, "{\"FFlagNew\": \"false\"}").unwrap();
        r.write_flags(&[], &mut managed).unwrap();
        assert!(read().contains("false"));

        std::fs::write(&r.flag_file, "{broken").unwrap();
        assert!(r.write_flags(&[&a], &mut managed).is_err());
        assert_eq!(read(), "{broken");
        std::fs::remove_dir_all(&r.app_data).unwrap();
    }

    #[test]
    fn sober_flags_live_in_a_section() {
        let r = runtime(Family::Sober, "sober");
        let header = "// !!! STOP !!!\n// Read the \"manual\".\n";
        std::fs::write(&r.flag_file, format!("{header}{{\"use_opengl\": true}}")).unwrap();
        let mut managed = Managed::new();
        let (a, b) = (Flag::new("FFlagA", "True"), Flag::new("DFIntB", "5"));
        r.write_flags(&[&a, &b], &mut managed).unwrap();
        let read = || -> Value {
            let text = std::fs::read_to_string(&r.flag_file).unwrap();
            serde_json::from_str(text.strip_prefix(header).unwrap()).unwrap()
        };
        assert_eq!(
            read(),
            json!({"use_opengl": true, "fflags": {"FFlagA": true, "DFIntB": 5}})
        );
        r.write_flags(&[], &mut managed).unwrap();
        assert_eq!(read(), json!({"use_opengl": true, "fflags": {}}));
        std::fs::remove_dir_all(&r.app_data).unwrap();
    }

    #[test]
    fn finds_the_client_library() {
        let regions = |rows: &[(u64, u64, &str, &str)]| -> Vec<MemRegion> {
            let mut start = 0x7000_0000;
            rows.iter()
                .map(|(gap, len, perms, name)| {
                    start += gap;
                    let r = MemRegion {
                        start,
                        end: start + len,
                        perms: perms.to_string(),
                        name: name.to_string(),
                    };
                    start = r.end;
                    r
                })
                .collect()
        };
        const MB: u64 = 1 << 20;
        // As mapped by Sober 1.8 with Roblox 2.750.
        let mut sober = regions(&[
            (
                0,
                78 * MB,
                "r-xp",
                "/usr/lib/libnvidia-gpucomp.so.620.85.02",
            ),
            (0, 2 * MB, "r-xp", "/memfd: (deleted)"),
            (0, 7 * MB, "rw-p", "[anon]"),
            (0, 110 * MB, "r-xp", "/memfd: (deleted)"),
            (0, 0x3000, "---p", "[anon]"),
            (0, 5 * MB, "r--p", "/memfd: (deleted)"),
            (0, 0x3000, "---p", "[anon]"),
            (0, MB, "rw-p", "/memfd: (deleted)"),
            (0, 16 * MB, "rw-p", "[anon]"),
            (0, 0x1000, "---p", "[anon]"),
            (0, 200 * MB, "rw-p", "[anon]"),
        ]);
        let found = client_regions(&sober);
        let sizes: Vec<u64> = found.iter().map(|r| (r.end - r.start) / MB).collect();
        assert_eq!(sizes, [110, 5, 1, 16]);
        // Sober's helper processes hold no client.
        assert!(client_regions(&sober[..3]).is_empty());
        // Sober 1.9 names the memory file.
        for r in &mut sober[3..] {
            r.name = r.name.replace("memfd:", "memfd:libroblox.so");
        }
        let renamed = client_regions(&sober);
        assert!(
            found
                .iter()
                .map(|r| r.start)
                .eq(renamed.iter().map(|r| r.start))
        );

        let named = regions(&[
            (0, 110 * MB, "r-xp", "/x/libroblox.so"),
            (0, MB, "rw-p", "/x/libroblox.so"),
            (0, 16 * MB, "rw-p", "[anon]"),
            (MB, 90 * MB, "r-xp", "/memfd: (deleted)"),
        ]);
        assert_eq!(client_regions(&named).len(), 3);
    }

    #[test]
    fn frame_cap() {
        let r = runtime(Family::Tophat, "fps");
        let file = r.app_data.join("GlobalBasicSettings_13.xml");
        let xml = "<Properties>\n\t<int name=\"FramerateCap\">-1</int>\n</Properties>";
        std::fs::write(&file, xml).unwrap();
        r.set_fps_unlock(true).unwrap();
        r.set_fps_unlock(true).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains("\"FramerateCap\">9999</int>"));
        assert!(std::fs::metadata(&file).unwrap().permissions().readonly());
        r.set_fps_unlock(false).unwrap();
        assert!(!std::fs::metadata(&file).unwrap().permissions().readonly());
        assert!(
            with_framerate_cap("<Properties></Properties>", 5)
                .unwrap()
                .contains(">5</int>")
        );
        assert!(with_framerate_cap("nothing", 5).is_none());
        std::fs::remove_dir_all(&r.app_data).unwrap();
    }

    #[test]
    fn finds_windows_installs() {
        let dir = std::env::temp_dir().join(format!("syringe-win-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(windows_runtimes(&dir).is_empty());
        for path in [
            "Roblox/Versions/version-1/RobloxPlayerBeta.exe",
            "Roblox/Versions/version-studio/RobloxStudioBeta.exe",
            "Bloxstrap/Versions/version-2/RobloxPlayerBeta.exe",
            "Bloxstrap/Modifications/ClientSettings/ClientAppSettings.json",
            "Bloxstrap/Bloxstrap.exe",
        ] {
            write_atomic(&dir.join(path), b"{}").unwrap();
        }
        let found = windows_runtimes(&dir);
        let ids: Vec<&str> = found.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["roblox", "bloxstrap"]);
        assert_eq!(found[0].roblox_version().as_deref(), Some("version-1"));
        assert_eq!(found[0].command[1], "-app");
        assert_eq!(found[1].command[1], "-player");

        let mut managed = Managed::new();
        let (a, b) = (Flag::new("FFlagA", "true"), Flag::new("DFIntB", "1"));
        for r in &found {
            r.write_flags(&[&a, &b], &mut managed).unwrap();
        }
        for path in [
            "Roblox/Versions/version-1/ClientSettings/ClientAppSettings.json",
            "Bloxstrap/Modifications/ClientSettings/ClientAppSettings.json",
        ] {
            let text = std::fs::read_to_string(dir.join(path)).unwrap();
            let v: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(v, json!({"FFlagA": "True", "DFIntB": "1"}));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_tophat_on_windows() {
        let dir = std::env::temp_dir().join(format!("syringe-hat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(windows_tophat(&dir, &[]).is_none());
        let exe = dir.join("my apps/Tophat.exe");
        let manifest = dir.join("Tophat/payload_store/current.json");
        write_atomic(&exe, b"").unwrap();
        write_atomic(&manifest, br#"{"version_name": "2.750"}"#).unwrap();
        assert_eq!(windows_tophat(&dir, &[]).unwrap().command[0], "tophat.exe");

        let exe = exe.to_string_lossy().into_owned();
        let commands = [String::new(), format!("\"{exe}\" open \"%1\"")];
        let r = windows_tophat(&dir, &commands).unwrap();
        assert_eq!(r.command, [exe.as_str(), "launch"]);
        assert_eq!(r.roblox_version().as_deref(), Some("2.750"));
        r.write_flags(&[&Flag::new("FFlagA", "True")], &mut Managed::new())
            .unwrap();
        let text = std::fs::read_to_string(dir.join("Tophat/fflags.json")).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v, json!({"FFlagA": "true"}));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_the_client_in_unnamed_memory() {
        const MB: u64 = 1 << 20;
        let header = |code: u64| {
            let mut head = vec![0u8; 0x1000];
            head[..6].copy_from_slice(b"\x7fELF\x02\x01");
            head[32] = 64;
            head[56] = 3;
            // Type, flags, address, size in memory.
            let segments = [
                (1u32, 4u32, 0, 5 * MB),
                (1, 5, 5 * MB, code),
                (1, 6, 5 * MB + code, 9 * MB),
            ];
            for (i, (kind, flags, address, size)) in segments.into_iter().enumerate() {
                let at = 64 + i * 56;
                head[at..at + 4].copy_from_slice(&kind.to_le_bytes());
                head[at + 4..at + 8].copy_from_slice(&flags.to_le_bytes());
                head[at + 16..at + 24].copy_from_slice(&address.to_le_bytes());
                head[at + 40..at + 48].copy_from_slice(&size.to_le_bytes());
            }
            head
        };
        let region = |start: u64, size: u64, perms: &str| MemRegion {
            start: start * MB,
            end: (start + size) * MB,
            perms: perms.into(),
            name: String::new(),
        };
        let client = [
            region(1000, 5, "r--"),
            region(1005, 110, "r-x"),
            region(1115, 8, "rw-"),
            region(1123, 1, "---"),
        ];
        let all = [
            // The same file, mapped only to read; then a small library.
            &[
                region(100, 124, "r--"),
                region(300, 5, "r--"),
                region(305, 2, "r-x"),
            ][..],
            &client,
            // Somebody else's memory right behind it.
            &[region(1124, 50, "rw-")],
        ]
        .concat();
        let read = |addr: u64, buf: &mut [u8]| {
            let head = match addr / MB {
                100 | 1000 => header(110 * MB),
                300 => header(2 * MB),
                _ => return false,
            };
            buf.copy_from_slice(&head);
            true
        };
        let found = unnamed_client_regions(&all, &read);
        let starts =
            |regions: &[MemRegion]| -> Vec<u64> { regions.iter().map(|r| r.start).collect() };
        assert_eq!(starts(&found), starts(&client[..3]));
        assert!(unnamed_client_regions(&all[..3], &read).is_empty());
    }

    #[test]
    fn links_and_desktop_entry() {
        assert!(is_roblox_link("roblox-player:1+launchmode:play"));
        assert!(is_roblox_link("roblox://placeId=1"));
        assert!(!is_roblox_link("--roblox-lib"));
        assert!(!is_roblox_link("roblox://a\nb"));
        #[cfg(unix)]
        assert!(desktop_entry("/a b/sy%r").contains("Exec=\"/a b/sy%%r\" %u\n"));
    }
}
