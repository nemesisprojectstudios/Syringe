//! What Syringe remembers between runs: flags, presets, settings, history.

use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::flags::{Flag, PREFIXES, bare, flags_from_json, infer_type, tidy, validate};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Enforcement {
    Turbo,
    Watchdog,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Iodine,
    Nitrile,
    Saline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    Custom,
    Name,
    Type,
    Status,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub auto_apply: bool,
    pub enforcement_mode: Enforcement,
    pub watchdog_interval: f32,
    /// Turbo holds every flag; off = only the dynamic (DF…) ones.
    pub enforce_all_flags: bool,
    pub auto_clear_json: bool,
    /// Also put flags into the runtimes' flag files. Off: memory only.
    pub flag_files: bool,
    pub history_limit: usize,
    pub scheduled_apply_delay: f32,
    pub offset_dump_keep: usize,
    pub fps_unlocker_enabled: bool,
    pub auto_launch_enabled: bool,
    pub close_to_tray: bool,
    pub auto_update: bool,
    pub apply_sound: bool,
    pub sort_mode: Sort,
    pub theme: Theme,
    /// Ask for administrator rights without waiting for a click.
    pub auto_elevate: bool,
    /// Runtime id that Launch starts.
    pub runtime: String,
    pub killswitch_active: bool,
    pub killswitch_bind: String,
    pub killswitch_prev_enabled: Vec<String>,
    /// Link handler to restore when Syringe stops handling roblox: links.
    pub previous_handler: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_apply: true,
            enforcement_mode: Enforcement::Turbo,
            watchdog_interval: 5.0,
            enforce_all_flags: true,
            auto_clear_json: true,
            // The Windows client usually refuses changes to its memory.
            flag_files: cfg!(windows),
            history_limit: 20,
            scheduled_apply_delay: 0.0,
            offset_dump_keep: 1,
            fps_unlocker_enabled: false,
            auto_launch_enabled: false,
            close_to_tray: false,
            auto_update: false,
            apply_sound: false,
            sort_mode: Sort::Custom,
            theme: Theme::Iodine,
            auto_elevate: false,
            runtime: String::new(),
            killswitch_active: false,
            killswitch_bind: String::new(),
            killswitch_prev_enabled: Vec::new(),
            previous_handler: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub id: String,
    pub name: String,
    pub color: String,
    pub added_at: f64,
    pub flags: Vec<Flag>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub timestamp: f64,
    pub action: String,
    pub flags: Vec<Flag>,
    /// Itself as JSON, so that a new step does not format all older ones. A
    /// snapshot never changes.
    #[serde(skip)]
    json: OnceCell<Arc<[u8]>>,
}

/// Values read from a client before Syringe changed anything.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Defaults {
    pub build: String,
    pub values: BTreeMap<String, String>,
}

pub struct Store {
    dir: PathBuf,
    pub flags: Vec<Flag>,
    pub presets: Vec<Preset>,
    pub settings: Settings,
    pub history: Vec<Snapshot>,
    pub defaults: Defaults,
    /// Problems met while loading or saving, drained into the log.
    pub problems: Vec<String>,
}

/// A preset flag that differs from the current one of the same name.
pub struct Conflict {
    pub current: Flag,
    pub incoming: Flag,
}

pub struct Merge {
    pub added: Vec<Flag>,
    pub identical: usize,
    pub conflicts: Vec<Conflict>,
}

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// C's struct tm. Windows fills only the numbers.
#[repr(C)]
struct Tm {
    /// Second, minute, hour, day, month from 0, years since 1900, and others.
    parts: [i32; 9],
    offset: std::ffi::c_long,
    zone: *const std::ffi::c_char,
}

unsafe extern "C" {
    #[cfg(unix)]
    fn localtime_r(time: *const i64, out: *mut Tm) -> *mut Tm;
    #[cfg(windows)]
    fn _localtime64_s(out: *mut Tm, time: *const i64) -> i32;
}

