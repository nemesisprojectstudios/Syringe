//! The Linux Roblox runtimes: where each keeps its flags and settings, how it
//! is started, and how its running client is recognised.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use ramona::platform::{self, ProcessInfo};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::flags::{Flag, Type, parse_bool};
use crate::store::{config_dir, home, write_atomic, xdg};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Family {
    /// Closed source, flags under "fflags" in its config.json.
    Sober,
    /// Mocktail and its Flatpak forks, flags in config/mocktail/fflags.json.
    Mocktail,
    /// Native binary with XDG directories.
    Tophat,
}

#[derive(Clone, Debug)]
pub struct Runtime {
    pub id: String,
    pub name: String,
    pub family: Family,
    pub flag_file: PathBuf,
    /// Roblox's own settings folder (GlobalBasicSettings_*.xml).
    pub app_data: PathBuf,
    /// Describes the installed Roblox package, where the runtime has one.
    current: PathBuf,
    /// Program and arguments that start the player.
    pub command: Vec<String>,
}

const SOBER: &str = "org.vinegarhq.Sober";
const MOCKTAIL: &str = "space.bigrat.mocktail";
const NIGHTCAP: &str = "io.github.CoderDayton.nightcap";

/// A Flatpak runtime by its application id.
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

fn tophat(program: String) -> Runtime {
    let data = xdg("XDG_DATA_HOME", ".local/share").join("Tophat");
    Runtime {
        id: "tophat".into(),
        name: "Tophat".into(),
        family: Family::Tophat,
        flag_file: xdg("XDG_CONFIG_HOME", ".config").join("Tophat/fflags.json"),
        app_data: data.join("android/data/files/appData"),
        current: data.join("payload_store/current.json"),
        command: vec![program, "launch".into()],
    }
}

/// Tophat on PATH, else the program its menu entry starts.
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
    let exec = text.lines().find_map(|l| l.strip_prefix("Exec="))?;
    let program = match exec.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => exec.split_whitespace().next()?,
    };
    Path::new(program).is_file().then(|| program.to_string())
}

/// Every installed runtime. Unknown Mocktail forks are recognised by their
/// config folder.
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
    out.extend(find_tophat().map(tophat));
    out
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
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&self.current).ok()?).ok()?;
        Some(v.get("version_name")?.as_str()?.to_string())
    }

    pub fn launch(&self, link: Option<&str>) -> Result<std::process::Child, String> {
        let mut args = self.command[1..].to_vec();
        args.extend(link.map(String::from));
        platform::launch(&self.command[0], &args)
    }

    /// The command that updates the runtime, for Flatpak ones.
    pub fn update_command(&self) -> Option<Command> {
        (self.family != Family::Tophat).then(|| {
            let mut c = Command::new("flatpak");
            c.args(["update", "-y", "--noninteractive", &self.id]);
            c
        })
    }

    fn owns(&self, p: &ProcessInfo) -> bool {
        let read = |f: &str| std::fs::read(format!("/proc/{}/{f}", p.pid)).unwrap_or_default();
        if self.family == Family::Tophat {
            let cmdline = read("cmdline");
            let arg0 = cmdline.split(|b| *b == 0).next().unwrap_or_default();
            return arg0 == b"tophat" || arg0.ends_with(b"/tophat");
        }
        String::from_utf8_lossy(&read("cgroup")).contains(&format!("app-flatpak-{}-", self.id))
    }

    /// Writes the wanted flags into the runtime's flag file. Entries Syringe
    /// did not write stay as they are; `managed` remembers what it replaced.
    /// Returns whether the file changed.
    pub fn write_flags(&self, wanted: &[&Flag], managed: &mut Managed) -> Result<bool, String> {
        let shown = self.flag_file.display();
        let mut root: Map<String, Value> = match std::fs::read_to_string(&self.flag_file) {
            Ok(text) if text.trim().is_empty() => Map::new(),
            Ok(text) => serde_json::from_str(&text)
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
        let text = serde_json::to_string_pretty(&root).unwrap_or_default() + "\n";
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
            let mode = std::fs::metadata(&path).map_err(fail)?.permissions().mode();
            let set_mode = |mode| {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).map_err(fail)
            };
            if !unlock {
                if mode & 0o200 == 0 {
                    set_mode(mode | 0o200)?;
                }
                continue;
            }
            let text = std::fs::read_to_string(&path).map_err(fail)?;
            if let Some(new) = with_framerate_cap(&text, 9999).filter(|new| *new != text) {
                write_atomic(&path, new.as_bytes()).map_err(fail)?;
            }
            set_mode(mode & !0o222)?;
        }
        Ok(())
    }
}

/// Finds the running client among the runtimes' processes.
pub fn find_game(runtimes: &[Runtime]) -> Option<Game> {
    let mut fallback = None;
    for p in platform::list_processes().ok()? {
        let Some(runtime) = runtimes.iter().find(|r| r.owns(&p)) else {
            continue;
        };
        let game = Game {
            pid: p.pid,
            runtime: runtime.id.clone(),
        };
        let maps = platform::memory_regions(p.pid).unwrap_or_default();
        if maps.iter().any(|r| is_client(&r.name)) {
            return Some(game);
        }
        // Sober may load the client without a file name in its map.
        if runtime.family == Family::Sober && p.name == "sober" {
            fallback = Some(game);
        }
    }
    fallback
}

/// Whether a mapping's name is the Roblox client library.
pub fn is_client(mapping: &str) -> bool {
    mapping.contains("/libroblox.so")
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

const SCHEMES: [&str; 2] = ["x-scheme-handler/roblox", "x-scheme-handler/roblox-player"];
const DESKTOP_FILE: &str = "syringe.desktop";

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
pub fn release_links(previous: &str) -> Result<(), String> {
    if previous.is_empty() {
        return Err("no earlier link handler is known; choose one in your desktop settings".into());
    }
    for scheme in SCHEMES {
        xdg_mime(&["default", previous, scheme])?;
    }
    Ok(())
}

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
        std::fs::write(&r.flag_file, "{\"use_opengl\": true}").unwrap();
        let mut managed = Managed::new();
        let (a, b) = (Flag::new("FFlagA", "True"), Flag::new("DFIntB", "5"));
        r.write_flags(&[&a, &b], &mut managed).unwrap();
        let read = || -> Value {
            serde_json::from_str(&std::fs::read_to_string(&r.flag_file).unwrap()).unwrap()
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
    fn links_and_desktop_entry() {
        assert!(is_roblox_link("roblox-player:1+launchmode:play"));
        assert!(is_roblox_link("roblox://placeId=1"));
        assert!(!is_roblox_link("--roblox-lib"));
        assert!(!is_roblox_link("roblox://a\nb"));
        assert!(desktop_entry("/a b/sy%r").contains("Exec=\"/a b/sy%%r\" %u\n"));
    }
}
