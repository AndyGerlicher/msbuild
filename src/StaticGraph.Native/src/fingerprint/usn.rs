//! Experimental (Windows): validates a fingerprint by reading the USN change journal since a checkpoint instead of
//! re-checking every path, so the cost is proportional to what changed on the volume, not to the size of the
//! fingerprint. Uses FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, which does not require elevation.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;

use serde::{Deserialize, Serialize};

use super::Fingerprint;
use crate::ci;
use crate::paths;

type Handle = *mut c_void;
const INVALID_HANDLE: Handle = -1isize as Handle;

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, template: Handle) -> Handle;
    fn DeviceIoControl(
        h: Handle,
        code: u32,
        inp: *const c_void,
        in_size: u32,
        out: *mut c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn GetFileInformationByHandleEx(h: Handle, class: i32, out: *mut c_void, size: u32) -> i32;
    fn CloseHandle(h: Handle) -> i32;
}

const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00f4;
const FSCTL_READ_UNPRIVILEGED_USN_JOURNAL: u32 = 0x0009_03ab;
const FILE_ID_INFO_CLASS: i32 = 18;

const USN_DATA_OVERWRITE: u32 = 0x1;
const USN_DATA_EXTEND: u32 = 0x2;
const USN_DATA_TRUNCATION: u32 = 0x4;
const USN_FILE_CREATE: u32 = 0x100;
const USN_FILE_DELETE: u32 = 0x200;
const USN_RENAME_OLD: u32 = 0x1000;
const USN_RENAME_NEW: u32 = 0x2000;
const USN_HARD_LINK_CHANGE: u32 = 0x10000;
const USN_REPARSE_POINT_CHANGE: u32 = 0x100000;
const ENTRY_CHANGED: u32 =
    USN_FILE_CREATE | USN_FILE_DELETE | USN_RENAME_OLD | USN_RENAME_NEW | USN_HARD_LINK_CHANGE | USN_REPARSE_POINT_CHANGE;
const CONTENT_CHANGED: u32 = USN_DATA_OVERWRITE | USN_DATA_EXTEND | USN_DATA_TRUNCATION;

struct OwnedHandle(Handle);
impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(path: &str) -> Option<OwnedHandle> {
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    // FILE_READ_ATTRIBUTES, share read/write/delete, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS (directories).
    // SAFETY: `wide` is NUL-terminated.
    let h = unsafe { CreateFileW(wide.as_ptr(), 0x80, 7, std::ptr::null_mut(), 3, 0x0200_0000, std::ptr::null_mut()) };
    (h != INVALID_HANDLE).then_some(OwnedHandle(h))
}

/// (volume serial, 128-bit file id).
fn file_id(path: &str) -> Option<(u64, u128)> {
    let h = open(path)?;
    let mut info = [0u8; 24];
    // SAFETY: FILE_ID_INFO is 24 bytes (u64 volume serial + 16-byte id).
    if unsafe { GetFileInformationByHandleEx(h.0, FILE_ID_INFO_CLASS, info.as_mut_ptr().cast(), 24) } == 0 {
        return None;
    }
    Some((u64::from_le_bytes(info[0..8].try_into().unwrap()), u128::from_le_bytes(info[8..24].try_into().unwrap())))
}

#[repr(C)]
#[derive(Default)]
struct JournalData {
    journal_id: u64,
    first_usn: i64,
    next_usn: i64,
    lowest_valid_usn: i64,
    max_usn: i64,
    maximum_size: u64,
    allocation_delta: u64,
    min_version: u16,
    max_version: u16,
}