/// A Unix time as date and time of day in the user's time zone.
pub fn local_time(time: f64) -> String {
    let time = time as i64;
    let mut tm = Tm {
        parts: [0; 9],
        offset: 0,
        zone: std::ptr::null(),
    };
    #[cfg(unix)]
    let ok = !unsafe { localtime_r(&time, &mut tm) }.is_null();
    #[cfg(windows)]
    let ok = unsafe { _localtime64_s(&mut tm, &time) } == 0;
    if !ok {
        return "unknown time".into();
    }
    let [second, minute, hour, day, month, year, ..] = tm.parts;
    format!(
        "{:04}-{:02}-{day:02} {hour:02}:{minute:02}:{second:02}",
        year + 1900,
        month + 1
    )
}

#[cfg(unix)]
pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config").join("syringe")
}

#[cfg(unix)]
pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("syringe")
}

#[cfg(windows)]
pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("syringe")
}

#[cfg(windows)]
pub fn data_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("syringe")
}

#[cfg(unix)]
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

#[cfg(unix)]
pub fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(fallback))
}

/// Replaces a file in one step, so a crash cannot leave half of it. Follows
/// symlinks and keeps the permissions of the file it replaces.
pub fn write_atomic(path: &Path, content: &[u8]) -> io::Result<()> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp = path.clone().into_os_string();
    tmp.push(".syringe-tmp");
    std::fs::write(&tmp, content)?;
    if let Ok(meta) = std::fs::metadata(&path) {
        std::fs::set_permissions(&tmp, meta.permissions())?;
    }
    std::fs::rename(&tmp, &path)
}

/// Reads JSON; an unreadable file is moved aside instead of being
/// overwritten by the next save.
fn load<T: DeserializeOwned + Default>(path: &Path, problems: &mut Vec<String>) -> T {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                problems.push(format!("cannot read {}: {e}", path.display()));
            }
            return T::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|e| {
        let mut keep = path.as_os_str().to_owned();
        keep.push(format!(".corrupt-{}", now() as u64));
        let moved = std::fs::rename(path, &keep);
        problems.push(format!(
            "{} is damaged ({e}); {}",
            path.display(),
            match moved {
                Ok(()) => format!("kept as {}", Path::new(&keep).display()),
                Err(e) => format!("could not move it aside: {e}"),
            }
        ));
        T::default()
    })
}

/// A list as Syringe writes it, or item by item as others do.
fn load_list<T: DeserializeOwned>(
    path: &Path,
    problems: &mut Vec<String>,
    lenient: impl Fn(&Value) -> Option<T>,
) -> Vec<T> {
    let text = std::fs::read(path).unwrap_or_default();
    serde_json::from_slice(&text).unwrap_or_else(|_| {
        let items: Vec<Value> = load(path, problems);
        items.iter().filter_map(lenient).collect()
    })
}

impl Store {
    pub fn open(dir: PathBuf) -> Store {
        let mut problems = Vec::new();
        let str_of = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
        let flags_of =
            |v: &Value| flags_from_json(v["flags"].as_array().map_or(&[], Vec::as_slice));
        let path = |file: &str| dir.join(file);
        // Together these can be megabytes, so each has its own thread.
        let (presets, history, defaults) = std::thread::scope(|s| {
            let presets = s.spawn(|| {
                let mut problems = Vec::new();
                let mut presets = load_list(&path("presets.json"), &mut problems, |p| {
                    Some(Preset {
                        id: str_of(p, "id"),
                        name: str_of(p, "name"),
                        color: str_of(p, "color"),
                        added_at: p["added_at"].as_f64().unwrap_or_default(),
                        flags: flags_of(p),
                    })
                });
                for (i, p) in presets.iter_mut().enumerate() {
                    p.flags = tidy(std::mem::take(&mut p.flags));
                    if p.id.is_empty() {
                        p.id = format!("{:x}-{i}", now() as u64);
                    }
                }
                (presets, problems)
            });
            let history = s.spawn(|| {
                let mut problems = Vec::new();
                let mut history = load_list(&path("history.json"), &mut problems, |h| {
                    Some(Snapshot {
                        timestamp: h["timestamp"].as_f64().unwrap_or_default(),
                        action: str_of(h, "action"),
                        flags: flags_of(h),
                        json: OnceCell::new(),
                    })
                });
                for h in &mut history {
                    h.flags = tidy(std::mem::take(&mut h.flags));
                }
                (history, problems)
            });
            let mut problems = Vec::new();
            let defaults = load(&path("defaults.json"), &mut problems);
            let done = "reading a file does not panic";
            (
                presets.join().expect(done),
                history.join().expect(done),
                (defaults, problems),
            )
        });
        let flags = load_list(&path("flags.json"), &mut problems, Flag::from_json);
        let settings = load(&path("settings.json"), &mut problems);
        problems.extend(presets.1.into_iter().chain(history.1).chain(defaults.1));
        Store {
            dir,
            flags: tidy(flags),
            presets: presets.0,
            settings,
            history: history.0,
            defaults: defaults.0,
            problems,
        }
    }

