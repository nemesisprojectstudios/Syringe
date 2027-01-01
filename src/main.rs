// A window program: Windows would open a console next to it otherwise.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::sync::mpsc::{Receiver, Sender, channel};

use syringe::engine::{self, Cmd, Handle};
use syringe::{gui, hotkeys, runtimes, scan};

#[cfg_attr(unix, path = "main_unix.rs")]
#[cfg_attr(windows, path = "main_windows.rs")]
mod os;

const USAGE: &str = "Usage:
  syringe                      open the window
  syringe --background         run without a window, with a tray icon
  syringe <roblox link>        start the client with a link and hold the flags
  syringe probe [NAME[=VALUE]…]
                               attach to the running client, report what works,
                               read flags or write them once
  syringe --version | --help";

fn main() {
    #[cfg(windows)]
    syringe::windows::attach_console();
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

/// What the tray or a second start asks of the running instance.
enum Ask {
    Show,
    Quit,
}

fn run(link: Option<String>, window: bool) -> Result<(), String> {
    let request = link
        .as_ref()
        .map_or_else(|| "show".into(), |l| format!("link {l}"));
    if os::hand_over(&request)? {
        return Ok(());
    }
    let handle = engine::start(engine::open_store());
    hotkeys::start(handle.clone());
    let (tx, asks) = channel();
    os::listen(handle.clone(), tx.clone());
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
    os::release();
    result
}

/// Serves a line another start of Syringe sent.
fn answer(line: &str, handle: &Handle, tx: &Sender<Ask>) {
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

fn background(handle: &Handle, tx: Sender<Ask>, asks: &Receiver<Ask>) {
    // Kept alive until the end; without a tray, starting syringe again opens
    // the window.
    let tray = os::tray(handle.clone(), tx);
    // Requests from before the window closed are answered already.
    while asks.try_recv().is_ok() {}
    let ask = asks.recv();
    drop(tray);
    if let Ok(Ask::Show) = ask {
        // A window library starts only once per process.
        os::start_again();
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
    let process = runtimes::open_client(game.pid)?;
    println!(
        "memory    {}",
        if process.read_only() {
            "read only"
        } else {
            "read and write"
        }
    );
    let registry = engine::read_registry(&process, &mut |_| {})?;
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
