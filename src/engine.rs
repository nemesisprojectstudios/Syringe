//! The worker: watches for a client, attaches, applies flags, holds them.
//!
//! Everything that touches a game process runs on this one thread. The window
//! edits the shared state and sends commands.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Child;
#[cfg(unix)]
use std::process::Command;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ramona::platform::{self, Process};

use crate::flags::{Flag, Status, Type, bare, same_value};
use crate::runtimes::{self, Game, Runtime};
use crate::scan::{self, Entry, Raw, Registry};
use crate::store::{Enforcement, Store, config_dir, data_dir, now, write_atomic};

#[derive(Debug)]
pub enum Cmd {
    /// Write files and memory; the user asked for it if `manual`.
    Apply {
        manual: bool,
    },
    /// Put these flags back in the running client.
    Revert(Vec<Flag>),
    /// Put one flag back and keep its original as the configured value.
    RevertToOriginal(String),
    KillSwitch,
    /// Remove Syringe's entries from the flag files.
    ClearFiles,
    /// The frame cap switch changed.
    FpsUnlock,
    Key(String),
    Launch {
        link: Option<String>,
    },
    Relaunch,
    /// Relaunch without any Syringe flags, record the client's own values.
    CleanDump,
    Kill,
    AttachAsAdmin,
    Rescan,
    UpdateRuntime,
    CheckUpdate,
    Links(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warn,
    Bad,
}

pub struct Line {
    pub time: f64,
    pub level: Level,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Link {
    #[default]
    Waiting,
    /// Found, but reading its memory needs administrator rights.
    NeedsAdmin(Game),
    Loading(Game),
    Attached(Game),
}

pub struct Shared {
    pub store: Store,
    pub runtimes: Vec<Runtime>,
    pub link: Link,
    pub registry: Option<Arc<Registry>>,
    pub log: VecDeque<Line>,
    /// What the worker is doing right now, and how far along it is.
    pub busy: Option<(String, f32)>,
    /// How often the client's own writes were undone since attaching.
    pub held: u64,
    /// Set while the window waits for a key; hotkeys rest meanwhile.
    pub capture: Capture,
    pub hotkeys_available: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Capture {
    #[default]
    Off,
    Waiting,
    Got(String),
}

impl Shared {
    pub fn say(&mut self, level: Level, text: impl Into<String>) {
        let text = text.into();
        eprintln!("{text}");
        self.log.push_back(Line {
            time: now(),
            level,
            text,
        });
        if self.log.len() > 2000 {
            self.log.pop_front();
        }
    }

    /// The runtime Launch uses: the chosen one, else the first installed.
    pub fn runtime(&self) -> Option<&Runtime> {
        let id = &self.store.settings.runtime;
        self.runtimes
            .iter()
            .find(|r| r.id == *id)
            .or(self.runtimes.first())
    }
}

#[derive(Clone)]
pub struct Handle {
    state: Arc<Mutex<Shared>>,
    tx: Sender<Cmd>,
}

impl Handle {
    pub fn lock(&self) -> MutexGuard<'_, Shared> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

/// These fight the frame cap in Roblox's settings file.
const FPS_FLAGS: [&str; 2] = [
    "TaskSchedulerTargetFps",
    "TaskSchedulerLimitTargetFpsTo2402",
];
const TURBO_TICK: Duration = Duration::from_millis(50);
const MONITOR_TICK: Duration = Duration::from_secs(1);
/// Keys pressed while the client starts are not meant for it.
const HOTKEY_GRACE: Duration = Duration::from_secs(5);
const HOTKEY_COOLDOWN: Duration = Duration::from_millis(200);

struct Attached {
    game: Game,
    process: Process,
    registry: Arc<Registry>,
    since: Instant,
    /// What each cell held before Syringe wrote it, by address.
    originals: HashMap<u64, Raw>,
    /// Set once flags were applied to this client; enforcement needs it.
    armed: bool,
    rescan_at: Option<Instant>,
}

pub struct Engine {
    handle: Handle,
    rx: Receiver<Cmd>,
    attached: Option<Attached>,
    children: Vec<Child>,
    /// Client that refused access; not asked again until the user says so.
    denied: Option<u32>,
    elevate: bool,
    clean_dump: bool,
    apply_at: Option<Instant>,
    next_monitor: Instant,
    next_watchdog: Instant,
    last_key: Option<Instant>,
    scan_failures: u32,
    /// Memory opened for a client whose scan has not succeeded yet, so that
    /// trying again does not ask for the password again.
    opened: Option<(u32, Process)>,
}

/// Starts the worker and returns the handle to it.
pub fn start(store: Store) -> Handle {
    let (handle, engine) = Engine::new(store, runtimes::detect());
    std::thread::spawn(move || engine.run());
    handle
}

impl Engine {
    pub fn new(mut store: Store, runtimes: Vec<Runtime>) -> (Handle, Engine) {
        let (tx, rx) = channel();
        let problems = std::mem::take(&mut store.problems);
        let mut shared = Shared {
            store,
            runtimes,
            link: Link::Waiting,
            registry: None,
            log: VecDeque::new(),
            busy: None,
            held: 0,
            capture: Capture::Off,
            hotkeys_available: false,
        };
        for p in problems {
            shared.say(Level::Bad, p);
        }
        let names: Vec<&str> = shared.runtimes.iter().map(|r| r.name.as_str()).collect();
        let found = if names.is_empty() && cfg!(windows) {
            "Neither Roblox nor Tophat is installed".to_string()
        } else if names.is_empty() {
            "No supported runtime is installed (Sober, Mocktail, Nightcap, Tophat)".to_string()
        } else {
            format!("Runtimes: {}", names.join(", "))
        };
        shared.say(Level::Info, found);
        let handle = Handle {
            state: Arc::new(Mutex::new(shared)),
            tx,
        };
        let engine = Engine {
            handle: handle.clone(),
            rx,
            attached: None,
            children: Vec::new(),
            denied: None,
            elevate: false,
            clean_dump: false,
            apply_at: None,
            next_monitor: Instant::now(),
            next_watchdog: Instant::now(),
            last_key: None,
            scan_failures: 0,
            opened: None,
        };
        (handle, engine)
    }

