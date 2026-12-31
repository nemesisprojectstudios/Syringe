use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use syringe::engine::{self, Cmd, Handle, Level};
use syringe::{gui, hotkeys, runtimes, scan};

const USAGE: &str = "Usage:
  syringe                      open the window
  syringe --background         run without a window, with a tray icon
  syringe <roblox link>        start the client with a link and hold the flags
  syringe probe [NAME[=VALUE]…]
                               attach to the running client, report what works,
                               read flags or write them once
  syringe --version | --help";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let mut link = None;
    let mut window = true;
    match args[..] {
        // Ramona starts its elevated helper as this same program.
        ["--daemon", "--stdio"] => return ramona::daemon::serve_stdio(),
        ["--version"] => return println!("syringe {}", env!("CARGO_PKG_VERSION")),
        ["probe", ref flags @ ..] => return exit(probe(flags)),
        [] => {}
        ["--background"] => window = false,
        [l] if runtimes::is_roblox_link(l) => link = Some(l.to_string()),
        ["--help" | "-h"] => return println!("{USAGE}"),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
    exit(run(link, window));
}

fn exit(result: Result<(), String>) {
    if let Err(e) = result {
        eprintln!("syringe: {e}");
        std::process::exit(1);
    }
}

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map_or_else(syringe::store::config_dir, PathBuf::from)
        .join("syringe.sock")
}

/// What the tray or a second start asks of the running instance.
enum Ask {
    Show,
    Quit,
}

fn run(link: Option<String>, window: bool) -> Result<(), String> {
    // As root it would use root's settings and start Roblox as root.
    if std::fs::metadata("/proc/self").is_ok_and(|m| m.uid() == 0) {
        return Err(
            "start it as your normal user, without sudo. Use \"Attach as \
                    administrator\" in the window; it asks for your password"
                .into(),
        );
    }
    let path = socket_path();
    if let Ok(mut running) = UnixStream::connect(&path) {
        let request = link.map_or_else(|| "show".into(), |l| format!("link {l}"));
        return writeln!(running, "{request}").map_err(|e| format!("running instance: {e}"));
    }
    // Nobody answered: a leftover of a crashed run.
    let _ = std::fs::remove_file(&path);
    let handle = engine::start(engine::open_store());
    hotkeys::start(handle.clone());
    let (tx, asks) = channel();
    match UnixListener::bind(&path) {
        Ok(listener) => {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            listen(listener, handle.clone(), tx.clone());
        }
        Err(e) => handle
            .lock()
            .say(Level::Warn, format!("Links need a second window: {e}")),
    }
    if handle.lock().store.settings.auto_update {
        handle.send(Cmd::CheckUpdate);
    }
    if let Some(l) = link {
        handle.send(Cmd::Launch { link: Some(l) });
    }
    let mut result = Ok(());
    if window {
        result = gui::run(handle.clone());
    }
    let stay = !window || (result.is_ok() && handle.lock().store.settings.close_to_tray);
    if stay {
        background(&handle, tx, &asks);
    }
    let _ = std::fs::remove_file(&path);
    result
}

fn listen(listener: UnixListener, handle: Handle, tx: Sender<Ask>) {
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_err() {
                continue;
            }
            match line.trim_end().split_once(' ') {
                Some(("link", l)) if runtimes::is_roblox_link(l) => {
                    handle.send(Cmd::Launch {
                        link: Some(l.to_string()),
                    });
                }
                _ if line.trim_end() == "show" => {
                    let _ = tx.send(Ask::Show);
                }
                _ => {}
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

fn background(handle: &Handle, tx: Sender<Ask>, asks: &Receiver<Ask>) {
    use ksni::blocking::TrayMethods;
    let tray = Tray {
        handle: handle.clone(),
        tx,
    };
    // Kept alive until the end; without a tray, starting syringe again opens
    // the window.
    let _tray = tray
        .spawn()
        .inspect_err(|e| eprintln!("syringe: no tray icon: {e}"));
    // Requests from before the window closed are answered already.
    while asks.try_recv().is_ok() {}
    if let Ok(Ask::Show) = asks.recv() {
        // A window library starts only once per process. Replacing the
        // program keeps the process, and with it the right to read a client
        // it started.
        use std::os::unix::process::CommandExt;
        let _ = std::fs::remove_file(socket_path());
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let e = std::process::Command::new(exe).exec();
        eprintln!("syringe: cannot reopen the window: {e}");
    }
}

/// Step-by-step report for one client, without touching files or settings.
fn probe(flags: &[&str]) -> Result<(), String> {
    let runtimes = runtimes::detect();
    for r in &runtimes {
        println!(
            "runtime   {} (Roblox {})",
            r.name,
            r.roblox_version().as_deref().unwrap_or("unknown")
        );
    }
    let game = runtimes::find_game(&runtimes).ok_or("no running client found")?;
    println!("client    pid {} in {}", game.pid, game.runtime);
    let process = ramona::platform::Process::open(game.pid)?;
    println!(
        "memory    {}",
        if process.read_only() {
            "read only"
        } else {
            "read and write"
        }
    );
    let registry = scan::scan(&process, &mut |_| {})?;
    println!(
        "registry  {} flags, build {}, base {:#x}",
        registry.entries.len(),
        registry.build,
        registry.base
    );
    for arg in flags {
        let (name, value) = arg
            .split_once('=')
            .map_or((*arg, None), |(n, v)| (n, Some(v)));
        let kind = syringe::flags::infer_type(name, value.unwrap_or_default());
        let entries = registry.find(name, kind);
        if entries.is_empty() {
            println!("{name}: not a native flag of this client");
        }
        for e in entries {
            let old = scan::read_value(&process, e)?;
            print!("{} @ {:#x}: {old:?}", e.name, e.addr - registry.base);
            match value
                .map(|v| scan::write_value(&process, e, v))
                .transpose()?
            {
                None => println!(),
                Some(true) => println!(" -> {:?}", scan::read_value(&process, e)?),
                Some(false) => println!(" (new value too long for live memory)"),
            }
        }
    }
    Ok(())
}
