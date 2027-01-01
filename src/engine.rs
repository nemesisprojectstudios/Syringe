//! The worker: watches for a client, attaches, applies flags, holds them.
//!
//! Everything that touches a game process runs on this one thread. The window
//! edits the shared state and sends commands.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::process::Child;
#[cfg(unix)]
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use ramona::platform::{self, Process};

use crate::flags::{Flag, Status, Type, bare, same_value};
use crate::runtimes::{self, Finder, Game, Runtime};
use crate::scan::{self, Cells, Entry, Raw, Registry};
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
    pub runtimes: Arc<Vec<Runtime>>,
    pub link: Link,
    pub registry: Option<Arc<Registry>>,
    pub log: VecDeque<Line>,
    /// What the worker is doing right now, and how far along it is.
    pub busy: Option<(String, f32)>,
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

struct State {
    shared: Mutex<Shared>,
    /// Counts the changes to `shared`, so that nobody has to look for them.
    revision: AtomicU64,
    /// How often the client's own writes were undone since attaching.
    held: AtomicU64,
    on_change: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Clone)]
pub struct Handle {
    state: Arc<State>,
    tx: Sender<Cmd>,
}

impl Handle {
    pub fn lock(&self) -> Guard<'_> {
        let shared = self.state.shared.lock().unwrap_or_else(|e| e.into_inner());
        Guard {
            shared: Some(shared),
            changed: false,
            state: &self.state,
        }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    pub fn revision(&self) -> u64 {
        self.state.revision.load(Ordering::Acquire)
    }

    pub fn held(&self) -> u64 {
        self.state.held.load(Ordering::Relaxed)
    }

    /// Calls `f` after every change of the shared state, on any thread.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.state.on_change.set(Box::new(f));
    }

    pub fn notify(&self) {
        if let Some(f) = self.state.on_change.get() {
            f();
        }
    }
}

/// The locked state. Borrowing it mutably counts as a change.
pub struct Guard<'a> {
    /// None only while it is dropped.
    shared: Option<MutexGuard<'a, Shared>>,
    changed: bool,
    state: &'a State,
}

impl Deref for Guard<'_> {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        self.shared.as_ref().expect("held until dropped")
    }
}

impl DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Shared {
        self.changed = true;
        self.shared.as_mut().expect("held until dropped")
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.changed {
            self.state.revision.fetch_add(1, Ordering::Release);
            // Whoever is told may lock right away.
            self.shared = None;
            if let Some(f) = self.state.on_change.get() {
                f();
            }
        }
    }
}

/// These fight the frame cap in Roblox's settings file.
const FPS_FLAGS: [&str; 2] = [
    "TaskSchedulerTargetFps",
    "TaskSchedulerLimitTargetFpsTo2402",
];
/// Turbo waits this many times as long as its last check took, so it stays
/// below 5 % of one processor core however long the list is.
const TURBO_REST: u32 = 20;
const TURBO_MIN: Duration = Duration::from_millis(1);
const TURBO_MAX: Duration = Duration::from_millis(50);
/// How often to look for a client. Windows lists all processes each time.
const SEARCH_TICK: Duration = Duration::from_millis(if cfg!(windows) { 500 } else { 100 });
/// How often to see whether the attached client still runs.
const ALIVE_TICK: Duration = Duration::from_millis(100);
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

/// What a check of the client has to find, prepared so that it takes little
/// more than reading the cells.
struct Plan {
    /// State of the settings and flags it was made from.
    revision: u64,
    mode: Enforcement,
    interval: Duration,
    flags: Vec<Flag>,
    all: Round,
    /// Between full rounds: only what is cheap and safe to race. None: the
    /// same as `all`.
    fast: Option<Round>,
}

struct Round {
    cells: Cells,
    /// Per cell: the flag's place in the plan, the entry, the bytes wanted.
    checks: Vec<(usize, Entry, Raw)>,
}