fn query_journal(volume_root: &str) -> Option<(OwnedHandle, JournalData)> {
    let h = open(volume_root)?;
    let mut d = JournalData::default();
    let mut n = 0u32;
    // SAFETY: output buffer is a USN_JOURNAL_DATA_V1-sized struct.
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&mut d as *mut JournalData).cast(),
            std::mem::size_of::<JournalData>() as u32,
            &mut n,
            std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some((h, d))
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub struct DirWatch {
    /// The directory was enumerated: any entry created/deleted/renamed in it invalidates.
    pub listed: bool,
    /// Names (lowercase) probed in this directory that did not exist; creating one invalidates.
    pub missing: HashSet<String>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct VolumeCheckpoint {
    pub root: String,
    pub serial: u64,
    pub journal_id: u64,
    pub next_usn: i64,
    /// Existing files/directories the result depends on, by file id (decimal string, for JSON); `true` when the
    /// content matters (reads), otherwise only existence/identity (probes, listed directories, ancestors).
    pub entries: HashMap<String, bool>,
    /// Directories whose entries matter, by file id.
    pub dirs: HashMap<String, DirWatch>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct JournalCheckpoint {
    pub volumes: Vec<VolumeCheckpoint>,
    pub paths_resolved: usize,
}

fn split(path: &str) -> Option<(&str, &str)> {
    let p = path.trim_end_matches(paths::is_sep);
    let i = p.rfind(paths::is_sep)?;
    // Keep the root's separator ("D:\").
    let parent = if i == 2 && p.as_bytes()[1] == b':' { &p[..3] } else { &p[..i] };
    Some((parent, &p[i + 1..]))
}

/// Resolves file ids for everything the fingerprint depends on and records each volume's journal position.
/// A real implementation would query the journal positions *before* parsing (so changes made during the parse are
/// replayed) and could resolve ids in the background after the parse.
pub fn checkpoint(fp: &Fingerprint) -> JournalCheckpoint {
    use rayon::prelude::*;
    // lowercase path -> (path, content, listed)
    let mut want: HashMap<String, (String, bool, bool)> = HashMap::new();
    fn add(want: &mut HashMap<String, (String, bool, bool)>, p: &str, content: bool, listed: bool) {
        let e = want.entry(ci::lower(p.trim_end_matches(paths::is_sep))).or_insert_with(|| (p.to_string(), false, false));
        e.1 |= content;
        e.2 |= listed;
    }
    for r in &fp.reads {
        add(&mut want, &r.path, true, false);
    }
    for p in &fp.probes {
        add(&mut want, &p.path, false, false);
    }
    for l in &fp.listings {
        add(&mut want, &l.dir, false, true);
    }
    // Ancestors, so replacing or renaming a parent directory is noticed.
    let mut ancestors: Vec<String> = Vec::new();
    for (p, _, _) in want.values() {
        let mut cur = p.as_str();
        while let Some((parent, _)) = split(cur) {
            ancestors.push(parent.to_string());
            if parent.len() <= 3 {
                break;
            }
            cur = parent;
        }
    }
    for a in ancestors {
        add(&mut want, &a, false, false);
    }
    let resolved: HashMap<String, Option<(u64, u128)>> = want.par_iter().map(|(k, (p, _, _))| (k.clone(), file_id(p))).collect();

    let mut volumes: HashMap<u64, VolumeCheckpoint> = HashMap::new();
    let mut roots: HashMap<u64, String> = HashMap::new();
    for (k, (p, content, listed)) in &want {
        match resolved[k] {
            Some((serial, id)) => {
                roots.entry(serial).or_insert_with(|| p.chars().take(3).collect::<String>().to_uppercase());
                let v = volumes.entry(serial).or_default();
                *v.entries.entry(id.to_string()).or_insert(false) |= *content;
                if *listed {
                    v.dirs.entry(id.to_string()).or_default().listed = true;
                }
            }
            None => {
                // Missing: watch for the first missing component being created under the nearest existing ancestor.
                let mut cur = p.as_str();
                while let Some((parent, name)) = split(cur) {
                    if let Some(Some((serial, id))) = resolved.get(&ci::lower(parent)) {
                        volumes.entry(*serial).or_default().dirs.entry(id.to_string()).or_default().missing.insert(ci::lower(name));
                        break;
                    }
                    cur = parent;
                }
            }
        }
    }
    let mut out = Vec::new();
    for (serial, mut v) in volumes {
        let Some(root) = roots.get(&serial) else { continue };
        let Some((_, j)) = query_journal(root) else { continue };
        v.root = root.clone();
        v.serial = serial;
        v.journal_id = j.journal_id;
        v.next_usn = j.next_usn;
        out.push(v);
    }
    JournalCheckpoint { volumes: out, paths_resolved: want.len() }
}

#[derive(Default, Debug)]
pub struct JournalReport {
    pub records: usize,
    pub bytes: usize,
    pub name_lookups: usize,
    pub invalidations: Vec<String>,
}

/// Current name of a file by id (`None` if it no longer exists).
fn name_by_id(volume: Handle, id: u128) -> Option<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenFileById(hint: Handle, id: *const u8, access: u32, share: u32, sa: *mut c_void, flags: u32) -> Handle;
    }
    // FILE_ID_DESCRIPTOR { dwSize = 24, Type = ExtendedFileIdType, FILE_ID_128 }.
    let mut desc = [0u8; 24];
    desc[0..4].copy_from_slice(&24u32.to_le_bytes());
    desc[4..8].copy_from_slice(&2u32.to_le_bytes());
    desc[8..24].copy_from_slice(&id.to_le_bytes());
    // SAFETY: `desc` is a FILE_ID_DESCRIPTOR; FILE_READ_ATTRIBUTES, share all, FILE_FLAG_BACKUP_SEMANTICS.
    let h = unsafe { OpenFileById(volume, desc.as_ptr(), 0x80, 7, std::ptr::null_mut(), 0x0200_0000) };
    if h == INVALID_HANDLE {
        return None;
    }
    let h = OwnedHandle(h);
    let mut buf = vec![0u8; 4 + 2 * 32768];
    // SAFETY: FILE_NAME_INFO (FileNameInfo = 2) into a buffer of the given size.
    if unsafe { GetFileInformationByHandleEx(h.0, 2, buf.as_mut_ptr().cast(), buf.len() as u32) } == 0 {
        return None;
    }
    let len = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
    let full = name_of(&buf, 4, len);
    Some(full.rsplit(paths::is_sep).next().unwrap_or("").to_string())
}