    fn say(&self, level: Level, text: impl Into<String>) {
        self.handle.lock().say(level, text);
    }

    /// Serves commands until every handle is gone.
    pub fn run(mut self) {
        // A list saved with auto-apply on must be in the files before the
        // first launch.
        let settings = self.handle.lock().store.settings.clone();
        if settings.auto_apply {
            self.apply(false);
        }
        if settings.fps_unlocker_enabled {
            self.fps_unlock();
        }
        loop {
            match self.rx.recv_timeout(self.tick_length()) {
                Ok(cmd) => self.command(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    fn tick_length(&self) -> Duration {
        let turbo = self.attached.as_ref().is_some_and(|a| a.armed)
            && self.handle.lock().store.settings.enforcement_mode == Enforcement::Turbo;
        if turbo { TURBO_TICK } else { TURBO_TICK * 4 }
    }

    /// One round of the background work.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if now >= self.next_monitor {
            self.next_monitor = now + MONITOR_TICK;
            self.monitor();
        }
        if self.apply_at.is_some_and(|at| now >= at) {
            self.apply_at = None;
            self.apply_memory();
        }
        self.enforce();
    }

    pub fn command(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Apply { manual } => self.apply(manual),
            Cmd::Revert(flags) => {
                let n = flags.iter().filter(|f| self.revert(f).is_ok()).count();
                if self.attached.is_some() && !flags.is_empty() {
                    self.say(
                        Level::Info,
                        format!("Reverted {n} of {} flags", flags.len()),
                    );
                }
            }
            Cmd::RevertToOriginal(name) => self.revert_to_original(&name),
            Cmd::KillSwitch => self.kill_switch(),
            Cmd::ClearFiles => {
                if self.sync_files(&[]) {
                    self.say(
                        Level::Good,
                        "Removed Syringe's flags from the runtimes' files",
                    );
                }
            }
            Cmd::FpsUnlock => self.fps_unlock(),
            Cmd::Key(key) => self.key(&key),
            Cmd::Launch { link } => self.launch(link.as_deref()),
            Cmd::Relaunch => {
                self.kill();
                self.launch(None);
            }
            Cmd::CleanDump => {
                self.clean_dump = true;
                self.sync_files(&[]);
                self.kill();
                self.launch(None);
            }
            Cmd::Kill => self.kill(),
            #[cfg(windows)]
            Cmd::AttachAsAdmin => {
                let refused = crate::windows::restart_as_admin();
                self.say(Level::Warn, refused);
            }
            #[cfg(unix)]
            Cmd::AttachAsAdmin => {
                self.elevate = true;
                self.denied = None;
                self.monitor();
            }
            Cmd::Rescan => {
                if self.attached.is_some() {
                    self.rescan();
                } else {
                    self.say(Level::Warn, "No client is attached");
                }
            }
            Cmd::UpdateRuntime => self.update_runtime(),
            Cmd::CheckUpdate => self.check_update(),
            Cmd::Links(take) => self.links(take),
        }
    }

    // ---- attaching --------------------------------------------------------

    fn monitor(&mut self) {
        self.children
            .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
        if let Some(a) = &self.attached {
            if alive(a.game.pid) {
                if a.rescan_at.is_some_and(|at| Instant::now() >= at) {
                    self.rescan();
                }
                return;
            }
            self.detached();
        }
        let runtimes = self.handle.lock().runtimes.clone();
        let Some(game) = runtimes::find_game(&runtimes) else {
            self.scan_failures = 0;
            self.opened = None;
            self.denied = None;
            self.handle.lock().link = Link::Waiting;
            return;
        };
        if self.denied == Some(game.pid) {
            return;
        }
        if let Err(e) = self.attach(&game) {
            self.scan_failures += 1;
            // Reading over and over slows the client down.
            let wait = Duration::from_secs(1 << self.scan_failures.min(5));
            self.next_monitor = Instant::now() + wait;
            // The first attempts usually meet a client that still loads.
            if self.scan_failures == 3 {
                self.say(Level::Warn, format!("Still trying to attach: {e}"));
            }
        }
    }

    fn detached(&mut self) {
        self.attached = None;
        self.scan_failures = 0;
        self.apply_at = None;
        let settings = {
            let mut s = self.handle.lock();
            s.link = Link::Waiting;
            s.registry = None;
            s.held = 0;
            let in_file = s.store.settings.auto_apply && s.store.settings.flag_files;
            for f in &mut s.store.flags {
                f.status = if in_file && f.enabled {
                    Status::FileOnly
                } else {
                    Status::Idle
                };
            }
            s.say(Level::Info, "The client closed");
            s.store.settings.clone()
        };
        if settings.auto_clear_json && !settings.auto_apply {
            self.sync_files(&[]);
        }
    }

    fn attach(&mut self, game: &Game) -> Result<(), String> {
        let process = match self.opened.take() {
            Some((pid, process)) if pid == game.pid => process,
            _ => match self.open(game)? {
                Some(process) => process,
                None => return Ok(()),
            },
        };
        let registry = match self.scan(&process) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                // A lost helper cannot be used again.
                if process.regions().is_ok() {
                    self.opened = Some((game.pid, process));
                }
                return Err(e);
            }
        };
        self.scan_failures = 0;
        self.say(
            Level::Good,
            format!(
                "Attached to pid {}: {} flags, build {}",
                game.pid,
                registry.entries.len(),
                registry.build
            ),
        );
        self.attached = Some(Attached {
            game: game.clone(),
            process,
            registry: registry.clone(),
            since: Instant::now(),
            originals: HashMap::new(),
            armed: false,
            rescan_at: Some(Instant::now() + Duration::from_secs(5)),
        });
        {
            let mut s = self.handle.lock();
            s.link = Link::Attached(game.clone());
            s.registry = Some(registry);
        }
        self.record_defaults();
        self.save_dump();
        let settings = self.handle.lock().store.settings.clone();
        if self.clean_dump {
            self.clean_dump = false;
            self.say(Level::Good, "Recorded the client's own values");
            if settings.auto_apply && !settings.killswitch_active {
                self.apply(false);
            }
        } else if settings.auto_apply && !settings.killswitch_active {
            let delay = Duration::from_secs_f32(settings.scheduled_apply_delay.clamp(0.0, 3600.0));
            self.apply_at = Some(Instant::now() + delay);
            if !delay.is_zero() {
                self.say(Level::Info, format!("Applying in {} s", delay.as_secs()));
            }
        }
        Ok(())
    }

