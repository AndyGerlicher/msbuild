//! Experimental: fingerprints of everything an evaluation observed from the file system, so a host can cache the
//! parse result and later check whether it is still valid. See `msbuild-graph --fingerprint-out / --validate`.

use std::collections::{BTreeMap, HashMap};
use std::hash::{Hash, Hasher};
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::paths::{self, KIND_DIR, KIND_FILE, KIND_NONE};

#[cfg(windows)]
pub mod usn;

#[derive(Serialize, Deserialize, Clone)]
pub struct FileRead {
    pub path: String,
    pub mtime: u64,
    pub size: u64,
    pub hash: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Probe {
    pub path: String,
    pub kind: u8,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Listing {
    pub dir: String,
    pub mtime: u64,
    pub hash: u64,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Fingerprint {
    pub reads: Vec<FileRead>,
    /// Probes not already implied by a read or a listing.
    pub probes: Vec<Probe>,
    pub listings: Vec<Listing>,
}

/// Last-write time (100ns ticks), size and attributes via a single `GetFileAttributesExW` (no handle open).
#[cfg(windows)]
pub fn stat(path: &str) -> Option<(u64, u64, bool)> {
    #[repr(C)]
    #[derive(Default)]
    struct Data {
        attrs: u32,
        created: [u32; 2],
        accessed: [u32; 2],
        written: [u32; 2],
        size_high: u32,
        size_low: u32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesExW(name: *const u16, level: i32, info: *mut Data) -> i32;
    }
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let mut d = Data::default();
    // SAFETY: `wide` is NUL-terminated and `d` matches WIN32_FILE_ATTRIBUTE_DATA.
    if unsafe { GetFileAttributesExW(wide.as_ptr(), 0, &mut d) } == 0 {
        return None;
    }
    let mtime = (d.written[1] as u64) << 32 | d.written[0] as u64;
    let size = (d.size_high as u64) << 32 | d.size_low as u64;
    Some((mtime, size, d.attrs & 0x10 != 0))
}

#[cfg(not(windows))]
pub fn stat(path: &str) -> Option<(u64, u64, bool)> {
    let m = std::fs::metadata(path).ok()?;
    Some((mtime_of(&m), m.len(), m.is_dir()))
}

fn mtime_of(m: &std::fs::Metadata) -> u64 {
    m.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64 / 100 + if cfg!(windows) { 116_444_736_000_000_000 } else { 0 })
        .unwrap_or(0)
}

fn hash_bytes(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

fn hash_file(path: &str) -> u64 {
    std::fs::read(path).map(|b| hash_bytes(&b)).unwrap_or(0)
}

fn hash_listing(files: &[String], dirs: &[String]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    files.hash(&mut h);
    0u8.hash(&mut h);
    dirs.hash(&mut h);
    h.finish()
}

/// Same normalization as `glob::list_dir`: sorted case-insensitively, files and directories separately.
fn list(dir: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            match e.file_type() {
                Ok(t) if t.is_dir() => dirs.push(name),
                Ok(t) if t.is_file() => files.push(name),
                Ok(t) if t.is_symlink() => {
                    if paths::dir_exists(&e.path().to_string_lossy()) {
                        dirs.push(name)
                    } else {
                        files.push(name)
                    }
                }
                _ => {}
            }
        }
    }
    files.sort_by_key(|s| crate::ci::lower(s));
    dirs.sort_by_key(|s| crate::ci::lower(s));
    (files, dirs)
}

/// Snapshot of the accesses recorded since the last graph construction, with current stamps and content hashes.
pub fn capture() -> Fingerprint {
    let acc = paths::fs_accesses();
    let reads: Vec<FileRead> = acc
        .reads
        .par_iter()
        .map(|p| {
            let (mtime, size, _) = stat(p).unwrap_or_default();
            FileRead { path: p.clone(), mtime, size, hash: hash_file(p) }
        })
        .collect();
    let listings: Vec<Listing> = acc
        .listings
        .par_iter()
        .map(|(d, l)| Listing { dir: d.clone(), mtime: stat(d).map(|s| s.0).unwrap_or(0), hash: hash_listing(&l.0, &l.1) })
        .collect();
    let covered: std::collections::HashSet<String> =
        reads.iter().map(|r| crate::ci::lower(&r.path)).chain(listings.iter().map(|l| l.dir.clone())).collect();
    let probes =
        acc.probes.into_iter().filter(|(p, _)| !covered.contains(&crate::ci::lower(p))).map(|(path, kind)| Probe { path, kind }).collect();
    Fingerprint { reads, probes, listings }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Per path: stamp (mtime+size) for reads, kind for probes, directory mtime for listings.
    Stat,
    /// Like `Stat`, but re-enumerates every listed directory and compares the listing.
    Relist,
    /// One enumeration per distinct parent directory answers every read/probe in it; listings by directory mtime.
    Batched,
    /// Content hashes for reads and re-enumeration for listings: independent of timestamps (cross-machine).
    Content,
}

#[derive(Default, Debug)]
pub struct Report {
    pub checks: usize,
    pub mismatches: Vec<String>,
    pub ms: f64,
}

fn kind_of(s: Option<(u64, u64, bool)>) -> u8 {
    match s {
        None => KIND_NONE,
        Some((_, _, true)) => KIND_DIR,
        Some(_) => KIND_FILE,
    }
}

pub fn validate(fp: &Fingerprint, mode: Mode, parallel: bool) -> Report {
    let t = Instant::now();
    let mismatches: Vec<String> = if mode == Mode::Batched {
        validate_batched(fp, parallel)
    } else {
        let read = |r: &FileRead| -> Option<String> {
            let ok = match mode {
                Mode::Content => hash_file(&r.path) == r.hash,
                _ => matches!(stat(&r.path), Some((m, s, false)) if m == r.mtime && s == r.size),
            };
            (!ok).then(|| format!("read {}", r.path))
        };
        let probe = |p: &Probe| (kind_of(stat(&p.path)) != p.kind).then(|| format!("probe {}", p.path));
        let listing = |l: &Listing| -> Option<String> {
            let ok = match mode {
                Mode::Stat => stat(&l.dir).map(|s| s.0).unwrap_or(0) == l.mtime,
                _ => {
                    let (f, d) = list(&l.dir);
                    hash_listing(&f, &d) == l.hash
                }
            };
            (!ok).then(|| format!("listing {}", l.dir))
        };
        if parallel {
            fp.reads
                .par_iter()
                .filter_map(read)
                .chain(fp.probes.par_iter().filter_map(probe))
                .chain(fp.listings.par_iter().filter_map(listing))
                .collect()
        } else {
            fp.reads
                .iter()
                .filter_map(read)
                .chain(fp.probes.iter().filter_map(probe))
                .chain(fp.listings.iter().filter_map(listing))
                .collect()
        }
    };
    Report { checks: fp.reads.len() + fp.probes.len() + fp.listings.len(), mismatches, ms: t.elapsed().as_secs_f64() * 1000.0 }
}

enum Expect<'a> {
    Read(&'a FileRead),
    Probe(&'a Probe),
}

fn split(path: &str) -> (String, String) {
    let p = path.trim_end_matches(paths::is_sep);
    match p.rfind(paths::is_sep) {
        Some(i) => (crate::ci::lower(&p[..i]), crate::ci::lower(&p[i + 1..])),
        None => (String::new(), crate::ci::lower(p)),
    }
}

fn validate_batched(fp: &Fingerprint, parallel: bool) -> Vec<String> {
    let mut by_dir: HashMap<String, Vec<(String, Expect)>> = HashMap::new();
    for r in &fp.reads {
        let (d, n) = split(&r.path);
        by_dir.entry(d).or_default().push((n, Expect::Read(r)));
    }
    for p in &fp.probes {
        let (d, n) = split(&p.path);
        by_dir.entry(d).or_default().push((n, Expect::Probe(p)));
    }
    // Listings are answered by the directory's own mtime, which is an entry of its parent.
    let listing_entries: Vec<(String, String, &Listing)> = fp
        .listings
        .iter()
        .map(|l| {
            let (d, n) = split(&l.dir);
            (d, n, l)
        })
        .collect();
    let mut listing_by_dir: HashMap<String, Vec<(String, &Listing)>> = HashMap::new();
    for (d, n, l) in listing_entries {
        listing_by_dir.entry(d.clone()).or_default().push((n, l));
        by_dir.entry(d).or_default();
    }
    let dirs: Vec<(&String, &Vec<(String, Expect)>)> = by_dir.iter().collect();
    let check = |(dir, expects): &(&String, &Vec<(String, Expect)>)| -> Vec<String> {
        let mut entries: HashMap<String, (u64, u64, bool)> = HashMap::new();
        if let Ok(rd) = std::fs::read_dir(if dir.is_empty() { "." } else { dir.as_str() }) {
            for e in rd.flatten() {
                // On Windows DirEntry::metadata comes from the enumeration data (no extra I/O).
                if let Ok(m) = e.metadata() {
                    entries.insert(crate::ci::lower(&e.file_name().to_string_lossy()), (mtime_of(&m), m.len(), m.is_dir()));
                }
            }
        }
        let mut out = Vec::new();
        for (name, ex) in expects.iter() {
            let e = entries.get(name).copied();
            match ex {
                Expect::Read(r) => {
                    if !matches!(e, Some((m, s, false)) if m == r.mtime && s == r.size) {
                        out.push(format!("read {}", r.path));
                    }
                }
                Expect::Probe(p) => {
                    if kind_of(e) != p.kind {
                        out.push(format!("probe {}", p.path));
                    }
                }
            }
        }
        if let Some(ls) = listing_by_dir.get(*dir) {
            for (name, l) in ls {
                if entries.get(name).map(|e| e.0).unwrap_or(0) != l.mtime {
                    out.push(format!("listing {}", l.dir));
                }
            }
        }
        out
    };
    if parallel {
        dirs.par_iter().flat_map(check).collect()
    } else {
        dirs.iter().flat_map(check).collect()
    }
}

/// Size summary: counts and bytes of read files, plus the busiest directories.
pub fn summary(fp: &Fingerprint) -> String {
    let bytes: u64 = fp.reads.iter().map(|r| r.size).sum();
    let mut roots: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
    let root = |p: &str| -> String {
        let l = crate::ci::lower(p);
        let segs: Vec<&str> = l.split(paths::is_sep).take(3).collect();
        segs.join("\\")
    };
    for r in &fp.reads {
        roots.entry(root(&r.path)).or_default().0 += 1;
    }
    for p in &fp.probes {
        roots.entry(root(&p.path)).or_default().1 += 1;
    }
    for l in &fp.listings {
        roots.entry(root(&l.dir)).or_default().2 += 1;
    }
    let mut s = format!(
        "reads {} ({:.1} MB), probes {} (exists {} / missing {}), listings {}\n",
        fp.reads.len(),
        bytes as f64 / 1048576.0,
        fp.probes.len(),
        fp.probes.iter().filter(|p| p.kind != KIND_NONE).count(),
        fp.probes.iter().filter(|p| p.kind == KIND_NONE).count(),
        fp.listings.len()
    );
    let mut v: Vec<_> = roots.into_iter().collect();
    v.sort_by_key(|(_, c)| std::cmp::Reverse(c.0 + c.1 + c.2));
    for (r, (a, b, c)) in v.into_iter().take(12) {
        s += &format!("  {r:<50} reads {a:>6}  probes {b:>6}  listings {c:>6}\n");
    }
    s
}
