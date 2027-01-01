# Syringe

A native Rust fork of [Roblox Fastflag Manager](https://github.com/4anti/Roblox-Fastflag-Manager)
for Linux, with a Windows version. It changes FastFlags in the memory of the
running client, to test whether the upstream approach works on Linux.

Changing a client's memory is against Roblox's terms and can cost an account.
Use a throwaway one.

## Runtimes

| Runtime | Flag file | Live memory |
| --- | --- | --- |
| Tophat | yes | tested on Roblox 2.749 |
| Mocktail | yes | tested on Roblox 2.736 |
| Nightcap | yes | refuses access; needs "Attach as administrator" |
| Sober | yes | tested on Sober 1.9.0 with Roblox 2.750; needs "Attach as administrator" |
| Windows: Tophat | yes | not tested on Windows; see below |
| Windows: Roblox | yes | not tested on Windows; see below |
| Windows: Bloxstrap, Fishstrap, Froststrap, Voidstrap, Plexity | yes | same |

Mocktail and Tophat can be read without a password when Syringe starts them,
from its Launch button or a Play link. A client started elsewhere needs
administrator rights, because of the kernel's `ptrace_scope`. Syringe then opens
your desktop's password window, starting `hyprpolkitagent` or
`plasma-polkit-agent` if none runs. Do not start Syringe with `sudo`.

Clients do react to live writes: with every log flag raised in memory only,
Roblox 2.749 wrote 290,000 log lines at start instead of 190. Some flags are read
only once during start-up, so a live change comes too late. For those, switch on
"Also write the runtimes' flag files" in Settings.

### Windows

This part compiles and its flag scanner passes tests on simulated memory. It has
not run on Windows or against a real Windows client yet.

Flags go into `ClientAppSettings.json` by default and apply at the next launch.
For live changes Syringe asks Windows only for the rights to change, read and
write the client's memory (`0x38`), like the original tool. Roblox's protection
(Hyperion) is reported to refuse requests that also ask to query the process.
Whether it accepts this one, and lets the writes through, is untested. The
original tool also writes through hidden system calls; Syringe does not. A
refusal is shown in the log. "Attach as administrator" restarts Syringe with
administrator rights, which may not help against Hyperion.

Tophat runs Roblox's Android client on Windows too, without Hyperion. Syringe
finds it once Tophat has been started, by its folder in `%APPDATA%`. To launch it
from Syringe, let Tophat open Roblox links or put `tophat.exe` on `PATH`.

## Features

- Flags: add, edit, search, sort, reorder, undo; status of each flag
- Catalog of about 17,600 names, replaced by the client's own once attached
- Presets: save, use, merge with a choice per conflict, import, export
- Import and export: JSON, Base64 and KEY=VALUE, by file or clipboard
- Holding: overwritten values are written back (Turbo, Watchdog or Off)
- Hotkeys per flag, value cycling, and a kill switch that restores originals
- Offset dumper with C++ header, JSON and text export
- Launch, restart, stop and update a runtime; Play links; frame cap; tray icon

Differences from upstream: no ads, telemetry, anti-tamper code or hidden system
calls. The Windows version changer is replaced by the runtime's own update. The
frame cap change is off by default, and so is writing flag files on Linux. Text
longer than 22 characters (Windows player: 15) needs flag files.

## Build

Needs Rust 1.95 or newer, and [Ramona](https://github.com/nemesisprojectstudios/ramona)
in `../Ramona`.

    cargo build --release
    ./target/release/syringe

The Windows program can be built on Linux with MinGW (`mingw-w64-gcc`) and the
Rust standard library for `x86_64-pc-windows-gnu`:

    cargo build --release --target x86_64-pc-windows-gnu

On Linux, file dialogs need `zenity`. Hotkeys need read access to `/dev/input`, usually
through the `input` group. Run `syringe --help` for the command line.

## Tests

    cargo test

The live test starts a real client, so it is off by default. It writes flag
files: point `HOME` and the `XDG_*_HOME` variables at a throwaway profile that
holds a copy of the runtime's Roblox files and no login. For Tophat, set
`headless: true` in that profile's `config.yaml`.

    SYRINGE_LIVE=tophat cargo test --test live -- --ignored --nocapture
    SYRINGE_LIVE=space.bigrat.mocktail cargo test --test live -- --ignored --nocapture

A client takes 1 to 2 GB of memory. Do not run it beside a release build on a
small machine without swap.

## License

[PolyForm Noncommercial 1.0.0](LICENSE), as upstream.
Required Notice: Copyright (c) 2026 4nti

Ramona, which Syringe includes, stays under the AGPL-3.0-or-later. An additional
permission in its license allows this combination.
