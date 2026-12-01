//! Path helpers emulating `Path.GetFullPath`/`FileUtilities.NormalizePath` closely enough for graph identity.

pub const SEP: char = std::path::MAIN_SEPARATOR;

#[inline]
pub fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

/// Converts separators to the platform separator (MSBuild accepts both on all platforms).
pub fn fix_separators(p: &str) -> String {
    if cfg!(windows) {
        p.replace('/', "\\")
    } else {
        p.replace('\\', "/")
    }
}

pub fn is_rooted(p: &str) -> bool {
    let b = p.as_bytes();
    if cfg!(windows) {
        (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()) || (!b.is_empty() && (b[0] == b'\\' || b[0] == b'/'))
    } else {
        !b.is_empty() && (b[0] == b'/' || b[0] == b'\\')
    }
}

/// Fully qualified: on Windows `C:\..` or UNC; elsewhere `/..`.
fn is_fully_qualified(p: &str) -> bool {
    let b = p.as_bytes();
    if cfg!(windows) {
        (b.len() >= 3 && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')) || (b.len() >= 2 && is_sep(b[0] as char) && is_sep(b[1] as char))
    } else {
        p.starts_with('/')
    }
}

/// Path.Combine semantics: if `rel` is rooted it wins.
pub fn combine(base: &str, rel: &str) -> String {
    if rel.is_empty() {
        return base.to_string();
    }
    if base.is_empty() || is_rooted(rel) {
        return rel.to_string();
    }
    let mut s = String::with_capacity(base.len() + rel.len() + 1);
    s.push_str(base);
    if !base.ends_with(is_sep) && !(cfg!(windows) && base.len() == 2 && base.ends_with(':')) {
        s.push(SEP);
    }
    s.push_str(rel);
    s
}

/// Equivalent of `Path.GetFullPath(Path.Combine(baseDir, path))`: separators normalized, `.`/`..` collapsed,
/// trailing separator preserved.
pub fn full_path(base_dir: &str, path: &str) -> String {
    let combined = if is_fully_qualified(path) {
        path.to_string()
    } else if cfg!(windows) && is_rooted(path) && !path.as_bytes().get(1).is_some_and(|&c| c == b':') {
        // Drive-relative root (\foo): take the drive from the base.
        format!("{}{}", &base_dir[..2.min(base_dir.len())], path)
    } else {
        combine(base_dir, path)
    };
    normalize(&combined)
}

/// Collapses `.`, `..`, duplicate separators; uses platform separator.
pub fn normalize(p: &str) -> String {
    let p = fix_separators(p);
    let sep = SEP;
    let (prefix, rest): (String, &str) = if cfg!(windows) {
        let b = p.as_bytes();
        if b.len() >= 2 && b[0] == b'\\' && b[1] == b'\\' {
            // UNC: \\server\share\...
            let mut parts = p[2..].splitn(3, '\\');
            let server = parts.next().unwrap_or("");
            let share = parts.next().unwrap_or("");
            let prefix = format!("\\\\{}\\{}", server, share);
            let consumed = (2 + server.len() + 1 + share.len()).min(p.len());
            (prefix, &p[consumed..])
        } else if b.len() >= 2 && b[1] == b':' {
            let drive = &p[..2];
            (format!("{}\\", drive), p[2..].trim_start_matches('\\'))
        } else {
            (String::new(), &p[..])
        }
    } else if let Some(stripped) = p.strip_prefix('/') {
        ("/".to_string(), stripped)
    } else {
        (String::new(), &p[..])
    };

    let trailing = rest.ends_with(sep) && !rest.is_empty();
    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split(sep) {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            s => stack.push(s),
        }
    }

    let mut out = prefix;
    let is_unc_prefix = cfg!(windows) && out.starts_with("\\\\");
    if is_unc_prefix && !stack.is_empty() {
        out.push(sep);
    }
    out.push_str(&stack.join(&sep.to_string()));
    if trailing && !stack.is_empty() {
        out.push(sep);
    }
    if cfg!(windows) {
        // Windows trims trailing dots/spaces of segments; ignore that edge case.
    }
    out
}

pub fn directory_name(p: &str) -> Option<&str> {
    let idx = p.rfind(is_sep)?;
    if idx == 0 {
        return Some(&p[..1]);
    }
    if cfg!(windows) && idx == 2 && p.as_bytes()[1] == b':' {
        return Some(&p[..3]);
    }
    Some(&p[..idx])
}

pub fn file_name(p: &str) -> &str {
    match p.rfind(|c: char| is_sep(c) || (cfg!(windows) && c == ':')) {
        Some(i) => &p[i + 1..],
        None => p,
    }
}