fn name_of(rec: &[u8], off: usize, len: usize) -> String {
    let units: Vec<u16> = rec[off..off + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    String::from_utf16_lossy(&units)
}

/// Reads every journal record since the checkpoint and reports the ones affecting the fingerprint.
pub fn validate(cp: &JournalCheckpoint) -> JournalReport {
    let mut rep = JournalReport::default();
    let debug = std::env::var_os("MSBUILD_USN_DEBUG").is_some();
    for v in &cp.volumes {
        let Some((h, j)) = query_journal(&v.root) else {
            rep.invalidations.push(format!("{}: journal unavailable", v.root));
            continue;
        };
        if j.journal_id != v.journal_id || v.next_usn < j.lowest_valid_usn {
            rep.invalidations.push(format!("{}: journal reset or wrapped", v.root));
            continue;
        }
        let entries: HashMap<u128, bool> = v.entries.iter().map(|(k, c)| (k.parse::<u128>().unwrap(), *c)).collect();
        let dirs: HashMap<u128, &DirWatch> = v.dirs.iter().map(|(k, w)| (k.parse::<u128>().unwrap(), w)).collect();
        let mut names: HashMap<u128, Option<String>> = HashMap::new();
        let end = j.next_usn;
        let mut start = v.next_usn;
        let mut buf = vec![0u8; 1 << 20];
        while start < end {
            // READ_USN_JOURNAL_DATA_V1: StartUsn, ReasonMask, ReturnOnlyOnClose, Timeout, BytesToWaitFor,
            // UsnJournalID, MinMajorVersion, MaxMajorVersion.
            let mut req = [0u8; 48];
            req[0..8].copy_from_slice(&start.to_le_bytes());
            req[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
            req[32..40].copy_from_slice(&v.journal_id.to_le_bytes());
            req[40..42].copy_from_slice(&2u16.to_le_bytes());
            req[42..44].copy_from_slice(&3u16.to_le_bytes());
            let mut n = 0u32;
            // SAFETY: input is a READ_USN_JOURNAL_DATA_V1, output a byte buffer of the given size.
            let ok = unsafe {
                DeviceIoControl(
                    h.0,
                    FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    req.as_ptr().cast(),
                    48,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut n,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                rep.invalidations.push(format!("{}: read failed ({})", v.root, std::io::Error::last_os_error()));
                break;
            }
            if n <= 8 {
                break;
            }
            rep.bytes += n as usize;
            let next = i64::from_le_bytes(buf[0..8].try_into().unwrap());
            let mut off = 8usize;
            while off + 8 <= n as usize {
                let rec = &buf[off..n as usize];
                let len = u32::from_le_bytes(rec[0..4].try_into().unwrap()) as usize;
                if len == 0 {
                    break;
                }
                off += len;
                // Unprivileged reads return no file names, only ids.
                let (file, parent, usn, reason) = match u16::from_le_bytes(rec[4..6].try_into().unwrap()) {
                    2 => (
                        u64::from_le_bytes(rec[8..16].try_into().unwrap()) as u128,
                        u64::from_le_bytes(rec[16..24].try_into().unwrap()) as u128,
                        i64::from_le_bytes(rec[24..32].try_into().unwrap()),
                        u32::from_le_bytes(rec[40..44].try_into().unwrap()),
                    ),
                    3 => (
                        u128::from_le_bytes(rec[8..24].try_into().unwrap()),
                        u128::from_le_bytes(rec[24..40].try_into().unwrap()),
                        i64::from_le_bytes(rec[40..48].try_into().unwrap()),
                        u32::from_le_bytes(rec[56..60].try_into().unwrap()),
                    ),
                    _ => continue,
                };
                if usn >= end {
                    continue;
                }
                rep.records += 1;
                let hit = if let Some(&content) = entries.get(&file) {
                    reason & ENTRY_CHANGED != 0 || (content && reason & CONTENT_CHANGED != 0)
                } else if let Some(w) = dirs.get(&parent).filter(|_| reason & ENTRY_CHANGED != 0) {
                    w.listed
                        || (!w.missing.is_empty()
                            && reason & (USN_FILE_CREATE | USN_RENAME_NEW | USN_HARD_LINK_CHANGE) != 0
                            && names
                                .entry(file)
                                .or_insert_with(|| {
                                    rep.name_lookups += 1;
                                    name_by_id(h.0, file)
                                })
                                .as_ref()
                                .is_some_and(|n| w.missing.contains(&ci::lower(n))))
                } else {
                    false
                };
                if debug {
                    eprintln!("usn {usn} file {file:x} parent {parent:x} reason {reason:x} hit {hit}");
                }
                if hit {
                    let name = names.entry(file).or_insert_with(|| name_by_id(h.0, file)).clone();
                    rep.invalidations.push(format!("{} file {file:x} reason 0x{reason:x}", name.unwrap_or_else(|| "<deleted>".into())));
                }
            }
            if next <= start {
                break;
            }
            start = next;
        }
    }
    rep
}