    /// Opens the client's memory. None: it needs administrator rights, and
    /// the user has not asked for them.
    fn open(&mut self, game: &Game) -> Result<Option<Process>, String> {
        let refused = needs_password(game.pid);
        let allowed = self.elevate || self.handle.lock().store.settings.auto_elevate;
        if refused && !allowed {
            self.denied = Some(game.pid);
            let mut s = self.handle.lock();
            s.link = Link::NeedsAdmin(game.clone());
            s.say(
                Level::Warn,
                if self.children.is_empty() {
                    "The client refuses access: attach as administrator, or start it from Syringe"
                } else {
                    // Seen with Nightcap: the process marks itself undumpable.
                    "The client shields its memory: attach as administrator"
                },
            );
            return Ok(None);
        }
        self.elevate = false;
        self.handle.lock().link = Link::Loading(game.clone());
        if refused {
            self.busy("Waiting for your password", 0.0);
        }
        let process = runtimes::open_client(game.pid);
        self.idle();
        let process = process.inspect_err(|e| {
            // Do not open one password dialog after the other.
            self.denied = Some(game.pid);
            let mut s = self.handle.lock();
            s.link = Link::NeedsAdmin(game.clone());
            s.say(Level::Bad, e.clone());
            if runtimes::is_player(game.pid) {
                s.say(
                    Level::Warn,
                    "Roblox's own protection may refuse every program, also as administrator. \
                     Flags in the flag file still apply at the next launch",
                );
            }
        })?;
        if process.read_only() {
            self.say(Level::Warn, "The client's memory opened read-only");
        }
        Ok(Some(process))
    }

