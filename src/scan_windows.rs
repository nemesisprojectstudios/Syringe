//! Finds the FastFlag registry inside a running Windows Roblox client.
//!
//! The Windows client keeps its flags in one hash map, by bare name. Its nodes
//! form a ring: `{ next, previous, name, …, descriptor }`, and a descriptor
//! points at the value inside the program image. Where a node keeps its
//! descriptor, and a descriptor its value and type, differs by build. Flags
//! whose name and value are known give these places away.
//!
//! The method comes from Roblox-FFlag-Dumper by way of the original FastFlag
//! Manager. Nothing here is tied to Windows, so the tests run everywhere.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use ramona::platform::{MemRegion, Process};

use crate::flags::{BUNDLED_NAMES, Type, split_name};
use crate::runtimes::windows_client_regions;
use crate::scan::{
    Entry, Kind, MIN_FLAGS, Registry, msvc_string, plausible_msvc, read_u32, read_u64,
};

/// The map opens with its load factor, 1.0f, and four zero bytes.
const MAP_MARKER: u64 = 0x3f80_0000;
const NODE_NAME: usize = 0x10;
const NODE_HEAD: usize = NODE_NAME + 32;
const NODE_SIZE: usize = 0x108;
const DESCRIPTOR_SIZE: usize = 0x308;
/// More nodes than this means a broken ring.
const MAX_NODES: usize = 1 << 18;
const MAX_NAME: u64 = 200;
const PAGE: usize = 0x1000;
/// Pages kept while searching: 64 MB.
const MAX_PAGES: usize = 1 << 14;

/// Limits that Roblox rarely changes, as the original tool uses them.
const KNOWN_VALUES: [(&str, i32); 8] = [
    ("BatchThumbnailMinWaitMs", 15),
    ("VideoCaptureMaxLongSide", 9_999_999),
    ("MaxClients", 1023),
    ("SendGameServerDataMaxLen", 8092),
    ("MaxPlayers", 700),
    ("MaxParallelSchemaVersions", 100),
    ("LuaAppChatMaxMessageLength", 200),
    ("CacheMinTTLSeconds", 300),
];

type Read<'a> = &'a dyn Fn(u64, &mut [u8]) -> bool;

struct Memory<'a> {
    read: Read<'a>,
    /// Readable ranges, sorted, neighbours joined.
    spans: Vec<(u64, u64)>,
    /// Whether the ranges include the heap. Windows does not list it to a
    /// handle without the right to query.
    heap_listed: bool,
}

impl Memory<'_> {
    /// Bytes from `addr` to the end of its range.
    fn left(&self, addr: u64) -> Option<u64> {
        let i = self.spans.partition_point(|s| s.0 <= addr);
        let (_, end) = self.spans.get(i.checked_sub(1)?)?;
        end.checked_sub(addr).filter(|n| *n > 0)
    }

    /// Whether `addr` can point at `len` bytes of data.
    fn may_hold(&self, addr: u64, len: u64) -> bool {
        match self.left(addr) {
            Some(n) => n >= len,
            None => !self.heap_listed && addr % 8 == 0 && (0x10000..1 << 47).contains(&addr),
        }
    }

    /// Up to `max` bytes. Outside the known ranges it may stop at a page end.
    fn bytes(&self, addr: u64, max: usize) -> Option<Vec<u8>> {
        let read = |len: usize| {
            let mut data = vec![0; len];
            (self.read)(addr, &mut data).then_some(data)
        };
        match self.left(addr) {
            Some(n) => read(max.min(n as usize)),
            None => read(max).or_else(|| read(max.min(PAGE - addr as usize % PAGE))),
        }
    }

    fn u64(&self, addr: u64) -> Option<u64> {
        let mut raw = [0; 8];
        (self.read)(addr, &mut raw).then(|| read_u64(&raw))
    }
}

struct Node {
    name: String,
    data: Vec<u8>,
}

struct Found {
    name: String,
    value: u64,
    descriptor: Vec<u8>,
}

