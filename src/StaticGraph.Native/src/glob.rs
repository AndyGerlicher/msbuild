//! MSBuild wildcard expansion for item includes (`*`, `?`, `**`) and matching for Exclude/Remove/Update.

use regex::Regex;

use crate::ci;
use crate::paths;

#[derive(Clone)]
pub struct GlobMatch {
    /// Include as MSBuild would produce it: the fixed directory part as written + the matched remainder.
    pub include: String,
    pub recursive_dir: String,
}

fn has_wild(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}

/// Matches a single path segment against a pattern containing `*`/`?` (case-insensitive).
fn segment_matches(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = ci::lower(pattern).chars().collect();
    let n: Vec<char> = ci::lower(name).chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ni;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn list_dir(dir: &str) -> (Vec<String>, Vec<String>) {
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    if let Ok(rd) = std::fs::read_dir(if dir.is_empty() { "." } else { dir }) {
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
    let key = |s: &String| ci::lower(s);
    files.sort_by_key(key);
    dirs.sort_by_key(key);
    (files, dirs)
}

pub static GLOB_DIRS_LISTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub static GLOB_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Expands an (unescaped) wildcard include relative to `project_dir`.
pub fn expand(project_dir: &str, pattern: &str) -> Vec<GlobMatch> {
    expand_pruned(project_dir, pattern, &[])
}

/// Like `expand`, but never descends into directories matching any of `prune` (directory-prefix matchers derived
/// from `prefix/**` excludes; see `SpecMatcher::dir_prefix`), like MSBuild's FileMatcher.
pub fn expand_pruned(project_dir: &str, pattern: &str, prune: &[SpecMatcher]) -> Vec<GlobMatch> {
    // Shared across evaluations like MSBuild's EvaluationContext glob cache: projects in the same directory (for
    // example the inner builds of a multi-targeted project) expand the same globs.
    let mut key = format!("{}|{}", crate::ci::lower(project_dir), pattern);
    for m in prune {
        key.push('|');
        key.push_str(match m {
            SpecMatcher::Literal(k) => k,
            SpecMatcher::Pattern(r) => r.as_str(),
        });
    }
    if let Some(v) = glob_cache().read().unwrap().get(&key) {
        return v.as_ref().clone();
    }
    let result = expand_uncached(project_dir, pattern, prune);
    glob_cache().write().unwrap().insert(key, std::sync::Arc::new(result.clone()));
    result
}

static GLOB_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Vec<GlobMatch>>>>> =
    std::sync::OnceLock::new();

fn glob_cache() -> &'static std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Vec<GlobMatch>>>> {
    GLOB_CACHE.get_or_init(Default::default)
}

pub fn clear_cache() {
    glob_cache().write().unwrap().clear();
    excluded_cache().write().unwrap().clear();
}

type ExcludedCache = std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<Vec<GlobMatch>>>>;
static EXCLUDED_CACHE: std::sync::OnceLock<ExcludedCache> = std::sync::OnceLock::new();

fn excluded_cache() -> &'static ExcludedCache {
    EXCLUDED_CACHE.get_or_init(Default::default)
}

/// Glob matches with `excludes` already applied, cached by directory, pattern and `exclude_key` (the expanded Exclude
/// text, which must fully determine `excludes`), like MSBuild's EvaluationContext caching of include/exclude globs.
pub fn expand_excluding(
    project_dir: &str,
    pattern: &str,
    prune: &[SpecMatcher],
    excludes: &SpecSet,
    exclude_key: &str,
) -> std::sync::Arc<Vec<GlobMatch>> {
    let key = format!("{}|{}|{}", crate::ci::lower(project_dir), pattern, exclude_key);
    if let Some(v) = excluded_cache().read().unwrap().get(&key) {
        return v.clone();
    }
    let mut matches = expand_pruned(project_dir, pattern, prune);
    if !excludes.is_empty() {
        matches.retain(|g| {
            let full = paths::full_path(project_dir, &g.include);
            !excludes.matches(&full, &paths::path_key(&full))
        });
    }
    let matches = std::sync::Arc::new(matches);
    excluded_cache().write().unwrap().insert(key, matches.clone());
    matches
}

