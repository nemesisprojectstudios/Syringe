//! End-to-end run against a real Roblox client, logged out and headless.
//!
//! Ignored by default because it needs an installed runtime. Point HOME and
//! the XDG variables at a throwaway profile first; see README, "Tests".
//!
//!     SYRINGE_LIVE=tophat cargo test --test live -- --ignored --nocapture
#![cfg(unix)]

use std::time::{Duration, Instant};

use syringe::engine::{Cmd, Engine, Handle, Link};
use syringe::flags::{Flag, Status};
use syringe::store::{Enforcement, Store};
use syringe::{runtimes, scan};

use ramona::platform::Process;

fn wait(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn status(h: &Handle, name: &str) -> Status {
    let s = h.lock();
    s.store.flags[s.store.find(name).unwrap()].status
}

#[test]
#[ignore = "needs an installed runtime and a throwaway profile"]
fn applies_holds_and_reverts() {
    let which = std::env::var("SYRINGE_LIVE").expect("SYRINGE_LIVE=tophat|<flatpak id>");
    let mut runtime = if which == "tophat" {
        runtimes::detect()
            .into_iter()
            .find(|r| r.id == "tophat")
            .expect("tophat on PATH")
    } else {
        runtimes::sandboxed(&which)
    };
    if which != "tophat" {
        runtime.command.insert(3, "--headless".into());
    }
    let flag_file = runtime.flag_file.clone();
    let dir = std::env::temp_dir().join(format!("syringe-live-{}", std::process::id()));
    let mut store = Store::open(dir.clone());
    store.settings.runtime = runtime.id.clone();
    // First without auto-apply: nothing may be written before Apply.
    store.settings.auto_apply = false;
    let (h, engine) = Engine::new(store, vec![runtime]);
    std::thread::spawn(move || engine.run());

    h.send(Cmd::Launch { link: None });
    wait("attach", 40, || {
        matches!(h.lock().link, Link::Attached(_) | Link::NeedsAdmin(_))
    });
    let Link::Attached(game) = h.lock().link.clone() else {
        panic!("this runtime refuses access without administrator rights");
    };
    // Mocktail ends headless runs right after start-up; hold it still.
    if which != "tophat" {
        let pid = game.pid.to_string();
        let stop = std::process::Command::new("kill")
            .args(["-STOP", &pid])
            .status();
        assert!(stop.unwrap().success());
    }
    let registry = h.lock().registry.clone().unwrap();
    let process = Process::open(game.pid).unwrap();
    let pick = |prefix: &str| {
        registry
            .entries
            .iter()
            .find(|e| {
                e.name.starts_with(prefix)
                    && registry.find(&e.name, e.kind.value_type()).len() == 1
                    && scan::read_value(&process, e).is_ok_and(|v| v.len() <= 22)
            })
            .unwrap_or_else(|| panic!("no {prefix} flag"))
            .clone()
    };
    let targets = [
        (pick("FFlag"), None),
        (pick("DFFlag"), None),
        (pick("DFInt"), Some("4242")),
        (pick("FInt"), Some("-17")),
        (pick("FLog"), Some("7")),
        (pick("FString"), Some("syringe")),
        (pick("DFString"), Some("exactly 22 characters.")),
    ];
    // Let the client finish loading its own settings.
    std::thread::sleep(Duration::from_millis(500));
    let read = |i: usize| scan::read_value(&process, &targets[i].0).unwrap();
    let before: Vec<String> = (0..targets.len()).map(read).collect();
    let wanted: Vec<String> = targets
        .iter()
        .zip(&before)
        .map(|((_, v), b)| v.map_or_else(|| (b != "true").to_string(), String::from))
        .collect();
    let mut flags: Vec<Flag> = targets
        .iter()
        .zip(&wanted)
        .map(|((e, _), v)| Flag::new(&e.name, v))
        .collect();
    flags.push(Flag::new("FFlagSyringeDoesNotExist", "true"));
    flags.push(Flag::new("FStringSyringeAlso", "x"));
    {
        let mut s = h.lock();
        let (added, errors) = s.store.add_flags(flags, "test");
        assert_eq!((added, errors), (9, vec![]));
    }
    let start = Instant::now();
    h.send(Cmd::Apply { manual: true });
    let first = targets[0].0.name.clone();
    wait("apply", 5, || status(&h, &first) == Status::Live);
    println!("applied after {:?}", start.elapsed());
    for (i, (e, _)) in targets.iter().enumerate() {
        println!("{}: {:?} -> {:?}", e.name, before[i], read(i));
        assert_eq!(read(i), wanted[i]);
        assert_eq!(status(&h, &e.name), Status::Live);
    }
    assert_eq!(status(&h, "FFlagSyringeDoesNotExist"), Status::Unavailable);
    // Memory only, until flag files are switched on.
    let file = || std::fs::read_to_string(&flag_file).unwrap_or_default();
    assert!(!file().contains(&first) && !file().contains("Syringe"));
    h.lock().store.settings.flag_files = true;
    h.send(Cmd::Apply { manual: true });
    wait("flag file", 5, || {
        file().contains(&first) && file().contains("FFlagSyringeDoesNotExist")
    });

    // Enforcement: act as the client and overwrite two flags.
    assert_eq!(h.lock().store.settings.enforcement_mode, Enforcement::Turbo);
    for i in [0, 2] {
        assert!(
            scan::write_value(
                &process,
                &targets[i].0,
                if i == 0 { &before[0] } else { "5" }
            )
            .unwrap()
        );
    }
    let start = Instant::now();
    wait("enforcement", 2, || {
        read(0) == wanted[0] && read(2) == wanted[2]
    });
    println!("held after {:?}", start.elapsed());

    h.send(Cmd::KillSwitch);
    wait("kill switch", 5, || {
        h.lock().store.settings.killswitch_active
    });
    wait("revert", 5, || read(0) == before[0]);
    std::thread::sleep(Duration::from_millis(200));
    for (i, (e, _)) in targets.iter().enumerate() {
        // The client's latest own value: "5" for the one overwritten above.
        let own = if i == 2 { "5" } else { &before[i] };
        assert_eq!(read(i), own, "{}", e.name);
    }
    let file = std::fs::read_to_string(&flag_file).unwrap_or_default();
    assert!(!file.contains("Syringe"), "{file}");

    h.send(Cmd::KillSwitch);
    wait("flags back", 5, || read(3) == wanted[3]);

    // Hotkeys: one flips the value, one turns the flag off and on.
    let on = |i: usize| h.lock().store.flags[i].enabled;
    {
        let mut s = h.lock();
        s.store.flags[0].bind = "F6".into();
        s.store.flags[3].unapply_bind = "F7".into();
    }
    std::thread::sleep(Duration::from_secs(5)); // grace after attaching
    h.send(Cmd::Key("F6".into()));
    wait("bind", 2, || read(0) == before[0]);
    std::thread::sleep(Duration::from_millis(250));
    h.send(Cmd::Key("F7".into()));
    wait("toggle off", 2, || !on(3) && read(3) == before[3]);
    std::thread::sleep(Duration::from_millis(250));
    h.send(Cmd::Key("F7".into()));
    wait("toggle on", 2, || on(3) && read(3) == wanted[3]);

    h.send(Cmd::Kill);
    wait("kill", 15, || h.lock().link == Link::Waiting);
    // Auto-apply is off, so closing clears the file.
    wait("file cleared", 5, || {
        !std::fs::read_to_string(&flag_file)
            .unwrap_or_default()
            .contains("Syringe")
    });
    if which == "tophat" {
        // A clean start records what the client itself uses, then applies.
        {
            let mut s = h.lock();
            s.store.settings.auto_apply = true;
            s.store.defaults.values.clear();
            for f in &mut s.store.flags {
                f.original_value = None;
            }
        }
        h.send(Cmd::CleanDump);
        wait("clean dump", 40, || {
            status(&h, &targets[3].0.name) == Status::Live
        });
        {
            let s = h.lock();
            for (e, _) in &targets {
                assert!(s.store.defaults.values.contains_key(&e.name), "{}", e.name);
            }
            assert_ne!(s.store.defaults.values[&targets[3].0.name], wanted[3]);
        }
        h.send(Cmd::Kill);
        wait("second kill", 15, || h.lock().link == Link::Waiting);
        h.send(Cmd::ClearFiles);
        wait("cleared", 5, || {
            !std::fs::read_to_string(&flag_file)
                .unwrap()
                .contains("Syringe")
        });
    }
    std::fs::remove_dir_all(dir).unwrap();
}
