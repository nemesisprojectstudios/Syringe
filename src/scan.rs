//! Finds the FastFlag registry inside a running Android Roblox client.
//!
//! The Linux runtimes all run the Android build's libroblox.so; for the Windows
//! client see `scan_windows`. The Android build registers
//! every native flag at start-up in one of two ways, both readable from
//! outside:
//!
//! * newer builds (seen: 2.749, 2.750) keep a table of 32-byte rows
//!   `{ name, length, cell, kind << 32 | scope }` in writable data;
//! * older builds (seen: 2.736) have one small function per flag that loads
//!   the same facts into registers and jumps to the registration routine.
//!
//! A cell holds the value first. For booleans, integers and log levels the
//! name pointer follows, so each address is checked against its own flag name
//! and no per-build offsets are needed.

use std::collections::HashMap;

use ramona::platform::Process;

use crate::flags::{Type, bare, parse_bool, split_name};
use crate::runtimes::client_regions;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Bool,
    Int,
    Log,
    /// Only the Windows client has native ones.
    Float,
    /// A libc++ string, as on Android.
    String,
    /// A string of Microsoft's library, as in the Windows client.
    MsvcString,
}

impl Kind {
    pub fn value_type(self) -> Type {
        match self {
            Kind::Bool => Type::Bool,
            Kind::Int | Kind::Log => Type::Int,
            Kind::Float => Type::Float,
            Kind::String | Kind::MsvcString => Type::String,
        }
    }