    fn scan(&self, process: &Process) -> Result<Registry, String> {
        let handle = self.handle.clone();
        let result = read_registry(process, &mut |p| {
            handle.lock().busy = Some(("Reading the flag registry".into(), p));
        });
        self.idle();
        result
    }

    fn rescan(&mut self) {
        let Some(a) = &self.attached else { return };
        let first = a.rescan_at.is_some();
        let result = self.scan(&a.process);
        let Some(a) = &mut self.attached else { return };
        a.rescan_at = None;
        match result {
            // The first scan may have met a half-loaded client.
            Ok(r) if !first || r.entries.len() > a.registry.entries.len() => {
                a.registry = Arc::new(r);
                let registry = a.registry.clone();
                let count = registry.entries.len();
                self.handle.lock().registry = Some(registry);
                self.say(Level::Good, format!("Scan found {count} flags"));
                self.record_defaults();
                self.save_dump();
            }
            Ok(_) => {}
            Err(e) => self.say(Level::Bad, e),
        }
    }

    fn busy(&self, text: &str, progress: f32) {
        self.handle.lock().busy = Some((text.into(), progress));
    }

    fn idle(&self) {
        self.handle.lock().busy = None;
    }

    /// Remembers what the client itself uses for every flag Syringe has not
    /// changed, in memory or through the flag file.
    fn record_defaults(&mut self) {
        let Some(a) = &self.attached else { return };
        let managed = runtimes::load_managed();
        let ours = managed.get(&a.game.runtime);
        let is_ours = |e: &Entry| {
            a.originals.contains_key(&e.addr)
                || ours.is_some_and(|m| m.keys().any(|n| bare(n) == bare(&e.name)))
        };
        let values: Vec<(String, String)> = a
            .registry
            .entries
            .iter()
            .filter(|e| !is_ours(e))
            .filter_map(|e| Some((e.name.clone(), scan::read_value(&a.process, e).ok()?)))
            .collect();
        let mut s = self.handle.lock();
        s.store.defaults.build = a.registry.build.clone();
        s.store.defaults.values.extend(values);
        s.store.save_defaults();
    }

    fn save_dump(&self) {
        let Some(a) = &self.attached else { return };
        let keep = self.handle.lock().store.settings.offset_dump_keep;
        let dir = dump_dir();
        let path = dir.join(format!("{}.json", a.registry.build));
        if keep > 0 {
            let text = scan::export(&a.registry, "json");
            if let Err(e) = write_atomic(&path, text.as_bytes()) {
                self.say(Level::Bad, format!("Cannot save the dump: {e}"));
            }
        }
        let mut dumps: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        dumps.sort();
        dumps.reverse();
        for (_, old) in dumps.iter().skip(keep) {
            let _ = std::fs::remove_file(old);
        }
    }

    // ---- applying ---------------------------------------------------------

    fn apply(&mut self, manual: bool) {
        if self.handle.lock().store.settings.killswitch_active {
            if manual {
                self.kill_switch();
            }
            return;
        }
        let files_ok = self.write_files();
        let in_file = self.handle.lock().store.settings.flag_files;
        if self.attached.is_some() {
            self.apply_memory();
        } else {
            let mut s = self.handle.lock();
            let mut count = 0;
            for f in s.store.flags.iter_mut().filter(|f| f.enabled) {
                f.status = match (files_ok, in_file) {
                    (false, _) => Status::Failed,
                    (true, true) => Status::FileOnly,
                    (true, false) => Status::Idle,
                };
                count += 1;
            }
            if manual && files_ok {
                if in_file {
                    let text = format!("Saved {count} flags for the next launch");
                    s.say(Level::Good, text);
                } else {
                    s.say(
                        Level::Warn,
                        format!("Not attached to a client: {count} flags wait for one"),
                    );
                }
            }
        }
        if manual && files_ok && self.handle.lock().store.settings.apply_sound {
            #[cfg(windows)]
            crate::windows::beep();
            // Optional: many systems have no sound theme player.
            #[cfg(unix)]
            if let Ok(c) = Command::new("canberra-gtk-play")
                .args(["-i", "complete"])
                .spawn()
            {
                self.children.push(c);
            }
        }
    }

