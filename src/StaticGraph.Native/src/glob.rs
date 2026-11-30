//! MSBuild wildcard expansion for item includes (`*`, `?`, `**`) and matching for Exclude/Remove/Update.

use regex::Regex;

use crate::ci;
use crate::paths;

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

/// Expands an (unescaped) wildcard include relative to `project_dir`.
pub fn expand(project_dir: &str, pattern: &str) -> Vec<GlobMatch> {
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
    let base_abs = if fixed_written.is_empty() {
        project_dir.to_string()
    } else {
        paths::full_path(project_dir, &fixed_written)
    };
    let mut rest: Vec<&str> = segs[first_wild..].to_vec();
    if rest.last() == Some(&"**") {
        rest.push("*");
    }
    let mut out = Vec::new();
    walk(&base_abs, &fixed_written, "", &rest, 0, &mut out);
    out
}

fn walk(dir_abs: &str, fixed: &str, rel: &str, segs: &[&str], i: usize, out: &mut Vec<GlobMatch>) {
    let seg = segs[i];
    let is_last = i == segs.len() - 1;
    let (files, dirs) = list_dir(dir_abs);
    if is_last {
        for f in files {
            if segment_matches(seg, &f) {
                out.push(GlobMatch {
                    include: format!("{fixed}{rel}{f}"),
                    recursive_dir: rel.to_string(),
                });
            }
        }
        return;
    }
    if seg == "**" {
        // Zero directories.
        walk_next(dir_abs, fixed, rel, segs, i + 1, out, &files, &dirs);
        for d in &dirs {
            let sub = paths::combine(dir_abs, d);
            let sub_rel = format!("{rel}{d}{}", paths::SEP);
            walk(&sub, fixed, &sub_rel, segs, i, out);
        }
        return;
    }
    for d in &dirs {
        if segment_matches(seg, d) {
            let sub = paths::combine(dir_abs, d);
            walk(
                &sub,
                fixed,
                &format!("{rel}{d}{}", paths::SEP),
                segs,
                i + 1,
                out,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_next(
    dir_abs: &str,
    fixed: &str,
    rel: &str,
    segs: &[&str],
    i: usize,
    out: &mut Vec<GlobMatch>,
    files: &[String],
    dirs: &[String],
) {
    // Same as walk() at index i, but reusing a directory listing.
    let seg = segs[i];
    if i == segs.len() - 1 {
        for f in files {
            if segment_matches(seg, f) {
                out.push(GlobMatch {
                    include: format!("{fixed}{rel}{f}"),
                    recursive_dir: rel.to_string(),
                });
            }
        }
    } else if seg == "**" {
        walk(dir_abs, fixed, rel, segs, i, out);
    } else {
        for d in dirs {
            if segment_matches(seg, d) {
                walk(
                    &paths::combine(dir_abs, d),
                    fixed,
                    &format!("{rel}{d}{}", paths::SEP),
                    segs,
                    i + 1,
                    out,
                );
            }
        }
    }
}

/// Matcher for Exclude/Remove/Update specs: literal paths compare by normalized full path, wildcards by regex.
pub enum SpecMatcher {
    Literal(String),
    Pattern(Regex),
}

impl SpecMatcher {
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
        match Regex::new(&re) {
            Ok(r) => SpecMatcher::Pattern(r),
            Err(_) => SpecMatcher::Literal(paths::path_key(&full)),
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
        assert_eq!(
            incs,
            vec![format!("src{s}x.csproj"), format!("src{s}a{s}b{s}y.csproj")]
        );
        assert_eq!(m[1].recursive_dir, format!("a{s}b{s}"));

        let ex = SpecMatcher::new(&root, "src/a/**");
        let full = paths::full_path(&root, &incs[1]);
        assert!(ex.matches(&full, &paths::path_key(&full)));
    }
}