impl Round {
    fn new(registry: &Registry, flags: &[Flag], take: impl Fn(&Flag) -> bool) -> Round {
        let checks: Vec<(usize, Entry, Raw)> = flags
            .iter()
            .enumerate()
            .filter(|(_, f)| take(f))
            .flat_map(|(i, f)| {
                let entries = registry.find(&f.name, f.kind).into_iter();
                entries.filter_map(move |e| {
                    let want = scan::encode_value(e.kind, &f.value).ok()??;
                    Some((i, e.clone(), want))
                })
            })
            .collect();
        let entries: Vec<&Entry> = checks.iter().map(|(_, e, _)| e).collect();
        Round {
            cells: Cells::new(&entries),
            checks,
        }
    }

    /// Places of the flags whose cells do not hold exactly the wanted bytes.
    fn differing(&mut self, process: &Process) -> Vec<usize> {
        self.cells.read(process);
        let holds = |i: usize, entry: &Entry, want: &Raw| {
            let cell = self.cells.get(i);
            cell.is_some_and(|c| c.starts_with(want) && entry.owns(c))
        };
        let checks = self.checks.iter().enumerate();
        let mut out: Vec<usize> = checks
            .filter(|(i, (_, entry, want))| !holds(*i, entry, want))
            .map(|(_, (flag, ..))| *flag)
            .collect();
        out.dedup();
        out
    }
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
    finder: Finder,
    plan: Option<Plan>,
    /// How long the last check of the flags took.
    round: Duration,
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
            runtimes: Arc::new(runtimes),
            link: Link::Waiting,
            registry: None,
            log: VecDeque::new(),
            busy: None,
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
            state: Arc::new(State {
                shared: Mutex::new(shared),
                revision: AtomicU64::new(0),
                held: AtomicU64::new(0),
                on_change: OnceLock::new(),
            }),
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
            finder: Default::default(),
            plan: None,
            round: Duration::ZERO,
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
        match (&self.attached, &self.plan) {
            (None, _) => SEARCH_TICK,
            (Some(a), Some(p)) if a.armed && p.mode == Enforcement::Turbo => {
                (self.round * TURBO_REST).clamp(TURBO_MIN, TURBO_MAX)
            }
            _ => ALIVE_TICK,
        }
    }

    /// One round of the background work.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if now >= self.next_monitor {
            self.next_monitor = now
                + if self.attached.is_some() {
                    ALIVE_TICK
                } else {
                    SEARCH_TICK
                };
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
                let n = self.revert(&flags).iter().filter(|r| r.is_ok()).count();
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
            // A readable byte proves it without asking the system for the
            // process, which is slow on Windows.
            let readable = a.process.read(a.registry.base, &mut [0]).is_ok();
            if readable || alive(a.game.pid) {
                if a.rescan_at.is_some_and(|at| Instant::now() >= at) {
                    self.rescan();
                }
                return;
            }
            self.detached();
        }
        let runtimes = self.handle.lock().runtimes.clone();
        let Some(game) = self.finder.find(&runtimes) else {
            self.scan_failures = 0;
            self.opened = None;
            self.denied = None;
            let mut s = self.handle.lock();
            if s.link != Link::Waiting {
                s.link = Link::Waiting;
            }
            return;
        };
        if self.denied == Some(game.pid) {
            return;
        }
        if let Err(e) = self.attach(&game) {
            self.scan_failures += 1;
            // Reading over and over slows the client down.
            let wait = Duration::from_millis(50 << self.scan_failures.min(10));
            self.next_monitor = Instant::now() + wait.min(Duration::from_secs(1));
            // The first attempts usually meet a client that still loads; by
            // now it had over five seconds.
            if self.scan_failures == 8 {
                self.say(Level::Warn, format!("Still trying to attach: {e}"));
            }
        }
    }

    fn detached(&mut self) {
        self.attached = None;
        self.plan = None;
        self.scan_failures = 0;
        self.apply_at = None;
        let settings = {
            let mut s = self.handle.lock();
            s.link = Link::Waiting;
            s.registry = None;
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
        let scanned = self.scan(&process).and_then(|r| {
            // Flags may have been added while the client filled them in.
            if runtimes::is_young(game.pid) && settle(&process, &r) {
                return self.scan(&process);
            }
            Ok(r)
        });
        let registry = match scanned {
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
        self.plan = None;
        self.handle.state.held.store(0, Ordering::Relaxed);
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
        let ours: HashSet<&str> = managed
            .get(&a.game.runtime)
            .into_iter()
            .flat_map(|m| m.keys().map(|n| bare(n)))
            .collect();
        let entries: Vec<&Entry> = a
            .registry
            .entries
            .iter()
            .filter(|e| !a.originals.contains_key(&e.addr) && !ours.contains(bare(&e.name)))
            .collect();
        let mut cells = Cells::new(&entries);
        cells.read(&a.process);
        let values: Vec<(&Entry, String)> = entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let cell = cells.get(i).filter(|c| e.owns(c))?;
                Some((*e, scan::decode_value(&a.process, e.kind, cell)?))
            })
            .collect();
        let mut s = self.handle.lock();
        let known = &s.store.defaults;
        let same = |(e, v): &(&Entry, String)| known.values.get(&e.name) == Some(v);
        if known.build == a.registry.build && values.iter().all(same) {
            return;
        }
        let known = &mut s.store.defaults;
        known.build = a.registry.build.clone();
        known
            .values
            .extend(values.into_iter().map(|(e, v)| (e.name.clone(), v)));
        s.store.save_defaults();
    }

    /// Writes the offsets to disk, which nothing has to wait for.
    fn save_dump(&self) {
        let Some(a) = &self.attached else { return };
        let keep = self.handle.lock().store.settings.offset_dump_keep;
        let (registry, handle) = (a.registry.clone(), self.handle.clone());
        std::thread::spawn(move || {
            let dir = dump_dir();
            let path = dir.join(format!("{}.json", registry.build));
            if keep > 0 {
                let text = scan::export(&registry, "json");
                if let Err(e) = write_atomic(&path, text.as_bytes()) {
                    let text = format!("Cannot save the dump: {e}");
                    handle.lock().say(Level::Bad, text);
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
        });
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
            let found = Arc::new(runtimes::detect());
            self.handle.lock().runtimes = found;
        }
        let runtimes = self.handle.lock().runtimes.clone();
        let mut managed = runtimes::load_managed();
        let mut ok = true;
        for r in runtimes.iter() {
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
        let written = a.write(&wanted.iter().collect::<Vec<_>>());
        let mut results: Vec<(&str, Written)> = wanted
            .iter()
            .map(|f| f.name.as_str())
            .zip(written)
            .collect();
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
        let places = s.store.places(results.iter().map(|(name, _)| *name));
        let mut learned = false;
        for ((name, r), place) in results.into_iter().zip(places) {
            if let Some(e) = r.error {
                s.say(Level::Bad, format!("{name}: {e}"));
            }
            if let Some(i) = place {
                let flag = &mut s.store.flags[i];
                flag.status = r.status;
                if r.original.is_some() && r.original != flag.original_value {
                    flag.original_value = r.original;
                    learned = true;
                }
            }
        }
        if learned {
            s.store.save_flags();
        }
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

    fn plan(&self, registry: &Registry) -> Plan {
        // Taken first: a change meanwhile then leads to another plan.
        let revision = self.handle.revision();
        let settings = self.handle.lock().store.settings.clone();
        let mode = if settings.killswitch_active {
            Enforcement::Off
        } else {
            settings.enforcement_mode
        };
        let flags = if mode == Enforcement::Off {
            vec![]
        } else {
            self.wanted()
        };
        let all = settings.enforce_all_flags;
        let fast = |f: &Flag| f.kind != Type::String && (all || f.name.starts_with("DF"));
        Plan {
            revision,
            mode,
            interval: Duration::from_secs_f32(settings.watchdog_interval.clamp(0.5, 3600.0)),
            all: Round::new(registry, &flags, |_| true),
            fast: (mode == Enforcement::Turbo && !flags.iter().all(fast))
                .then(|| Round::new(registry, &flags, fast)),
            flags,
        }
    }

    /// Writes back whatever the client changed since the last round.
    fn enforce(&mut self) {
        let Some(registry) = self.attached.as_ref().filter(|a| a.armed) else {
            return;
        };
        let current = |p: &Plan| p.revision == self.handle.revision();
        if !self.plan.as_ref().is_some_and(current) {
            self.plan = Some(self.plan(&registry.registry));
        }
        let (Some(plan), Some(a)) = (&mut self.plan, &mut self.attached) else {
            return;
        };
        let now = Instant::now();
        let full = now >= self.next_watchdog;
        if plan.mode == Enforcement::Off || !full && plan.mode == Enforcement::Watchdog {
            return;
        }
        if full {
            self.next_watchdog = now + plan.interval;
        }
        let round = match &mut plan.fast {
            Some(fast) if !full => fast,
            _ => &mut plan.all,
        };
        let differing = round.differing(&a.process);
        if differing.is_empty() {
            self.round = now.elapsed();
            return;
        }
        let flags: Vec<&Flag> = differing.iter().map(|i| &plan.flags[*i]).collect();
        let written = a.write(&flags);
        self.round = now.elapsed();
        let held = written.iter().filter(|r| r.wrote).count() as u64;
        self.handle.state.held.fetch_add(held, Ordering::Relaxed);
        let changed: Vec<(&str, Option<String>)> = flags
            .iter()
            .zip(written)
            .filter(|(f, r)| r.original.is_some() && r.original != f.original_value)
            .map(|(f, r)| (f.name.as_str(), r.original))
            .collect();
        if changed.is_empty() {
            return;
        }
        let mut s = self.handle.lock();
        for (name, original) in changed {
            if let Some(i) = s.store.find(name) {
                s.store.flags[i].original_value = original;
            }
        }
        s.store.save_flags();
    }

    /// Puts flags back in the client; one result per flag.
    fn revert(&mut self, flags: &[Flag]) -> Vec<Result<(), String>> {
        let Some(a) = &mut self.attached else {
            return vec![Err("no client is attached".into()); flags.len()];
        };
        let known: Vec<Option<String>> = {
            let s = self.handle.lock();
            flags.iter().map(|f| s.store.original(f)).collect()
        };
        a.revert(flags, &known)
    }

    /// The flag's value in the client now.
    fn read(&self, flag: &Flag) -> Result<String, String> {
        let a = self.attached.as_ref().ok_or("no client is attached")?;
        let entries = a.registry.find(&flag.name, flag.kind);
        let entry = entries.last().ok_or("the client has no such native flag")?;
        scan::read_value(&a.process, entry)
    }

    fn revert_to_original(&mut self, name: &str) {
        let flag = {
            let s = self.handle.lock();
            s.store.find(name).map(|i| s.store.flags[i].clone())
        };
        let Some(flag) = flag else { return };
        let reverted = self.revert(std::slice::from_ref(&flag)).remove(0);
        match reverted.and_then(|()| self.read(&flag)) {
            Ok(value) => {
                let mut s = self.handle.lock();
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
                let names: HashSet<String> = names.into_iter().collect();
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
        for (f, result) in flags.iter().zip(self.revert(&flags)) {
            // The rest never reached memory.
            if let (Err(e), Status::Live) = (result, f.status) {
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
        for (f, result) in off.iter().zip(self.revert(&off)) {
            if let Err(e) = result {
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
                std::thread::sleep(Duration::from_millis(5));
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
        for r in runtimes.iter() {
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
    /// Writes flags that differ and reads them back; one result per flag.
    fn write(&mut self, flags: &[&Flag]) -> Vec<Written> {
        let registry = self.registry.clone();
        let mut out: Vec<Written> = Vec::with_capacity(flags.len());
        let mut targets: Vec<(usize, &Entry)> = Vec::with_capacity(flags.len());
        for (i, flag) in flags.iter().enumerate() {
            let entries = registry.find(&flag.name, flag.kind);
            targets.extend(entries.into_iter().map(|e| (i, e)));
            out.push(Written {
                status: Status::Unavailable,
                original: None,
                wrote: false,
                error: None,
            });
        }
        let cells = self.cells(&targets);
        let mut wrote: Vec<((usize, &Entry), Raw)> = Vec::new();
        for (n, (i, e)) in targets.iter().enumerate() {
            let out = &mut out[*i];
            // One cell that fails decides for the flag.
            if out.error.is_some() {
                continue;
            }
            match self.write_entry(flags[*i], e, cells.get(n), out) {
                Ok((status, bytes)) => {
                    out.status = status;
                    wrote.extend(bytes.map(|b| ((*i, *e), b)));
                }
                Err(error) => out.fail(error),
            }
        }
        for (i, error) in self.not_held(&wrote) {
            out[i].fail(error);
        }
        out
    }

    fn cells(&self, targets: &[(usize, &Entry)]) -> Cells {
        let entries: Vec<&Entry> = targets.iter().map(|(_, e)| *e).collect();
        let mut cells = Cells::new(&entries);
        cells.read(&self.process);
        cells
    }

    /// Reads written cells back: which flags the client has overruled.
    fn not_held(&self, wrote: &[((usize, &Entry), Raw)]) -> Vec<(usize, String)> {
        let targets: Vec<(usize, &Entry)> = wrote.iter().map(|(target, _)| *target).collect();
        let cells = self.cells(&targets);
        let checks = wrote.iter().enumerate();
        checks
            .filter(|(n, (_, bytes))| !cells.get(*n).is_some_and(|c| c.starts_with(bytes)))
            .map(|(_, ((i, e), _))| {
                let error = format!("{}: the client changed it back at once", e.name);
                (*i, error)
            })
            .collect()
    }

    /// The flag's status if its cell stays as it is now, and what was written.
    fn write_entry(
        &mut self,
        flag: &Flag,
        e: &Entry,
        cell: Option<&[u8]>,
        out: &mut Written,
    ) -> Result<(Status, Option<Raw>), String> {
        if flag.value.len() > e.kind.max_text() {
            return Ok((Status::FileOnly, None));
        }
        let cell = owned(e, cell)?;
        let Some(bytes) = scan::encode_value(e.kind, &flag.value)? else {
            return Ok((Status::FileOnly, None));
        };
        let current = (!cell.starts_with(&bytes))
            .then(|| scan::decode_value(&self.process, e.kind, cell))
            .flatten();
        let same = |c: &String| same_value(e.kind.value_type(), c, &flag.value);
        if cell.starts_with(&bytes) || current.as_ref().is_some_and(same) {
            self.originals.entry(e.addr).or_insert_with(|| cell.into());
            return Ok((Status::Live, None));
        }
        // Not our value, so the client put it there: that is what a revert
        // has to bring back.
        self.originals.insert(e.addr, cell.into());
        out.original = current;
        out.wrote = true;
        self.process.write(e.addr, &bytes)?;
        Ok((Status::Live, Some(bytes)))
    }

    /// Puts flags back. `known`: their values from earlier, where known.
    fn revert(&mut self, flags: &[Flag], known: &[Option<String>]) -> Vec<Result<(), String>> {
        let registry = self.registry.clone();
        let mut out: Vec<Result<(), String>> = Vec::with_capacity(flags.len());
        let mut targets: Vec<(usize, &Entry)> = Vec::with_capacity(flags.len());
        for (i, flag) in flags.iter().enumerate() {
            let entries = registry.find(&flag.name, flag.kind);
            out.push(if entries.is_empty() {
                Err("the client has no such native flag".into())
            } else {
                Ok(())
            });
            targets.extend(entries.into_iter().map(|e| (i, e)));
        }
        let cells = self.cells(&targets);
        let mut wrote: Vec<((usize, &Entry), Raw)> = Vec::new();
        for (n, (i, e)) in targets.iter().enumerate() {
            if out[*i].is_err() {
                continue;
            }
            match self.revert_entry(&flags[*i], e, cells.get(n), &known[*i]) {
                Ok(bytes) => wrote.push(((*i, *e), bytes)),
                Err(error) => out[*i] = Err(error),
            }
        }
        for (i, error) in self.not_held(&wrote) {
            out[i] = Err(error);
        }
        out
    }

    /// Writes what the cell held before and returns it.
    fn revert_entry(
        &mut self,
        flag: &Flag,
        e: &Entry,
        cell: Option<&[u8]>,
        known: &Option<String>,
    ) -> Result<Raw, String> {
        let raw = self.originals.remove(&e.addr);
        // Captured bytes equal to our value mean the flag file had set it
        // before the client started; then only a remembered value helps.
        let useful = raw.filter(|raw| {
            scan::decode_value(&self.process, e.kind, raw)
                .is_some_and(|c| !same_value(flag.kind, &c, &flag.value))
        });
        let bytes = match (useful, known) {
            (Some(mut raw), _) => {
                raw.truncate(e.kind.value_len());
                raw
            }
            (None, Some(text)) => scan::encode_value(e.kind, text)?
                .ok_or("its original is too long for live memory")?,
            (None, None) => {
                return Err(
                    "its original value is not known; \"Restart clean and dump\" records it".into(),
                );
            }
        };
        owned(e, cell)?;
        self.process.write(e.addr, &bytes)?;
        Ok(bytes)
    }
}

impl Written {
    fn fail(&mut self, error: String) {
        self.status = Status::Failed;
        self.error = Some(error);
    }
}

/// Waits until a client that just started has filled in its flags; whether it
/// changed any meanwhile. Writing earlier would be for nothing, and the values
/// would not yet be the client's own.
fn settle(process: &Process, registry: &Registry) -> bool {
    /// Pauses of up to 130 ms were seen before it loads its settings, which
    /// changes thousands of flags, and of 22 ms from then on.
    const QUIET: Duration = Duration::from_millis(250);
    const QUIET_LOADED: Duration = Duration::from_millis(100);
    const LOADED: usize = 1000;
    const LONGEST: Duration = Duration::from_secs(2);
    let entries: Vec<&Entry> = registry.entries.iter().collect();
    let mut cells = Cells::new(&entries);
    cells.read(process);
    let mut last = cells.clone();
    let start = Instant::now();
    let (mut quiet, mut changed) = (start, 0);
    let enough = |changed| {
        if changed < LOADED {
            QUIET
        } else {
            QUIET_LOADED
        }
    };
    while quiet.elapsed() < enough(changed) && start.elapsed() < LONGEST {
        std::thread::sleep(Duration::from_millis(10));
        cells.read(process);
        let differs = |i: &usize| cells.get(*i) != last.get(*i);
        let new = (0..entries.len()).filter(differs).count();
        if new > 0 {
            last.clone_from(&cells);
            quiet = Instant::now();
            changed += new;
        }
    }
    changed > 0
}

/// The bytes of a cell, if it could be read and still is the flag's.
fn owned<'a>(e: &Entry, cell: Option<&'a [u8]>) -> Result<&'a [u8], String> {
    let cell = cell.ok_or_else(|| format!("{}: unreadable", e.name))?;
    if e.owns(cell) {
        Ok(cell)
    } else {
        Err(e.moved())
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