    /// Enabled flags that may be written.
    fn wanted(&self) -> Vec<Flag> {
        let s = self.handle.lock();
        let fps = s.store.settings.fps_unlocker_enabled;
        s.store
            .flags
            .iter()
            .filter(|f| f.enabled && !(fps && FPS_FLAGS.contains(&bare(&f.name))))
            .cloned()
            .collect()
    }

    /// With flag files off this takes Syringe's earlier entries out.
    fn write_files(&self) -> bool {
        let in_file = self.handle.lock().store.settings.flag_files;
        let wanted = if in_file { self.wanted() } else { vec![] };
        self.sync_files(&wanted.iter().collect::<Vec<_>>())
    }

    /// Brings every runtime's flag file in line; returns false on an error.
    fn sync_files(&self, wanted: &[&Flag]) -> bool {
        // Every Roblox update for Windows comes in a new folder.
        #[cfg(windows)]
        {
            self.handle.lock().runtimes = runtimes::detect();
        }
        let runtimes = self.handle.lock().runtimes.clone();
        let mut managed = runtimes::load_managed();
        let mut ok = true;
        for r in &runtimes {
            let mut next = managed.clone();
            match r.write_flags(wanted, &mut next) {
                Ok(_) => managed = next,
                Err(e) => {
                    ok = false;
                    self.say(Level::Bad, format!("{}: {e}", r.name));
                }
            }
        }
        if let Err(e) = runtimes::save_managed(&managed) {
            ok = false;
            self.say(Level::Bad, e);
        }
        ok
    }

    fn apply_memory(&mut self) {
        let wanted = self.wanted();
        let Some(a) = &mut self.attached else { return };
        a.armed = true;
        let mut results = Vec::new();
        for flag in &wanted {
            results.push((flag.name.clone(), a.write(flag)));
        }
        let changed = results.iter().filter(|(_, r)| r.wrote).count();
        let mut s = self.handle.lock();
        if !s.store.settings.flag_files {
            for (_, r) in &mut results {
                if r.status == Status::FileOnly {
                    r.status = Status::Failed;
                    r.error = Some("a text this long needs flag files".into());
                }
            }
        }
        let count = |st| results.iter().filter(|(_, r)| r.status == st).count();
        let (live, file, missing, failed) = (
            count(Status::Live),
            count(Status::FileOnly),
            count(Status::Unavailable),
            count(Status::Failed),
        );
        for (name, r) in results {
            if let Some(e) = r.error {
                s.say(Level::Bad, format!("{name}: {e}"));
            }
            if let Some(i) = s.store.find(&name) {
                let flag = &mut s.store.flags[i];
                flag.status = r.status;
                if r.original.is_some() {
                    flag.original_value = r.original;
                }
            }
        }
        s.store.save_flags();
        if !wanted.is_empty() {
            s.say(
                if failed == 0 {
                    Level::Good
                } else {
                    Level::Warn
                },
                format!(
                    "Applied: {live} live ({changed} changed in memory, the rest already had \
                     the value), {file} through the file only, {missing} not native, \
                     {failed} failed"
                ),
            );
        }
    }

    /// Writes back whatever the client changed since the last round.
    fn enforce(&mut self) {
        let (mode, interval, all, paused) = {
            let s = self.handle.lock();
            let x = &s.store.settings;
            (
                x.enforcement_mode,
                x.watchdog_interval,
                x.enforce_all_flags,
                x.killswitch_active,
            )
        };
        if paused || mode == Enforcement::Off || !self.attached.as_ref().is_some_and(|a| a.armed) {
            return;
        }
        let now = Instant::now();
        let full = now >= self.next_watchdog;
        if full {
            self.next_watchdog = now + Duration::from_secs_f32(interval.clamp(0.5, 3600.0));
        } else if mode == Enforcement::Watchdog {
            return;
        }
        let wanted = self.wanted();
        let Some(a) = &mut self.attached else { return };
        let mut held = 0;
        let mut changed = Vec::new();
        for flag in &wanted {
            // Between full rounds: only what is cheap and safe to race.
            let fast = flag.kind != Type::String && (all || flag.name.starts_with("DF"));
            if !(full || fast) {
                continue;
            }
            let r = a.write(flag);
            if r.wrote {
                held += 1;
            }
            if r.original.is_some() && r.original != flag.original_value {
                changed.push((flag.name.clone(), r.original));
            }
        }
        if held == 0 {
            return;
        }
        let mut s = self.handle.lock();
        s.held += held;
        for (name, original) in changed {
            if let Some(i) = s.store.find(&name) {
                s.store.flags[i].original_value = original;
            }
        }
        s.store.save_flags();
    }