/// Reads the client and lists its flags. `progress` gets 0.0..=1.0.
pub fn scan(process: &Process, progress: &mut dyn FnMut(f32)) -> Result<Registry, String> {
    let regions = process.regions()?;
    let image = windows_client_regions(&regions);
    let Some(first) = image.first() else {
        return Err("Windows does not list the client's modules (it may still be loading)".into());
    };
    let build = first.name.rsplit(['\\', '/']).nth(1).unwrap_or("unknown");
    let read = |addr, buf: &mut [u8]| process.read(addr, buf).is_ok();
    let entries = find(&read, &regions, &image, progress);
    progress(1.0);
    if entries.len() < MIN_FLAGS {
        return Err(format!(
            "found only {} flags: the client is still loading, or this build stores them \
             in a way Syringe does not know",
            entries.len()
        ));
    }
    Ok(Registry::new(first.start, build.to_string(), entries))
}

fn find(
    read: Read,
    regions: &[MemRegion],
    image: &[MemRegion],
    progress: &mut dyn FnMut(f32),
) -> Vec<Entry> {
    let mut spans: Vec<(u64, u64)> = Vec::new();
    for r in regions.iter().filter(|r| r.perms.starts_with('r')) {
        match spans.last_mut() {
            Some(last) if last.1 == r.start => last.1 = r.end,
            _ => spans.push((r.start, r.end)),
        }
    }
    // Nodes, names and descriptors lie close together, and one call into the
    // client costs more than a page: each page is read once.
    let pages: RefCell<HashMap<u64, Option<Vec<u8>>>> = RefCell::default();
    let read = |addr: u64, buf: &mut [u8]| {
        let mut pages = pages.borrow_mut();
        let mut done = 0;
        while done < buf.len() {
            let at = addr + done as u64;
            let (page, from) = (at - at % PAGE as u64, at as usize % PAGE);
            let len = (PAGE - from).min(buf.len() - done);
            if pages.len() == MAX_PAGES {
                pages.clear();
            }
            let bytes = pages.entry(page).or_insert_with(|| {
                let mut bytes = vec![0; PAGE];
                read(page, &mut bytes).then_some(bytes)
            });
            let Some(bytes) = bytes else {
                // Only a part of the page may be there.
                return read(addr, buf);
            };
            buf[done..done + len].copy_from_slice(&bytes[from..from + len]);
            done += len;
        }
        true
    };
    let memory = Memory {
        read: &read,
        spans,
        heap_listed: regions.iter().any(|r| r.name.is_empty()),
    };
    let writable: Vec<(u64, u64)> = image
        .iter()
        .filter(|r| r.perms.starts_with("rw"))
        .map(|r| (r.start, r.end))
        .collect();
    let mut seen = HashSet::new();
    // By page: a protected one must not hide the rest of its section.
    let pages: Vec<(u64, u64)> = writable
        .iter()
        .flat_map(|(start, end)| {
            let page = |at: u64| (at, *end.min(&(at + PAGE as u64)));
            (*start..*end).step_by(PAGE).map(page)
        })
        .collect();
    for (i, (start, end)) in pages.iter().enumerate() {
        progress(0.8 * i as f32 / pages.len() as f32);
        let Some(data) = memory.bytes(*start, (end - start) as usize) else {
            continue;
        };
        for word in data.as_chunks::<8>().0 {
            let map = read_u64(word);
            if !memory.may_hold(map, 16) || !seen.insert(map) {
                continue;
            }
            if memory.u64(map) != Some(MAP_MARKER) {
                continue;
            }
            let Some(nodes) = memory.u64(map + 8).and_then(|head| walk(&memory, head)) else {
                continue;
            };
            for (descriptor, value) in layouts(&memory, &nodes, &writable) {
                let found = collect(&memory, &nodes, descriptor, value, &writable);
                let entries = entries(&memory, &found);
                if entries.len() >= MIN_FLAGS {
                    return entries;
                }
            }
        }
    }
    Vec::new()
}

/// Every node of the ring, or None if it is not one with flag-like names.
fn walk(memory: &Memory, head: u64) -> Option<Vec<Node>> {
    let mut nodes = Vec::new();
    let (mut previous, mut at) = (head, memory.u64(head)?);
    while at != head {
        let data = memory.bytes(at, NODE_SIZE)?;
        if data.len() < NODE_HEAD || read_u64(&data[8..]) != previous || nodes.len() == MAX_NODES {
            return None;
        }
        let name = msvc_string(&data[NODE_NAME..NODE_HEAD], MAX_NAME, memory.read)
            .and_then(|raw| String::from_utf8(raw).ok())
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
        // Most maps in the program are not the flags; their first name tells.
        if name.is_none() && nodes.is_empty() {
            return None;
        }
        previous = at;
        at = read_u64(&data);
        nodes.push(Node {
            name: name.unwrap_or_default(),
            data,
        });
    }
    let closed = memory.u64(head + 8) == Some(previous);
    (closed && nodes.len() >= MIN_FLAGS).then_some(nodes)
}

