# Syringe

A native Rust fork of [Roblox Fastflag Manager](https://github.com/4anti/Roblox-Fastflag-Manager)
for Linux. It edits FastFlags in a runtime's flag file and in the memory of the
running client, to test whether the upstream approach works on Linux.

Changing a client's memory is against Roblox's terms and can cost an account.
Use a throwaway one.

## Runtimes

| Runtime | Flag file | Live memory |
| --- | --- | --- |
| Tophat | yes | tested on Roblox 2.749 |
| Mocktail | yes | tested on Roblox 2.736 |
| Nightcap | yes | refuses access; needs "Attach as administrator" (not tested) |
| Sober | yes | not tested |

Mocktail and Tophat can be read without a password when Syringe starts them,
from its Launch button or a Play link. A client started elsewhere needs
administrator rights, because of the kernel's `ptrace_scope`.

Tests so far compare values in memory. Whether a given flag then changes the
game is up to the client, and Roblox ignores many flags in local files.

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
frame cap change is off by default. Text longer than 22 characters goes to the
flag file only.

## Build

Needs Rust 1.95 or newer, and [Ramona](https://github.com/nemesisprojectstudios/ramona)
in `../Ramona`.

    cargo build --release
    ./target/release/syringe

File dialogs need `zenity`. Hotkeys need read access to `/dev/input`, usually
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