    fn revert(&mut self, flag: &Flag) -> Result<Option<String>, String> {
        let original = self.handle.lock().store.original(flag);
        let a = self.attached.as_mut().ok_or("no client is attached")?;
        let entries: Vec<Entry> = a
            .registry
            .find(&flag.name, flag.kind)
            .into_iter()
            .cloned()
            .collect();
        if entries.is_empty() {
            return Err("the client has no such native flag".into());
        }
        let mut now = None;
        for e in &entries {
            let raw = a.originals.remove(&e.addr);
            let captured = raw
                .as_ref()
                .and_then(|r| scan::decode_value(&a.process, e.kind, r));
            // Captured bytes equal to our value mean the flag file had set it
            // before the client started; then only a remembered value helps.
            let useful = captured
                .as_ref()
                .is_some_and(|c| !same_value(flag.kind, c, &flag.value));
            match (raw, &original) {
                (Some(raw), _) if useful => scan::restore(&a.process, e, &raw)?,
                (_, Some(text)) => {
                    if !scan::write_value(&a.process, e, text)? {
                        return Err("its original is too long for live memory".into());
                    }
                }
                _ => {
                    return Err(
                        "its original value is not known; \"Restart clean and dump\" records it"
                            .into(),
                    );
                }
            }
            now = scan::read_value(&a.process, e).ok();
        }
        Ok(now)
    }

    fn revert_to_original(&mut self, name: &str) {
        let flag = {
            let s = self.handle.lock();
            s.store.find(name).map(|i| s.store.flags[i].clone())
        };
        let Some(flag) = flag else { return };
        match self.revert(&flag) {
            Ok(value) => {
                let mut s = self.handle.lock();
                let value = value.unwrap_or_default();
                if let Some(i) = s.store.find(name) {
                    // The new value must hold, not the old one again.
                    s.store.flags[i].value = value.clone();
                    s.store.save_flags();
                }
                s.say(Level::Good, format!("{name} is back to {value:?}"));
            }
            Err(e) => self.say(Level::Bad, format!("{name}: {e}")),
        }
    }

    fn kill_switch(&mut self) {
        let active = self.handle.lock().store.settings.killswitch_active;
        if active {
            {
                let mut s = self.handle.lock();
                s.store.settings.killswitch_active = false;
                let names = std::mem::take(&mut s.store.settings.killswitch_prev_enabled);
                for f in &mut s.store.flags {
                    f.enabled |= names.contains(&f.name);
                }
                s.store.save_flags();
                s.store.save_settings();
                s.say(Level::Good, "Kill switch off: flags are back");
            }
            self.apply(false);
            return;
        }
        self.apply_at = None;
        let flags: Vec<Flag> = {
            let s = self.handle.lock();
            s.store
                .flags
                .iter()
                .filter(|f| f.enabled)
                .cloned()
                .collect()
        };
        let mut failed = Vec::new();
        for f in &flags {
            // The rest never reached memory.
            if let (Err(e), Status::Live) = (self.revert(f), f.status) {
                failed.push(format!("{}: {e}", f.name));
            }
        }
        {
            let mut s = self.handle.lock();
            s.store.settings.killswitch_active = true;
            s.store.settings.killswitch_prev_enabled =
                flags.iter().map(|f| f.name.clone()).collect();
            for f in &mut s.store.flags {
                f.enabled = false;
                f.status = Status::Idle;
            }
            s.store.save_flags();
            s.store.save_settings();
            s.say(
                Level::Warn,
                format!("Kill switch on: {} flags off", flags.len()),
            );
        }
        self.sync_files(&[]);
        if self.attached.is_some() {
            for f in failed {
                self.say(Level::Warn, format!("Not reverted: {f}"));
            }
        }
    }