fn inside(ranges: &[(u64, u64)], addr: u64) -> bool {
    ranges.iter().any(|(s, e)| (*s..*e).contains(&addr))
}

/// Where nodes keep the descriptor and descriptors the value, likeliest first.
fn layouts(memory: &Memory, nodes: &[Node], writable: &[(u64, u64)]) -> Vec<(usize, usize)> {
    let mut votes: HashMap<(usize, usize), u32> = HashMap::new();
    for node in nodes {
        let Some((_, expected)) = KNOWN_VALUES.iter().find(|(n, _)| *n == node.name) else {
            continue;
        };
        for at in (NODE_HEAD..node.data.len() - 7).step_by(8) {
            let Some(d) = descriptor(memory, node, at) else {
                continue;
            };
            for (i, word) in d.as_chunks::<8>().0.iter().enumerate() {
                let value = read_u64(word);
                let mut raw = [0; 4];
                if inside(writable, value)
                    && (memory.read)(value, &mut raw)
                    && read_u32(&raw) as i32 == *expected
                {
                    *votes.entry((at, i * 8)).or_default() += 1;
                }
            }
        }
    }
    let mut out: Vec<_> = votes.into_iter().collect();
    out.sort_by_key(|((at, value), n)| (std::cmp::Reverse(*n), *value, *at));
    out.into_iter().map(|(layout, _)| layout).collect()
}

fn descriptor(memory: &Memory, node: &Node, at: usize) -> Option<Vec<u8>> {
    let addr = read_u64(node.data.get(at..at + 8)?);
    memory
        .may_hold(addr, 1)
        .then(|| memory.bytes(addr, DESCRIPTOR_SIZE))?
}

fn collect(
    memory: &Memory,
    nodes: &[Node],
    at: usize,
    value: usize,
    writable: &[(u64, u64)],
) -> Vec<Found> {
    let mut taken = HashSet::new();
    nodes
        .iter()
        .filter(|n| !n.name.is_empty())
        .filter_map(|n| {
            let descriptor = descriptor(memory, n, at)?;
            let value = read_u64(descriptor.get(value..value + 8)?);
            // Two flags never share a value: then the layout is wrong.
            (inside(writable, value) && taken.insert(value)).then(|| Found {
                name: n.name.clone(),
                value,
                descriptor,
            })
        })
        .collect()
}

/// Kind and prefix from the packed `kind << 32 | scope` of a descriptor.
fn tag(found: &Found, at: usize) -> Option<(Kind, &'static str)> {
    let tag = read_u64(found.descriptor.get(at..at + 8)?);
    let kind = match tag >> 32 {
        1 => Kind::Log,
        2 => Kind::MsvcString,
        3 => Kind::Int,
        4 => Kind::Bool,
        5 => Kind::Float,
        _ => return None,
    };
    let scope = match tag as u32 {
        1 => "",
        2 => "D",
        4 => "S",
        _ => return None,
    };
    Some((kind, scope))
}

fn kind_of(value: Type) -> Kind {
    match value {
        Type::Bool => Kind::Bool,
        Type::Int => Kind::Int,
        Type::Float => Kind::Float,
        Type::String => Kind::MsvcString,
    }
}

/// Nineteen of twenty; a few flags may have changed since the list was made.
fn most(part: usize, all: usize) -> bool {
    part > 0 && part * 20 >= all * 19
}