    /// The part of a full name between the scope and the bare name.
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Kind::Bool => "FFlag",
            Kind::Int => "FInt",
            Kind::Log => "FLog",
            Kind::Float => "FFloat",
            Kind::String | Kind::MsvcString => "FString",
        }
    }

    /// Bytes the value itself takes.
    pub(crate) fn value_len(self) -> usize {
        match self {
            Kind::Bool | Kind::Log => 1,
            Kind::Int | Kind::Float => 4,
            Kind::String => 24,
            Kind::MsvcString => 32,
        }
    }

    /// Longest text that fits inside the string object itself.
    pub fn max_text(self) -> usize {
        match self {
            Kind::String => 22,
            Kind::MsvcString => 15,
            _ => usize::MAX,
        }
    }

    fn cell_size(self) -> usize {
        match self {
            Kind::Log => 16,
            _ => 24,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Full name, e.g. "DFIntFoo".
    pub name: String,
    pub kind: Kind,
    pub addr: u64,
    /// Points at the registered name; only for self-describing cells.
    name_ptr: Option<u64>,
}

impl Entry {
    /// An entry whose cell does not point back at its name.
    pub(crate) fn unnamed(name: String, kind: Kind, addr: u64) -> Entry {
        Entry {
            name,
            kind,
            addr,
            name_ptr: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Registry {
    pub entries: Vec<Entry>,
    /// Bare name -> indices, because a DF and an F flag may share one.
    index: HashMap<String, Vec<usize>>,
    pub base: u64,
    /// GNU build id of the client library, or the Windows version folder.
    pub build: String,
}

const SCOPE_FAST: u32 = 1;
const SCOPE_DYNAMIC: u32 = 2;
const SCOPE_SYNCED: u32 = 4;

/// A client has about 14,000 flags; far fewer means the scan went wrong.
pub(crate) const MIN_FLAGS: usize = 1000;

struct Block {
    start: u64,
    writable: bool,
    code: bool,
    data: Vec<u8>,
}

struct Image {
    blocks: Vec<Block>,
}

impl Image {
    fn at(&self, addr: u64) -> Option<(&Block, usize)> {
        let i = self.blocks.partition_point(|b| b.start <= addr);
        let block = self.blocks.get(i.checked_sub(1)?)?;
        let offset = (addr - block.start) as usize;
        (offset < block.data.len()).then_some((block, offset))
    }

    fn bytes(&self, addr: u64, len: usize) -> Option<&[u8]> {
        let (block, offset) = self.at(addr)?;
        block.data.get(offset..offset.checked_add(len)?)
    }

    fn u64(&self, addr: u64) -> Option<u64> {
        self.bytes(addr, 8).map(read_u64)
    }

    /// A flag name: identifier characters, zero-terminated.
    fn name(&self, addr: u64) -> Option<&str> {
        let (block, offset) = self.at(addr)?;
        let rest = &block.data[offset..];
        let len = rest.iter().take(200).position(|b| *b == 0)?;
        let ident = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
        if len < 3 || !rest[..len].iter().all(ident) {
            return None;
        }
        std::str::from_utf8(&rest[..len]).ok()
    }
}

pub(crate) fn read_u64(b: &[u8]) -> u64 {
    u64::from_le_bytes(b[..8].try_into().expect("eight bytes"))
}

pub(crate) fn read_u32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().expect("four bytes"))
}

/// Reads the client image and lists its flags. `progress` gets 0.0..=1.0.
pub fn scan(process: &Process, progress: &mut dyn FnMut(f32)) -> Result<Registry, String> {
    let regions = client_regions(&process.regions()?);
    let total: u64 = regions.iter().map(|r| r.end - r.start).sum();
    let mut image = Image { blocks: Vec::new() };
    let mut done = 0;
    for r in &regions {
        let mut data = vec![0u8; (r.end - r.start) as usize];
        // Pages can vanish or be unreadable device memory; the count of
        // flags found decides whether enough was readable.
        if process.read(r.start, &mut data).is_ok() {
            image.blocks.push(Block {
                start: r.start,
                writable: r.perms.as_bytes().get(1) == Some(&b'w'),
                code: r.perms.contains('x'),
                data,
            });
        }
        done += r.end - r.start;
        progress(0.8 * done as f32 / total.max(1) as f32);
    }
    let registry = decode(&image);
    progress(1.0);
    if registry.entries.len() < MIN_FLAGS {
        return Err(format!(
            "found only {} flags: the client is still loading, or this build stores them \
             in a way Syringe does not know",
            registry.entries.len()
        ));
    }
    Ok(registry)
}

struct Row {
    name: u64,
    cell: u64,
    kind: Option<Kind>,
    scope: u32,
}

fn table_rows(block: &Block, out: &mut Vec<Row>) {
    for row in block.data.windows(32).step_by(8) {
        let tag = read_u64(&row[24..]);
        let (scope, kind) = (tag as u32, (tag >> 32) as u32);
        let kind = match (kind, scope) {
            (0, SCOPE_FAST | SCOPE_DYNAMIC) | (1, SCOPE_SYNCED) => Kind::Bool,
            (2, _) => Kind::Int,
            (3, _) => Kind::String,
            (4, _) => Kind::Log,
            _ => continue,
        };
        if matches!(scope, SCOPE_FAST | SCOPE_DYNAMIC | SCOPE_SYNCED) {
            out.push(Row {
                name: read_u64(row),
                cell: read_u64(&row[16..]),
                kind: Some(kind),
                scope,
            });
        }
    }
}

/// mov rdi,[registry]; lea|mov rsi,name; lea rdx,cell; mov ecx,scope;
/// mov r8d,kind; jmp register
fn thunk_rows(image: &Image, block: &Block, out: &mut Vec<Row>) {
    for (i, w) in block.data.windows(33).enumerate() {
        if w[..3] != [0x48, 0x8b, 0x3d]
            || w[7] != 0x48
            || w[9] != 0x35
            || w[14..17] != [0x48, 0x8d, 0x15]
            || w[21] != 0xb9
            || w[26..28] != [0x41, 0xb8]
            || w[32] != 0xe9
        {
            continue;
        }
        let at = block.start + i as u64;
        let relative = |next: u64, bytes: &[u8]| {
            (at + next).wrapping_add_signed(i64::from(read_u32(bytes) as i32))
        };
        let operand = relative(14, &w[10..]);
        let name = match w[8] {
            0x8d => Some(operand),
            0x8b => image.u64(operand),
            _ => None,
        };
        let Some(name) = name else { continue };
        out.push(Row {
            name,
            cell: relative(21, &w[17..]),
            kind: match read_u32(&w[28..]) {
                1 => Some(Kind::Log),
                2 => Some(Kind::String),
                3 => Some(Kind::Int),
                4 => Some(Kind::Bool),
                _ => None,
            },
            scope: read_u32(&w[22..]),
        });
    }
}

fn decode(image: &Image) -> Registry {
    let mut rows = Vec::new();
    for block in image.blocks.iter().filter(|b| b.code) {
        thunk_rows(image, block, &mut rows);
    }
    if rows.len() < MIN_FLAGS {
        rows.clear();
        // Sober write-protects the part that holds the table.
        for block in image.blocks.iter().filter(|b| !b.code) {
            table_rows(block, &mut rows);
        }
    }
    let mut registry = Registry {
        base: image.blocks.first().map_or(0, |b| b.start),
        build: build_id(image),
        ..Default::default()
    };
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(kind) = row.kind else { continue };
        let Some(entry) = entry(image, &row, kind) else {
            continue;
        };
        if seen.insert((entry.name.clone(), entry.addr)) {
            registry.push(entry);
        }
    }
    registry
}

fn entry(image: &Image, row: &Row, kind: Kind) -> Option<Entry> {
    let name = image.name(row.name)?;
    let (block, _) = image.at(row.cell)?;
    if !block.writable || block.code {
        return None;
    }
    let cell = image.bytes(row.cell, kind.cell_size())?;
    // Synced booleans and strings carry no name of their own.
    let named = kind != Kind::String && row.scope != SCOPE_SYNCED;
    if named {
        let own = read_u64(&cell[8..]);
        let len_ok = kind == Kind::Log || read_u64(&cell[16..]) == name.len() as u64;
        if !len_ok || image.name(own) != Some(name) {
            return None;
        }
    } else if kind == Kind::String && !plausible_string(cell) || kind == Kind::Bool && cell[0] > 1 {
        return None;
    }
    let scope = match row.scope {
        SCOPE_FAST => "",
        SCOPE_DYNAMIC => "D",
        SCOPE_SYNCED => "S",
        _ => return None,
    };
    Some(Entry {
        name: format!("{scope}{}{name}", kind.prefix()),
        kind,
        addr: row.cell,
        name_ptr: named.then(|| read_u64(&cell[8..])),
    })
}

/// A libc++ string: short ones hold size*2 in byte 0, long ones an odd
/// capacity, the size and a pointer.
fn plausible_string(cell: &[u8]) -> bool {
    if cell[0] & 1 == 0 {
        return usize::from(cell[0] >> 1) <= Kind::String.max_text();
    }
    let (cap, size, ptr) = (read_u64(cell), read_u64(&cell[8..]), read_u64(&cell[16..]));
    size < cap && cap < 1 << 30 && ptr > 0xffff
}

/// A Microsoft string: 16 bytes of text or a pointer, the size, the capacity.
/// A capacity of 15 means the text is inside.
pub(crate) fn plausible_msvc(cell: &[u8]) -> bool {
    let (ptr, size, cap) = (read_u64(cell), read_u64(&cell[16..]), read_u64(&cell[24..]));
    size <= cap && cap < 1 << 30 && (cap == 15 || cap > 15 && ptr > 0xffff)
}

/// The text of a Microsoft string, if it has at most `max` bytes.
pub(crate) fn msvc_string(
    cell: &[u8],
    max: u64,
    read: &dyn Fn(u64, &mut [u8]) -> bool,
) -> Option<Vec<u8>> {
    let size = read_u64(&cell[16..]);
    if !plausible_msvc(cell) || size > max {
        return None;
    }
    if read_u64(&cell[24..]) == 15 {
        return Some(cell[..size as usize].to_vec());
    }
    let mut text = vec![0; size as usize];
    read(read_u64(cell), &mut text).then_some(text)
}

fn build_id(image: &Image) -> String {
    // ELF note header: name size 4, id size 20, type 3, "GNU".
    const NOTE: &[u8] = b"\x04\0\0\0\x14\0\0\0\x03\0\0\0GNU\0";
    for block in &image.blocks {
        let head = &block.data[..block.data.len().min(4096)];
        if !head.starts_with(b"\x7fELF") {
            continue;
        }
        if let Some(i) = head.windows(NOTE.len()).position(|w| w == NOTE)
            && let Some(id) = head.get(i + 16..i + 36)
        {
            return ramona::value::encode_hex(id);
        }
    }
    "unknown".into()
}

impl Registry {
    pub(crate) fn new(base: u64, build: String, entries: Vec<Entry>) -> Registry {
        let mut registry = Registry {
            base,
            build,
            ..Default::default()
        };
        for entry in entries {
            registry.push(entry);
        }
        registry
    }

    fn push(&mut self, entry: Entry) {
        self.index
            .entry(bare(&entry.name).to_string())
            .or_default()
            .push(self.entries.len());
        self.entries.push(entry);
    }

    /// The cells a user's flag name means: exact matches, else every flag of
    /// that bare name and type, because Roblox moves flags between prefixes.
    pub fn find(&self, name: &str, kind: Type) -> Vec<&Entry> {
        let all: Vec<&Entry> = self
            .index
            .get(bare(name))
            .into_iter()
            .flatten()
            .map(|i| &self.entries[*i])
            .collect();
        let exact: Vec<&Entry> = all.iter().copied().filter(|e| e.name == name).collect();
        if !exact.is_empty() {
            return exact;
        }
        let same_family = |e: &&Entry| {
            e.kind.value_type() == kind
                && split_name(name)
                    .is_none_or(|(p, ..)| p.ends_with("Log") == (e.kind == Kind::Log))
        };
        all.into_iter().filter(same_family).collect()
    }
}

/// Raw bytes of a cell, kept to put a flag back exactly.
pub type Raw = Vec<u8>;

/// Reads a cell after checking that it still belongs to the flag.
pub fn read_raw(process: &Process, entry: &Entry) -> Result<Raw, String> {
    let len = match entry.name_ptr {
        Some(_) => entry.kind.cell_size(),
        None => entry.kind.value_len(),
    };
    let mut cell = vec![0u8; len];
    process.read(entry.addr, &mut cell)?;
    let ok = match entry.name_ptr {
        Some(ptr) => read_u64(&cell[8..]) == ptr,
        None => match entry.kind {
            Kind::String => plausible_string(&cell),
            Kind::MsvcString => plausible_msvc(&cell),
            _ => true,
        },
    };
    if !ok {
        return Err(format!("{} is no longer at its address", entry.name));
    }
    Ok(cell)
}

pub fn decode_value(process: &Process, kind: Kind, cell: &[u8]) -> Option<String> {
    Some(match kind {
        Kind::Bool => (cell[0] != 0).to_string(),
        Kind::Int => (read_u32(cell) as i32).to_string(),
        // The level is the low byte; the next one selects the channel.
        Kind::Log => cell[0].to_string(),
        Kind::Float => f32::from_bits(read_u32(cell)).to_string(),
        Kind::MsvcString => {
            let read = |addr, buf: &mut [u8]| process.read(addr, buf).is_ok();
            String::from_utf8_lossy(&msvc_string(cell, 1 << 16, &read)?).into_owned()
        }
        Kind::String if cell[0] & 1 == 0 => {
            String::from_utf8_lossy(cell.get(1..1 + usize::from(cell[0] >> 1))?).into_owned()
        }
        Kind::String => {
            let size = read_u64(&cell[8..]);
            if size > 1 << 16 {
                return None;
            }
            let mut text = vec![0u8; size as usize];
            process.read(read_u64(&cell[16..]), &mut text).ok()?;
            String::from_utf8_lossy(&text).into_owned()
        }
    })
}

pub fn read_value(process: &Process, entry: &Entry) -> Result<String, String> {
    let cell = read_raw(process, entry)?;
    decode_value(process, entry.kind, &cell).ok_or_else(|| format!("{}: unreadable", entry.name))
}

/// The bytes to write for a value, or None if it only fits the flag file.
pub fn encode_value(kind: Kind, value: &str) -> Result<Option<Raw>, String> {
    let v = value.trim();
    Ok(Some(match kind {
        Kind::Bool => {
            vec![parse_bool(v).ok_or_else(|| format!("\"{value}\" is not a bool"))? as u8]
        }
        Kind::Int => v
            .parse::<i32>()
            .map_err(|_| format!("\"{value}\" is not a whole number"))?
            .to_le_bytes()
            .into(),
        Kind::Log => vec![
            v.parse::<u8>()
                .map_err(|_| format!("\"{value}\" is not a log level (0-255)"))?,
        ],
        Kind::Float => v
            .parse::<f32>()
            .map_err(|_| format!("\"{value}\" is not a number"))?
            .to_le_bytes()
            .into(),
        Kind::String | Kind::MsvcString if value.len() > kind.max_text() => return Ok(None),
        Kind::MsvcString => {
            let mut cell = vec![0u8; 32];
            cell[..value.len()].copy_from_slice(value.as_bytes());
            cell[16] = value.len() as u8;
            cell[24] = 15;
            cell
        }
        Kind::String => {
            // The whole object, so a string that was long becomes inline. The
            // old buffer stays allocated, which lets a revert restore it.
            let mut cell = vec![0u8; 24];
            cell[0] = (value.len() as u8) << 1;
            cell[1..=value.len()].copy_from_slice(value.as_bytes());
            cell
        }
    }))
}

/// Writes a flag and reads it back. Ok(false): too long for live memory.
pub fn write_value(process: &Process, entry: &Entry, value: &str) -> Result<bool, String> {
    read_raw(process, entry)?;
    let Some(bytes) = encode_value(entry.kind, value)? else {
        return Ok(false);
    };
    write_checked(process, entry, &bytes)?;
    Ok(true)
}

/// Puts back bytes taken with `read_raw`.
pub fn restore(process: &Process, entry: &Entry, raw: &Raw) -> Result<(), String> {
    read_raw(process, entry)?;
    write_checked(process, entry, &raw[..entry.kind.value_len()])
}

fn write_checked(process: &Process, entry: &Entry, bytes: &[u8]) -> Result<(), String> {
    process.write(entry.addr, bytes)?;
    let mut back = vec![0u8; bytes.len()];
    process.read(entry.addr, &mut back)?;
    if back == bytes {
        Ok(())
    } else {
        Err(format!(
            "{}: the client changed it back at once",
            entry.name
        ))
    }
}

/// The dump formats the original tool exports.
pub fn export(registry: &Registry, format: &str) -> String {
    let rows = registry
        .entries
        .iter()
        .map(|e| (&e.name, e.addr.wrapping_sub(registry.base), e.kind));
    match format {
        "json" => {
            let flags: serde_json::Map<String, serde_json::Value> = rows
                .map(|(n, o, k)| {
                    let v = serde_json::json!({"offset": o, "type": k.value_type().name()});
                    (n.clone(), v)
                })
                .collect();
            serde_json::to_string_pretty(
                &serde_json::json!({"build": registry.build, "FFlagOffsets": flags}),
            )
            .unwrap_or_default()
        }
        "hpp" => {
            let mut out = format!(
                "#pragma once\n#include <cstdint>\n#include <string>\n\n// {} flags, offsets \
                 from the start of the client\nnamespace FFlagOffsets {{\n    inline \
                 std::string ClientVersion = \"{}\";\n\n    namespace FFlags {{\n",
                registry.entries.len(),
                registry.build
            );
            for (n, o, _) in rows {
                out += &format!("        inline constexpr uintptr_t {n} = {o:#x};\n");
            }
            out + "    }\n}\n"
        }
        _ => rows.map(|(n, o, _)| format!("{n} = {o:#x}\n")).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x10000;

    /// Code block at BASE, writable block at BASE + 0x1000.
    struct Fake {
        code: Vec<u8>,
        data: Vec<u8>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                code: b"\x7fELF\x04\0\0\0\x14\0\0\0\x03\0\0\0GNU\0abcdefghijklmnopqrst\0".to_vec(),
                data: Vec::new(),
            }
        }
        fn text(&mut self, s: &str) -> u64 {
            let at = BASE + self.code.len() as u64;
            self.code.extend(s.bytes().chain([0]));
            at
        }
        fn words(&mut self, words: &[u64]) -> u64 {
            let at = BASE + 0x1000 + self.data.len() as u64;
            self.data.extend(words.iter().flat_map(|w| w.to_le_bytes()));
            at
        }
        fn image(mut self) -> Image {
            self.code.resize(0x1000, 0xcc);
            let block = |start, writable, code, data| Block {
                start,
                writable,
                code,
                data,
            };
            Image {
                blocks: vec![
                    block(BASE, false, true, self.code),
                    block(BASE + 0x1000, true, false, self.data),
                ],
            }
        }
    }

    #[test]
    fn decodes_table_rows() {
        let mut f = Fake::new();
        let (a, b, s) = (f.text("AlphaOne"), f.text("Beta"), f.text("Gamma"));
        let cell_a = f.words(&[1, a, 8]);
        let cell_b = f.words(&[60, b, 4]);
        let cell_s = f.words(&[0x69_4804, 0, 0]);
        let cell_log = f.words(&[0x306, b, 0]);
        let table = f.data.len();
        f.words(&[a, 8, cell_a, 1]);
        f.words(&[b, 4, cell_b, 2 << 32 | 2]);
        f.words(&[s, 5, cell_s, 3 << 32 | 1]);
        f.words(&[b, 4, cell_log, 4 << 32 | 1]);
        // Its cell names another flag, so this row must go.
        f.words(&[s, 5, cell_a, 1]);
        let mut image = f.image();
        // Write-protected, as in Sober.
        let data = image.blocks[1].data.split_off(table);
        image.blocks.push(Block {
            start: BASE + 0x1000 + table as u64,
            writable: false,
            code: false,
            data,
        });
        let r = decode(&image);
        let names: Vec<_> = r.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            ["FFlagAlphaOne", "DFIntBeta", "FStringGamma", "FLogBeta"]
        );
        assert_eq!(r.entries[1].addr, cell_b);
        assert_eq!(r.build, ramona::value::encode_hex(b"abcdefghijklmnopqrst"));

        assert_eq!(r.find("DFIntBeta", Type::Int).len(), 1);
        // A flag that moved from F to DF is still found; a log is no int.
        assert_eq!(r.find("FIntBeta", Type::Int)[0].name, "DFIntBeta");
        assert_eq!(r.find("DFLogBeta", Type::Int)[0].name, "FLogBeta");
        assert!(r.find("FFlagBeta", Type::Bool).is_empty());
    }

    #[test]
    fn decodes_registration_functions() {
        let mut f = Fake::new();
        let name = f.text("AlphaOne");
        let cell = f.words(&[1, name, 8]);
        let start = BASE + f.code.len() as u64;
        let rel = |next: u64, to: u64| (to.wrapping_sub(start + next) as u32).to_le_bytes();
        let mut code = vec![0x48, 0x8b, 0x3d, 0, 0, 0, 0, 0x48, 0x8d, 0x35];
        code.extend(rel(14, name));
        code.extend([0x48, 0x8d, 0x15]);
        code.extend(rel(21, cell));
        code.extend([0xb9, 2, 0, 0, 0, 0x41, 0xb8, 4, 0, 0, 0, 0xe9]);
        f.code.extend(code);
        let image = f.image();
        let mut rows = Vec::new();
        thunk_rows(&image, &image.blocks[0], &mut rows);
        assert_eq!(rows.len(), 1);
        let e = entry(&image, &rows[0], rows[0].kind.unwrap()).unwrap();
        assert_eq!((e.name.as_str(), e.addr), ("DFFlagAlphaOne", cell));
    }

    #[test]
    fn value_bytes() {
        assert_eq!(encode_value(Kind::Bool, "True").unwrap(), Some(vec![1]));
        assert_eq!(
            encode_value(Kind::Int, "-2").unwrap(),
            Some(vec![254, 255, 255, 255])
        );
        assert!(encode_value(Kind::Int, "x").is_err());
        assert!(encode_value(Kind::Log, "300").is_err());
        let max = "x".repeat(Kind::String.max_text());
        let cell = encode_value(Kind::String, &max).unwrap().unwrap();
        assert!(plausible_string(&cell));
        assert_eq!((cell[0], cell[23]), (44, 0));
        assert_eq!(encode_value(Kind::String, &(max + "x")).unwrap(), None);

        let max = "x".repeat(Kind::MsvcString.max_text());
        let cell = encode_value(Kind::MsvcString, &max).unwrap().unwrap();
        let text = msvc_string(&cell, 100, &|_, _| false).unwrap();
        assert_eq!((cell.len(), cell[15], text), (32, 0, max.clone().into()));
        assert_eq!(encode_value(Kind::MsvcString, &(max + "x")).unwrap(), None);
        // Long text sits behind a pointer.
        let cell: Vec<u8> = [0x20000u64, 0, 20, 31].map(u64::to_le_bytes).concat();
        let read = |addr: u64, buf: &mut [u8]| {
            buf.fill(b'y');
            addr == 0x20000
        };
        assert_eq!(msvc_string(&cell, 100, &read), Some(vec![b'y'; 20]));
        assert_eq!(msvc_string(&cell, 19, &read), None);
    }

    /// Read, write, restore through Ramona on this process's own memory.
    #[test]
    fn live_cells() {
        let process = Process::open(std::process::id()).unwrap();
        let name = b"AlphaOne\0";
        let ptr = name.as_ptr() as u64;
        let cell: Box<[u64; 3]> = Box::new([5, ptr, 8]);
        let cell = std::hint::black_box(cell);
        let mut e = Entry {
            name: "FIntAlphaOne".into(),
            kind: Kind::Int,
            addr: cell.as_ptr() as u64,
            name_ptr: Some(ptr),
        };
        let raw = read_raw(&process, &e).unwrap();
        assert!(write_value(&process, &e, "-7").unwrap());
        assert_eq!(read_value(&process, &e).unwrap(), "-7");
        restore(&process, &e, &raw).unwrap();
        assert_eq!(read_value(&process, &e).unwrap(), "5");
        // Wrong owner: refuse to write.
        e.name_ptr = Some(ptr + 1);
        assert!(write_value(&process, &e, "1").is_err());
        assert_eq!(std::hint::black_box(cell)[0], 5);
    }
}