    fn key(&mut self, key: &str) {
        let now = Instant::now();
        if self.last_key.is_some_and(|t| now - t < HOTKEY_COOLDOWN) {
            return;
        }
        if self.handle.lock().store.settings.killswitch_bind == key {
            self.last_key = Some(now);
            self.kill_switch();
            return;
        }
        let Some(a) = &self.attached else { return };
        if a.since.elapsed() < HOTKEY_GRACE {
            return;
        }
        self.last_key = Some(now);
        let mut off = Vec::new();
        let mut on = false;
        {
            let mut s = self.handle.lock();
            if s.store.settings.killswitch_active {
                return;
            }
            let mut said = Vec::new();
            for f in &mut s.store.flags {
                if f.unapply_bind == key {
                    if f.enabled {
                        off.push(f.clone());
                        f.status = Status::Idle;
                    }
                    f.enabled = !f.enabled;
                    on |= f.enabled;
                    said.push(format!(
                        "{} {}",
                        f.name,
                        if f.enabled { "on" } else { "off" }
                    ));
                } else if f.bind == key && f.enabled {
                    f.value = f.next_value();
                    on = true;
                    said.push(format!("{} = {}", f.name, f.value));
                }
            }
            s.store.save_flags();
            for line in said {
                s.say(Level::Info, format!("Hotkey {key}: {line}"));
            }
        }
        for f in &off {
            if let Err(e) = self.revert(f) {
                self.say(Level::Warn, format!("Not reverted: {}: {e}", f.name));
            }
        }
        if on {
            self.apply_memory();
        }
    }

    // ---- runtimes ---------------------------------------------------------

    fn launch(&mut self, link: Option<&str>) {
        let Some(runtime) = self.handle.lock().runtime().cloned() else {
            self.say(Level::Bad, "No runtime to launch");
            return;
        };
        let settings = self.handle.lock().store.settings.clone();
        if settings.auto_apply && !settings.killswitch_active && !self.clean_dump {
            self.write_files();
        }
        match runtime.launch(link) {
            Ok(child) => {
                self.children.push(child);
                self.say(Level::Info, format!("Starting {}", runtime.name));
            }
            Err(e) => self.say(Level::Bad, e),
        }
    }

    fn kill(&mut self) {
        let runtimes = self.handle.lock().runtimes.clone();
        let Some(game) = runtimes::find_game(&runtimes) else {
            return;
        };
        for graceful in [true, false] {
            if let Err(e) = platform::kill_process(game.pid, graceful) {
                self.say(Level::Bad, e);
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            while alive(game.pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                self.children
                    .retain_mut(|c| matches!(c.try_wait(), Ok(None)));
            }
            if !alive(game.pid) {
                break;
            }
        }
        if self.attached.is_some() {
            self.detached();
        }
    }

    fn fps_unlock(&self) {
        let (runtimes, on) = {
            let s = self.handle.lock();
            (s.runtimes.clone(), s.store.settings.fps_unlocker_enabled)
        };
        for r in &runtimes {
            if let Err(e) = r.set_fps_unlock(on) {
                self.say(Level::Bad, format!("{}: {e}", r.name));
            }
        }
        let text = if on {
            "Frame cap raised"
        } else {
            "Frame cap released"
        };
        self.say(
            Level::Info,
            format!("{text}; it takes effect at the next launch"),
        );
    }

    fn update_runtime(&self) {
        let Some(runtime) = self.handle.lock().runtime().cloned() else {
            return;
        };
        let Some(mut command) = runtime.update_command() else {
            self.say(Level::Warn, format!("{} updates itself", runtime.name));
            return;
        };
        self.say(Level::Info, format!("Updating {}", runtime.name));
        // Takes minutes: not on the thread that holds the flags.
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            let (level, text) = match command.output() {
                Ok(o) if o.status.success() => {
                    (Level::Good, format!("{} is up to date", runtime.name))
                }
                Ok(o) => (
                    Level::Bad,
                    format!(
                        "Update failed: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                ),
                Err(e) => (Level::Bad, format!("Cannot run flatpak: {e}")),
            };
            handle.lock().say(level, text);
        });
    }

    fn check_update(&self) {
        let handle = self.handle.clone();
        std::thread::spawn(move || {
            let (level, text) = match latest_release() {
                Ok(tag) if tag.trim_start_matches('v') == env!("CARGO_PKG_VERSION") => {
                    (Level::Good, "Syringe is up to date".to_string())
                }
                Ok(tag) => (
                    Level::Warn,
                    format!(
                        "Release {tag} is available: {}/releases",
                        env!("CARGO_PKG_REPOSITORY")
                    ),
                ),
                Err(e) => (Level::Warn, format!("Update check: {e}")),
            };
            handle.lock().say(level, text);
        });
    }

    fn links(&self, take: bool) {
        let previous = self.handle.lock().store.settings.previous_handler.clone();
        let result = if take {
            runtimes::take_links()
        } else {
            runtimes::release_links(&previous).map(|()| String::new())
        };
        let mut s = self.handle.lock();
        match result {
            Ok(replaced) => {
                s.store.settings.auto_launch_enabled = take;
                if take && !replaced.is_empty() {
                    s.store.settings.previous_handler = replaced;
                }
                let text = if take {
                    "Play buttons on roblox.com now open through Syringe"
                } else {
                    "Roblox links are back with their earlier handler"
                };
                s.say(Level::Good, text);
            }
            Err(e) => s.say(Level::Bad, e),
        }
        s.store.save_settings();
    }
}

struct Written {
    status: Status,
    /// The client's own value, when it was seen.
    original: Option<String>,
    /// Memory had to change.
    wrote: bool,
    error: Option<String>,
}

impl Attached {
    fn write(&mut self, flag: &Flag) -> Written {
        let mut out = Written {
            status: Status::Unavailable,
            original: None,
            wrote: false,
            error: None,
        };
        let entries: Vec<Entry> = self
            .registry
            .find(&flag.name, flag.kind)
            .into_iter()
            .cloned()
            .collect();
        for e in &entries {
            match self.write_entry(flag, e, &mut out) {
                Ok(true) => out.status = Status::Live,
                Ok(false) => out.status = Status::FileOnly,
                Err(error) => {
                    out.status = Status::Failed;
                    out.error = Some(error);
                    return out;
                }
            }
        }
        out
    }