/// Gives each flag its type and full name, and drops those whose value does
/// not look like that type.
fn entries(memory: &Memory, found: &[Found]) -> Vec<Entry> {
    let mut known: HashMap<&str, (&str, Type)> = HashMap::new();
    for full in BUNDLED_NAMES.lines() {
        if let Some((_, kind, bare)) = split_name(full) {
            known.entry(bare).or_insert((full, kind));
        }
    }
    let tag_at = (0x80..0xc8).step_by(8).find(|at| {
        let tags = found.iter().filter_map(|f| Some((f, tag(f, *at)?.0)));
        let (mut read, mut listed, mut agree) = (0, 0, 0);
        for (f, kind) in tags {
            read += 1;
            if let Some((_, t)) = known.get(f.name.as_str()) {
                listed += 1;
                agree += usize::from(*t == kind.value_type());
            }
        }
        most(read, found.len()) && most(agree, listed)
    });
    // Without the tag: descriptors of one type share a class, and the known
    // flags among them name its type. Prefixes then come from the list only.
    let mut classes: HashMap<u64, HashMap<Type, usize>> = HashMap::new();
    if tag_at.is_none() {
        for f in found {
            if let Some((_, t)) = known.get(f.name.as_str()) {
                let class = classes.entry(read_u64(&f.descriptor)).or_default();
                *class.entry(*t).or_default() += 1;
            }
        }
    }
    let class_type = |f: &Found| {
        let votes = classes.get(&read_u64(&f.descriptor))?;
        let (t, n) = votes.iter().max_by_key(|(_, n)| **n)?;
        (*n >= 2 && n * 5 >= votes.values().sum::<usize>() * 4).then_some(*t)
    };
    found
        .iter()
        .filter_map(|f| {
            let (kind, scope) = match tag_at {
                Some(at) => tag(f, at)?,
                None => (kind_of(class_type(f)?), ""),
            };
            let listed = known
                .get(f.name.as_str())
                .filter(|(_, t)| tag_at.is_none() && *t == kind.value_type());
            let name = match listed {
                Some((full, _)) => (*full).to_string(),
                None => format!("{scope}{}{}", kind.prefix(), f.name),
            };
            let mut cell = vec![0; kind.value_len()];
            let sane = (memory.read)(f.value, &mut cell)
                && match kind {
                    Kind::Bool => cell[0] <= 1,
                    Kind::MsvcString => plausible_msvc(&cell),
                    _ => true,
                };
            sane.then(|| Entry::unnamed(name, kind, f.value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: u64 = 0x1_4000_0000;
    const HEAP: u64 = 0x2_0000_0000;

    struct Fake {
        data: Vec<u8>,
        heap: Vec<u8>,
    }

    impl Fake {
        fn put(bytes: &mut Vec<u8>, base: u64, words: &[u64]) -> u64 {
            let at = base + bytes.len() as u64;
            bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
            at
        }

        fn string(heap: &mut Vec<u8>, s: &str) -> [u64; 4] {
            if s.len() < 16 {
                let mut raw = [0u8; 16];
                raw[..s.len()].copy_from_slice(s.as_bytes());
                return [read_u64(&raw), read_u64(&raw[8..]), s.len() as u64, 15];
            }
            let at = HEAP + heap.len() as u64;
            heap.extend(s.bytes());
            heap.resize(heap.len().next_multiple_of(8) + 8, 0);
            [at, 0, s.len() as u64, s.len() as u64]
        }

        /// A client with the given flags; types come from their full names.
        fn new(names: &[&str], tagged: bool) -> Fake {
            let (mut data, mut heap) = (vec![0; 64], vec![0; 64]);
            let head = Fake::put(&mut heap, HEAP, &[0, 0]);
            let mut nodes = Vec::new();
            for full in names {
                let (prefix, t, bare) = split_name(full).unwrap();
                let (kind, value) = match t {
                    Type::Bool => (4, [1, 0, 0, 0]),
                    Type::Float => (5, [u64::from(1.5f32.to_bits()), 0, 0, 0]),
                    Type::String => (2, Fake::string(&mut heap, "text")),
                    Type::Int => {
                        let v = KNOWN_VALUES.iter().find(|(n, _)| *n == bare);
                        (3, [v.map_or(7, |(_, v)| *v as u64), 0, 0, 0])
                    }
                };
                let value = Fake::put(&mut data, DATA, &value);
                let mut descriptor = [0u64; 0x20];
                descriptor[0] = DATA + 0x10 * kind;
                descriptor[5] = value;
                if tagged {
                    let scope = if prefix.starts_with('D') { 2 } else { 1 };
                    descriptor[0xb0 / 8] = kind << 32 | scope;
                }
                let descriptor = Fake::put(&mut heap, HEAP, &descriptor);
                let name = Fake::string(&mut heap, bare);
                let mut node = [0u64; 0x21];
                node[2..6].copy_from_slice(&name);
                node[10] = descriptor;
                nodes.push(Fake::put(&mut heap, HEAP, &node));
            }
            let ring: Vec<u64> = [&[head], &nodes[..]].concat();
            for (i, at) in ring.iter().enumerate() {
                let next = ring[(i + 1) % ring.len()];
                let previous = ring[(i + ring.len() - 1) % ring.len()];
                let at = (at - HEAP) as usize;
                heap[at..at + 8].copy_from_slice(&next.to_le_bytes());
                heap[at + 8..at + 16].copy_from_slice(&previous.to_le_bytes());
            }
            let map = Fake::put(&mut heap, HEAP, &[MAP_MARKER, head]);
            Fake::put(&mut data, DATA, &[map]);
            Fake { data, heap }
        }

        fn entries(&self) -> Vec<Entry> {
            self.entries_from(2)
        }

        /// With only the first `listed` regions known.
        fn entries_from(&self, listed: usize) -> Vec<Entry> {
            let read = |addr: u64, buf: &mut [u8]| {
                [(DATA, &self.data), (HEAP, &self.heap)]
                    .iter()
                    .any(|(base, bytes)| {
                        let source = addr
                            .checked_sub(*base)
                            .and_then(|o| bytes.get(o as usize..)?.get(..buf.len()));
                        source.map(|s| buf.copy_from_slice(s)).is_some()
                    })
            };
            let region = |start, len: usize, name: &str| MemRegion {
                start,
                end: start + len as u64,
                perms: "rw-".into(),
                name: name.into(),
            };
            let regions = [
                region(DATA, self.data.len(), "C:\\v\\RobloxPlayerBeta.exe"),
                region(HEAP, self.heap.len(), ""),
            ];
            find(&read, &regions[..listed], &regions[..1], &mut |_| {})
        }
    }

    fn names() -> Vec<&'static str> {
        let mut bare = HashSet::new();
        let listed = BUNDLED_NAMES
            .lines()
            .filter(|n| !n.starts_with('S') && split_name(n).is_some_and(|(.., b)| bare.insert(b)))
            .step_by(9);
        ["DFIntMaxPlayers", "FIntMaxClients", "DFFloatNotListed"]
            .into_iter()
            .chain(
                listed.filter(|n| !["MaxPlayers", "MaxClients"].contains(&crate::flags::bare(n))),
            )
            .collect()
    }

    #[test]
    fn reads_the_tagged_map() {
        let names = names();
        assert!(names.len() > MIN_FLAGS);
        let entries = Fake::new(&names, true).entries();
        assert_eq!(entries.len(), names.len());
        assert_eq!(entries[0].name, "DFIntMaxPlayers");
        assert_eq!(entries[2].name, "DFFloatNotListed");
        assert_eq!(entries[2].kind, Kind::Float);
        assert!(entries.iter().any(|e| e.kind == Kind::MsvcString));
    }

    #[test]
    fn works_without_a_list_of_the_heap() {
        let names = names();
        let mut fake = Fake::new(&names, true);
        fake.heap.resize(fake.heap.len().next_multiple_of(PAGE), 0);
        assert_eq!(fake.entries_from(1).len(), names.len());
    }

    #[test]
    fn falls_back_to_descriptor_classes() {
        let names = names();
        let entries = Fake::new(&names, false).entries();
        // Nothing listed shares the class of the only float, so it goes.
        let floats = names.iter().filter(|n| n.contains("Float")).count();
        assert!(entries.len() >= names.len() - floats);
        let expected = names.iter().find(|n| n.starts_with("DFFlag")).unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.name == *expected && e.kind == Kind::Bool)
        );
    }

    #[test]
    fn a_broken_ring_is_refused() {
        let mut fake = Fake::new(&names(), true);
        // The first node's back pointer.
        let head = 64;
        let first = (read_u64(&fake.heap[head..]) - HEAP) as usize;
        fake.heap[first + 8] ^= 8;
        assert!(fake.entries().is_empty());
    }
}