fn expand_uncached(project_dir: &str, pattern: &str, prune: &[SpecMatcher]) -> Vec<GlobMatch> {
    let start = std::time::Instant::now();
    let pattern = paths::fix_separators(pattern);
    let segs: Vec<&str> = pattern.split(paths::SEP).collect();
    let first_wild = segs.iter().position(|s| has_wild(s)).unwrap_or(segs.len());
    if first_wild == segs.len() {
        return Vec::new();
    }
    // Fixed part as written (with its trailing separator) is preserved in the resulting include.
    let fixed_written: String = if first_wild == 0 {
        String::new()
    } else {
        let mut s = segs[..first_wild].join(&paths::SEP.to_string());
        s.push(paths::SEP);
        s
    };
    let base_abs = if fixed_written.is_empty() { project_dir.to_string() } else { paths::full_path(project_dir, &fixed_written) };
    let mut rest: Vec<&str> = segs[first_wild..].to_vec();
    if rest.last() == Some(&"**") {
        rest.push("*");
    }
    let mut out = Vec::new();
    let w = Walker { fixed: &fixed_written, segs: &rest, prune };
    w.walk(&base_abs, "", 0, &mut out);
    GLOB_US.fetch_add(start.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    out
}

struct Walker<'a> {
    fixed: &'a str,
    segs: &'a [&'a str],
    prune: &'a [SpecMatcher],
}

impl Walker<'_> {
    fn pruned(&self, dir_abs: &str) -> bool {
        if self.prune.is_empty() {
            return false;
        }
        let key = paths::path_key(dir_abs);
        self.prune.iter().any(|m| m.matches(dir_abs, &key))
    }

    fn walk(&self, dir_abs: &str, rel: &str, i: usize, out: &mut Vec<GlobMatch>) {
        let listing = paths::cached_listing(dir_abs, || {
            GLOB_DIRS_LISTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            list_dir(dir_abs)
        });
        self.walk_listed(dir_abs, rel, i, out, &listing.0, &listing.1);
    }

    fn walk_listed(&self, dir_abs: &str, rel: &str, i: usize, out: &mut Vec<GlobMatch>, files: &[String], dirs: &[String]) {
        let seg = self.segs[i];
        if i == self.segs.len() - 1 {
            for f in files {
                if segment_matches(seg, f) {
                    out.push(GlobMatch { include: format!("{}{rel}{f}", self.fixed), recursive_dir: rel.to_string() });
                }
            }
            return;
        }
        if seg == "**" {
            // Zero directories, then recurse keeping "**".
            self.walk_listed(dir_abs, rel, i + 1, out, files, dirs);
            for d in dirs {
                let sub = paths::combine(dir_abs, d);
                if !self.pruned(&sub) {
                    self.walk(&sub, &format!("{rel}{d}{}", paths::SEP), i, out);
                }
            }
            return;
        }
        for d in dirs {
            if segment_matches(seg, d) {
                let sub = paths::combine(dir_abs, d);
                if !self.pruned(&sub) {
                    self.walk(&sub, &format!("{rel}{d}{}", paths::SEP), i + 1, out);
                }
            }
        }
    }
}

/// A set of Exclude/Remove/Update specs: literal paths are hashed (item lists like `Remove="@(Compile)"` can have
/// thousands of entries), wildcard patterns are tested in order.
#[derive(Default)]
pub struct SpecSet {
    literals: std::collections::HashSet<String>,
    patterns: Vec<SpecMatcher>,
}