    fn write_entry(&mut self, flag: &Flag, e: &Entry, out: &mut Written) -> Result<bool, String> {
        if flag.value.len() > e.kind.max_text() {
            return Ok(false);
        }
        let raw = scan::read_raw(&self.process, e)?;
        let current = scan::decode_value(&self.process, e.kind, &raw);
        let kind = e.kind.value_type();
        if current
            .as_ref()
            .is_some_and(|c| same_value(kind, c, &flag.value))
        {
            self.originals.entry(e.addr).or_insert(raw);
            return Ok(true);
        }
        // Not our value, so the client put it there: that is what a revert
        // has to bring back.
        self.originals.insert(e.addr, raw);
        out.original = current;
        out.wrote = true;
        scan::write_value(&self.process, e, &flag.value)
    }
}

pub fn dump_dir() -> PathBuf {
    data_dir().join("dumps")
}

pub fn open_store() -> Store {
    Store::open(config_dir())
}

/// Lists the flags of the client in this process.
pub fn read_registry(process: &Process, progress: &mut dyn FnMut(f32)) -> Result<Registry, String> {
    if runtimes::is_player(process.pid()) {
        crate::scan_windows::scan(process, progress)
    } else {
        scan::scan(process, progress)
    }
}

/// Whether the kernel keeps this user out of the client's memory.
#[cfg(unix)]
fn needs_password(pid: u32) -> bool {
    let direct = std::fs::File::options()
        .read(true)
        .write(true)
        .open(format!("/proc/{pid}/mem"));
    matches!(&direct, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Windows has no password for single processes; opening one just fails.
#[cfg(windows)]
fn needs_password(_pid: u32) -> bool {
    false
}

#[cfg(windows)]
fn alive(pid: u32) -> bool {
    platform::process_name(pid).is_some()
}

/// Running, not merely waiting for its parent to collect it.
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
        s.rsplit_once(')')
            .is_some_and(|(_, rest)| !rest.trim_start().starts_with(['Z', 'X']))
    })
}

fn latest_release() -> Result<String, String> {
    let url = env!("CARGO_PKG_REPOSITORY")
        .replace("https://github.com/", "https://api.github.com/repos/")
        + "/releases/latest";
    #[cfg(unix)]
    let mut curl = Command::new("curl");
    #[cfg(windows)]
    let mut curl = crate::windows::quiet("curl");
    let out = curl
        .args(["-fsSL", "--max-time", "15", "-A", "syringe", &url])
        .output()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if !out.status.success() {
        return Err("no published release found".into());
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    v["tag_name"]
        .as_str()
        .map(String::from)
        .ok_or_else(|| "no published release found".into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn failed_scan_keeps_the_opened_memory() {
        let dir = std::env::temp_dir().join(format!("syringe-engine-{}", std::process::id()));
        let (_, mut engine) = Engine::new(Store::open(dir.clone()), vec![]);
        // A child, so that no password is needed; it holds no flags.
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let game = Game {
            pid: child.id(),
            runtime: "test".into(),
        };
        let first = engine.attach(&game);
        let kept = engine.opened.as_ref().map(|(pid, _)| *pid);
        child.kill().unwrap();
        child.wait().unwrap();
        // Uses the kept memory: opening a dead process would set `denied`.
        let second = engine.attach(&game);
        std::fs::remove_dir_all(&dir).ok();
        assert!(first.is_err() && second.is_err());
        assert_eq!(kept, Some(game.pid));
        assert!(engine.denied.is_none() && engine.opened.is_none());
    }
}