pub fn extension(p: &str) -> &str {
    let name = file_name(p);
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

pub fn file_name_without_extension(p: &str) -> &str {
    let name = file_name(p);
    match name.rfind('.') {
        Some(i) => &name[..i],
        None => name,
    }
}

pub fn ensure_trailing_slash(p: &str) -> String {
    if p.is_empty() || p.ends_with(is_sep) {
        p.to_string()
    } else {
        format!("{}{}", p, SEP)
    }
}

/// Root of a path, e.g. `C:\` or `/` (empty if relative).
pub fn path_root(p: &str) -> &str {
    let b = p.as_bytes();
    if cfg!(windows) {
        if b.len() >= 3 && b[1] == b':' && is_sep(b[2] as char) {
            return &p[..3];
        }
        if b.len() >= 2 && b[1] == b':' {
            return &p[..2];
        }
    }
    if !b.is_empty() && is_sep(b[0] as char) {
        return &p[..1];
    }
    ""
}

/// Case-insensitive identity key for a full path (MSBuild compares project paths with OrdinalIgnoreCase).
pub fn path_key(p: &str) -> String {
    crate::ci::lower(p)
}

/// Existence cache shared by all evaluations of a graph construction, like MSBuild's shared EvaluationContext
/// file-system cache. Cleared at the start of each graph construction (`clear_fs_cache`).
static FS_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, u8>>> = std::sync::OnceLock::new();
pub static FS_PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub const KIND_NONE: u8 = 0;
pub const KIND_FILE: u8 = 1;
pub const KIND_DIR: u8 = 2;

fn fs_cache() -> &'static std::sync::RwLock<std::collections::HashMap<String, u8>> {
    FS_CACHE.get_or_init(Default::default)
}

pub fn clear_fs_cache() {
    fs_cache().write().unwrap().clear();
    dir_cache().write().unwrap().clear();
    file_reads().lock().unwrap().clear();
    crate::glob::clear_cache();
}

static FILE_READS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();

fn file_reads() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    FILE_READS.get_or_init(Default::default)
}

/// Records a file whose content the evaluation depends on (project/import XML, ReadAllText, global.json).
pub fn record_read(p: &str) {
    file_reads().lock().unwrap().insert(p.to_string());
}

/// Everything the evaluator observed from the file system since the last `clear_fs_cache`:
/// content reads, existence probes (path, kind) and directory listings.
pub struct FsAccesses {
    pub reads: Vec<String>,
    pub probes: Vec<(String, u8)>,
    pub listings: Vec<(String, DirListing)>,
}

pub fn fs_accesses() -> FsAccesses {
    let mut reads: Vec<String> = file_reads().lock().unwrap().iter().cloned().collect();
    let mut probes: Vec<(String, u8)> = fs_cache().read().unwrap().iter().map(|(k, v)| (k.clone(), *v)).collect();
    let mut listings: Vec<(String, DirListing)> = dir_cache().read().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    reads.sort();
    probes.sort();
    listings.sort_by(|a, b| a.0.cmp(&b.0));
    FsAccesses { reads, probes, listings }
}

pub type DirListing = std::sync::Arc<(Vec<String>, Vec<String>)>;

static DIR_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, DirListing>>> = std::sync::OnceLock::new();

fn dir_cache() -> &'static std::sync::RwLock<std::collections::HashMap<String, DirListing>> {
    DIR_CACHE.get_or_init(Default::default)
}

/// Directory listings (files, directories) shared like the existence cache; `list` computes a missing entry.
pub fn cached_listing(dir: &str, list: impl FnOnce() -> (Vec<String>, Vec<String>)) -> DirListing {
    let key = crate::ci::lower(dir.trim_end_matches(is_sep));
    if let Some(l) = dir_cache().read().unwrap().get(&key) {
        return l.clone();
    }
    let l = std::sync::Arc::new(list());
    dir_cache().write().unwrap().entry(key).or_insert(l).clone()
}

fn path_kind(p: &str) -> u8 {
    if let Some(&k) = fs_cache().read().unwrap().get(p) {
        return k;
    }
    FS_PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let k = match std::fs::metadata(p) {
        Ok(m) if m.is_file() => KIND_FILE,
        Ok(m) if m.is_dir() => KIND_DIR,
        _ => KIND_NONE,
    };
    fs_cache().write().unwrap().insert(p.to_string(), k);
    k
}

pub fn file_exists(p: &str) -> bool {
    path_kind(p) == KIND_FILE
}

pub fn dir_exists(p: &str) -> bool {
    path_kind(p) == KIND_DIR
}

/// `FileUtilities.MakeRelative`: relative path from `basePath` (directory) to `path`.
pub fn make_relative(base: &str, path: &str) -> String {
    let base = ensure_trailing_slash(&normalize(base));
    let target = normalize(path);
    let bsegs: Vec<&str> = base.split(is_sep).filter(|s| !s.is_empty()).collect();
    let tsegs: Vec<&str> = target.split(is_sep).filter(|s| !s.is_empty()).collect();
    let mut common = 0;
    while common < bsegs.len() && common < tsegs.len() && crate::ci::eq_ignore_case(bsegs[common], tsegs[common]) {
        common += 1;
    }
    if common == 0 {
        return target;
    }
    let mut parts: Vec<&str> = Vec::new();
    for _ in common..bsegs.len() {
        parts.push("..");
    }
    parts.extend_from_slice(&tsegs[common..]);
    let mut s = parts.join(&SEP.to_string());
    if path.ends_with(is_sep) && !s.is_empty() {
        s.push(SEP);
    }
    s
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn full_path_collapses() {
        assert_eq!(full_path(r"C:\a\b", r"..\c\.\d.proj"), r"C:\a\c\d.proj");
        assert_eq!(full_path(r"C:\a", "x/y/"), r"C:\a\x\y\");
        assert_eq!(full_path(r"C:\a", r"D:\z"), r"D:\z");
        assert_eq!(full_path(r"C:\a", r"\z"), r"C:\z");
        assert_eq!(normalize(r"\\srv\share\a\..\b"), r"\\srv\share\b");
        assert_eq!(make_relative(r"C:\a\b\", r"C:\a\c\d.txt"), r"..\c\d.txt");
    }
}