impl SpecSet {
    pub fn push(&mut self, m: SpecMatcher) {
        match m {
            SpecMatcher::Literal(k) => {
                self.literals.insert(k);
            }
            p => self.patterns.push(p),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.literals.is_empty() && self.patterns.is_empty()
    }

    pub fn matches(&self, full_path: &str, full_path_key: &str) -> bool {
        self.literals.contains(full_path_key) || self.patterns.iter().any(|m| m.matches(full_path, full_path_key))
    }
}

/// Matcher for Exclude/Remove/Update specs: literal paths compare by normalized full path, wildcards by regex.
pub enum SpecMatcher {
    Literal(String),
    Pattern(Regex),
}

impl SpecMatcher {
    /// For a `prefix/**` spec, a matcher for directories whose entire contents the spec excludes.
    pub fn dir_prefix(project_dir: &str, spec: &str) -> Option<SpecMatcher> {
        let fixed = paths::fix_separators(spec);
        let prefix = fixed.strip_suffix("**")?;
        if !prefix.ends_with(paths::SEP) {
            return None;
        }
        let prefix = prefix.trim_end_matches(paths::SEP);
        if prefix.is_empty() {
            return None;
        }
        Some(SpecMatcher::new(project_dir, prefix))
    }
    pub fn new(project_dir: &str, spec: &str) -> SpecMatcher {
        let fixed = paths::fix_separators(spec);
        if !has_wild(&fixed) {
            return SpecMatcher::Literal(paths::path_key(&paths::full_path(project_dir, &fixed)));
        }
        let full = paths::full_path(project_dir, &fixed);
        let mut re = String::from("(?i)^");
        let chars: Vec<char> = full.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '*' && chars.get(i + 1) == Some(&'*') {
                // `**` optionally followed by a separator matches any number of directories.
                i += 2;
                if chars.get(i).is_some_and(|&c| paths::is_sep(c)) {
                    i += 1;
                    re.push_str(r"(?:[^\\/]*[\\/])*");
                } else {
                    re.push_str(".*");
                }
                continue;
            }
            match c {
                '*' => re.push_str(r"[^\\/]*"),
                '?' => re.push_str(r"[^\\/]"),
                '\\' | '/' => re.push_str(r"[\\/]"),
                _ => re.push_str(&regex::escape(&c.to_string())),
            }
            i += 1;
        }
        re.push('$');
        static REGEX_CACHE: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<String, Option<Regex>>>> =
            std::sync::OnceLock::new();
        let cache = REGEX_CACHE.get_or_init(Default::default);
        let cached = cache.read().unwrap().get(&re).cloned();
        let compiled = match cached {
            Some(r) => r,
            None => {
                let r = Regex::new(&re).ok();
                cache.write().unwrap().insert(re, r.clone());
                r
            }
        };
        match compiled {
            Some(r) => SpecMatcher::Pattern(r),
            None => SpecMatcher::Literal(paths::path_key(&full)),
        }
    }

    /// `full_path_key` is the lowercase normalized full path; `full_path` the original-case full path.
    pub fn matches(&self, full_path: &str, full_path_key: &str) -> bool {
        match self {
            SpecMatcher::Literal(k) => k == full_path_key,
            SpecMatcher::Pattern(r) => r.is_match(full_path),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments() {
        assert!(segment_matches("*.csproj", "A.CSPROJ"));
        assert!(segment_matches("a?c", "abc"));
        assert!(!segment_matches("*.cs", "a.csproj"));
    }

    #[test]
    fn expands_recursive() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_string_lossy().to_string();
        std::fs::create_dir_all(d.path().join("src/a/b")).unwrap();
        std::fs::write(d.path().join("src/x.csproj"), "").unwrap();
        std::fs::write(d.path().join("src/a/b/y.csproj"), "").unwrap();
        std::fs::write(d.path().join("src/a/b/z.txt"), "").unwrap();
        let m = expand(&root, "src/**/*.csproj");
        let incs: Vec<String> = m.iter().map(|g| g.include.clone()).collect();
        let s = paths::SEP;
        assert_eq!(incs, vec![format!("src{s}x.csproj"), format!("src{s}a{s}b{s}y.csproj")]);
        assert_eq!(m[1].recursive_dir, format!("a{s}b{s}"));

        let ex = SpecMatcher::new(&root, "src/a/**");
        let full = paths::full_path(&root, &incs[1]);
        assert!(ex.matches(&full, &paths::path_key(&full)));
    }
}