    fn save(&mut self, file: &str, text: serde_json::Result<Vec<u8>>) {
        let saved = text
            .map_err(io::Error::from)
            .and_then(|text| write_atomic(&self.dir.join(file), &text));
        if let Err(e) = saved {
            self.problems.push(format!("cannot save {file}: {e}"));
        }
    }

    pub fn save_flags(&mut self) {
        self.save("flags.json", serde_json::to_vec_pretty(&self.flags));
    }
    pub fn save_presets(&mut self) {
        self.save("presets.json", serde_json::to_vec_pretty(&self.presets));
    }
    pub fn save_settings(&mut self) {
        self.save("settings.json", serde_json::to_vec_pretty(&self.settings));
    }
    pub fn save_history(&mut self) {
        let steps: serde_json::Result<Vec<&[u8]>> = self
            .history
            .iter()
            .map(|h| match h.json.get() {
                Some(json) => Ok(&**json),
                None => serde_json::to_vec(h).map(|json| &**h.json.get_or_init(|| json.into())),
            })
            .collect();
        let text = steps.map(|steps| [&b"["[..], &steps.join(&b','), b"]"].concat());
        self.save("history.json", text);
    }
    pub fn save_defaults(&mut self) {
        self.save("defaults.json", serde_json::to_vec_pretty(&self.defaults));
    }

    /// Keeps the current list so an edit can be undone.
    pub fn snapshot(&mut self, action: &str) {
        let limit = self.settings.history_limit;
        if limit == 0 {
            return;
        }
        self.history.insert(
            0,
            Snapshot {
                timestamp: now(),
                action: action.to_string(),
                flags: self.flags.clone(),
                json: OnceCell::new(),
            },
        );
        self.history.truncate(limit);
        self.save_history();
    }

    pub fn find(&self, name: &str) -> Option<usize> {
        let wanted = bare(name);
        // The cheap test comes first: it rules out nearly all.
        let is = |f: &Flag| f.name.ends_with(wanted) && bare(&f.name) == wanted;
        self.flags.iter().position(is)
    }

    /// Like `find`, for many names at once.
    pub fn places<'a>(&self, names: impl Iterator<Item = &'a str>) -> Vec<Option<usize>> {
        let places = by_name(&self.flags);
        names.map(|n| places.get(bare(n)).copied()).collect()
    }

    /// Adds flags, skipping names already present. Returns (added, errors).
    pub fn add_flags(&mut self, flags: Vec<Flag>, action: &str) -> (usize, Vec<String>) {
        self.snapshot(action);
        let (mut added, mut errors) = (0, Vec::new());
        let mut names: HashSet<String> = self.flags.iter().map(|f| bare(&f.name).into()).collect();
        for flag in flags {
            if names.contains(bare(&flag.name)) {
                errors.push(format!("{} is already in the list", flag.name));
            } else if let Err(e) = validate(&flag.name, flag.kind, &flag.value) {
                errors.push(e);
            } else {
                names.insert(bare(&flag.name).into());
                self.flags.push(flag.portable());
                added += 1;
            }
        }
        self.save_flags();
        (added, errors)
    }

    pub fn set_value(&mut self, index: usize, value: &str) -> Result<(), String> {
        let flag = self.flags.get_mut(index).ok_or("flag is gone")?;
        validate(&flag.name, flag.kind, value)?;
        flag.value = value.trim().to_string();
        self.save_flags();
        Ok(())
    }

    pub fn add_preset(&mut self, name: &str, flags: &[Flag]) {
        let taken = |n: &str| self.presets.iter().any(|p| p.name == n);
        let mut unique = name.to_string();
        let mut n = 2;
        while taken(&unique) {
            unique = format!("{name} {n}");
            n += 1;
        }
        self.presets.push(Preset {
            id: format!("{:x}", (now() * 1e6) as u64),
            name: unique,
            color: "#e08a3c".into(),
            added_at: now(),
            flags: flags.iter().map(Flag::portable).collect(),
        });
        self.save_presets();
    }

    /// Makes a preset the current list. Returns the flags that were active
    /// and are not set by the preset: those must be reverted.
    pub fn apply_preset(&mut self, index: usize) -> Vec<Flag> {
        let Some(preset) = self.presets.get(index).cloned() else {
            return Vec::new();
        };
        self.snapshot(&format!("Before preset \"{}\"", preset.name));
        let mut flags = preset.flags;
        let places = self.places(flags.iter().map(|f| f.name.as_str()));
        for (flag, place) in flags.iter_mut().zip(places) {
            flag.kind = infer_type(&flag.name, &flag.value);
            // The captured original describes the client, not the preset.
            if let Some(i) = place {
                flag.original_value = self.flags[i].original_value.clone();
            }
        }
        let old = std::mem::replace(&mut self.flags, flags);
        let outgoing = self.not_enabled(old);
        self.save_flags();
        outgoing
    }

    /// Those of the `old` flags that were on and are not in the list now.
    pub fn not_enabled(&self, old: Vec<Flag>) -> Vec<Flag> {
        let places = self.places(old.iter().map(|f| f.name.as_str()));
        let gone =
            |(_, place): &(Flag, Option<usize>)| !place.is_some_and(|i| self.flags[i].enabled);
        let old = old.into_iter().zip(places);
        old.filter(gone)
            .map(|(f, _)| f)
            .filter(|f| f.enabled)
            .collect()
    }

    pub fn analyze_merge(&self, index: usize) -> Merge {
        let mut merge = Merge {
            added: Vec::new(),
            identical: 0,
            conflicts: Vec::new(),
        };
        let places = by_name(&self.flags);
        for incoming in self.presets.get(index).map_or(&[][..], |p| &p.flags) {
            let incoming = incoming.portable();
            let place = places.get(bare(&incoming.name));
            match place.map(|i| self.flags[*i].portable()) {
                None => merge.added.push(incoming),
                Some(current) if current == incoming => merge.identical += 1,
                Some(current) => merge.conflicts.push(Conflict { current, incoming }),
            }
        }
        merge
    }

    /// Finishes a merge; `take` says per conflict whether the preset wins.
    pub fn apply_merge(&mut self, merge: Merge, take: &[bool]) {
        self.snapshot("Before merge");
        for (conflict, take) in merge.conflicts.into_iter().zip(take) {
            if let (true, Some(i)) = (*take, self.find(&conflict.current.name)) {
                let original_value = self.flags[i].original_value.take();
                self.flags[i] = Flag {
                    original_value,
                    ..conflict.incoming
                };
            }
        }
        self.flags.extend(merge.added);
        self.save_flags();
    }

    /// What reverting a flag writes: the captured value, else the dumped one.
    pub fn original(&self, flag: &Flag) -> Option<String> {
        flag.original_value
            .clone()
            .or_else(|| self.defaults.values.get(&flag.name).cloned())
            .or_else(|| {
                // The client may register the flag under another prefix.
                let name = bare(&flag.name);
                let prefixes = PREFIXES.iter().map(|(prefix, _)| *prefix);
                prefixes
                    .chain([""])
                    .filter_map(|p| self.defaults.values.get_key_value(&format!("{p}{name}")))
                    .find(|(n, v)| bare(n) == name && infer_type(n, v) == flag.kind)
                    .map(|(_, v)| v.clone())
            })
    }
}

/// Bare name -> first place in the list.
fn by_name(flags: &[Flag]) -> HashMap<&str, usize> {
    let places = flags.iter().enumerate().rev();
    places.map(|(i, f)| (bare(&f.name), i)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn local_time_matches_the_system() {
        // Winter and summer, for zones that change their clocks.
        for time in [1_700_000_000, 1_720_000_000] {
            let mut date = std::process::Command::new("date");
            let out = date.args(["-d", &format!("@{time}"), "+%F %T"]).output();
            let expected = String::from_utf8(out.unwrap().stdout).unwrap();
            assert_eq!(local_time(time as f64), expected.trim());
        }
    }

    fn store(name: &str) -> Store {
        let dir = std::env::temp_dir().join(format!("syringe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Store::open(dir)
    }

    #[test]
    fn reads_lists_of_others() {
        let s = store("lenient");
        let text = r#"[{"name": "DFlagFoo", "value": 1}, {"name": "Foo", "value": "2"}, 3]"#;
        write_atomic(&s.dir.join("flags.json"), text.as_bytes()).unwrap();
        let own = r#"[{"name": " DFlagFoo", "value": "1", "type": "string", "enabled": true},
            {"name": "FIntFoo", "value": "2", "type": "int", "enabled": true}]"#;
        let preset = format!(
            r##"[{{"id": "", "name": "P", "color": "#fff", "added_at": 1.0, "flags": {own}}}]"##
        );
        write_atomic(&s.dir.join("presets.json"), preset.as_bytes()).unwrap();
        let s = Store::open(s.dir);
        assert!(s.problems.is_empty(), "{:?}", s.problems);
        assert_eq!(s.flags, [Flag::new("Foo", "1")]);
        assert!(!s.presets[0].id.is_empty());
        let names: Vec<&str> = s.presets[0].flags.iter().map(|f| &*f.name).collect();
        assert_eq!(names, ["Foo"]);
    }

    #[test]
    fn persists_and_undoes() {
        let mut s = store("persist");
        let (added, errors) = s.add_flags(
            vec![
                Flag::new("FFlagA", "true"),
                Flag::new("DFFlagA", "false"),
                Flag::new("DFIntB", "x"),
            ],
            "add",
        );
        // Same bare name and a bad value are both refused.
        assert_eq!((added, errors.len()), (1, 2));
        s.flags[0].original_value = Some("false".into());
        s.save_flags();
        s.settings.history_limit = 2;
        s.save_settings();
        for i in 0..3 {
            s.snapshot(&format!("s{i}"));
        }
        let again = Store::open(s.dir.clone());
        assert_eq!(again.flags, s.flags);
        assert_eq!(again.settings, s.settings);
        assert_eq!(again.history.len(), 2);
        assert_eq!(again.history[0].action, "s2");
        assert!(again.problems.is_empty());
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn damaged_file_is_kept() {
        let s = store("damaged");
        std::fs::create_dir_all(&s.dir).unwrap();
        std::fs::write(s.dir.join("presets.json"), "{oops").unwrap();
        let s = Store::open(s.dir);
        assert_eq!(s.problems.len(), 1);
        let kept = std::fs::read_dir(&s.dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("corrupt"));
        assert!(kept);
        std::fs::remove_dir_all(&s.dir).unwrap();
    }

    #[test]
    fn preset_switch_and_merge() {
        let mut s = store("preset");
        s.add_flags(
            vec![Flag::new("FFlagA", "true"), Flag::new("DFIntB", "1")],
            "",
        );
        s.flags[1].original_value = Some("7".into());
        s.add_preset(
            "P",
            &[Flag::new("DFIntB", "2"), Flag::new("FFlagC", "true")],
        );
        s.add_preset("P", &[]);
        assert_eq!(s.presets[1].name, "P 2");

        let merge = s.analyze_merge(0);
        assert_eq!((merge.added.len(), merge.conflicts.len()), (1, 1));
        s.apply_merge(merge, &[true]);
        assert_eq!(s.flags.len(), 3);
        assert_eq!(s.flags[1].value, "2");
        assert_eq!(s.flags[1].original_value.as_deref(), Some("7"));

        // Only the flag the preset does not set needs reverting.
        let outgoing = s.apply_preset(0);
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].name, "FFlagA");
        assert_eq!(s.original(&s.flags[0]).as_deref(), Some("7"));
        std::fs::remove_dir_all(&s.dir).unwrap();
    }
}
