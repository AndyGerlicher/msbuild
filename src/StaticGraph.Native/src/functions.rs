//! Property functions: `[MSBuild]::...` intrinsics, the allow-listed BCL statics, and string/version instance
//! methods. Anything not implemented returns `ErrorKind::Unsupported` so callers can fall back to MSBuild.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{EvalError, Result};
use crate::escape::{escape, unescape};
use crate::frameworks;
use crate::paths;

/// Process-wide inputs to property functions (toolset locations etc.).
#[derive(Debug, Default)]
pub struct FnEnv {
    pub tools_path: String,
    pub extensions_path: String,
    pub sdks_path: String,
    /// Functions that were approximated rather than faithfully implemented (reported as warnings).
    pub approximations: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl FnEnv {
    pub fn new(tools_path: String, extensions_path: String, sdks_path: String) -> Self {
        FnEnv {
            tools_path,
            extensions_path,
            sdks_path,
            approximations: Default::default(),
        }
    }

    fn approximate(&self, f: &str) {
        let mut a = self.approximations.lock().unwrap();
        if !a.contains(f) {
            a.insert(f.to_string());
        }
    }
}

pub struct CallCtx<'a> {
    pub env: &'a FnEnv,
    pub project_dir: &'a str,
    pub this_file_dir: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Str(String),
    Bool(bool),
    Int(i64),
    Dbl(f64),
    Char(char),
    Arr(Vec<String>),
    Ver(Vec<i64>),
    Match {
        success: bool,
        value: String,
        groups: Vec<String>,
    },
    Date(i64), // unix seconds (UTC)
    /// Already-final (unescaped) text that must not be re-escaped, e.g. `[MSBuild]::Unescape` results.
    Raw(String),
    Null,
}

impl Val {
    pub fn to_plain_string(&self) -> String {
        match self {
            Val::Str(s) | Val::Raw(s) => s.clone(),
            Val::Bool(b) => if *b { "True" } else { "False" }.to_string(),
            Val::Int(i) => i.to_string(),
            Val::Dbl(d) => format_double(*d),
            Val::Char(c) => c.to_string(),
            Val::Arr(a) => a.join(";"),
            Val::Ver(v) => v
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join("."),
            Val::Match { value, .. } => value.clone(),
            Val::Date(t) => format_date(*t, "M/d/yyyy h:mm:ss tt"),
            Val::Null => String::new(),
        }
    }

    /// Escaped string form for insertion into an expression result (function results are escaped by MSBuild).
    pub fn to_escaped_string(&self) -> String {
        match self {
            Val::Arr(a) => a
                .iter()
                .map(|s| escape(s).into_owned())
                .collect::<Vec<_>>()
                .join(";"),
            Val::Raw(s) => s.clone(),
            other => escape(&other.to_plain_string()).into_owned(),
        }
    }
}

fn format_double(d: f64) -> String {
    if d.is_nan() {
        return "NaN".into();
    }
    if d.is_infinite() {
        return if d > 0.0 { "∞".into() } else { "-∞".into() };
    }
    if d == d.trunc() && d.abs() < 1e15 {
        return format!("{}", d as i64);
    }
    format!("{}", d)
}

// ---------------------------------------------------------------- argument helpers

fn arg<'a>(args: Option<&'a [String]>, i: usize, f: &str) -> Result<&'a str> {
    args.and_then(|a| a.get(i))
        .map(|s| s.as_str())
        .ok_or_else(|| EvalError::invalid(format!("Missing argument {i} for {f}")))
}

fn opt_arg<'a>(args: Option<&'a [String]>, i: usize) -> Option<&'a str> {
    args.and_then(|a| a.get(i)).map(|s| s.as_str())
}

fn nargs(args: Option<&[String]>) -> usize {
    args.map(|a| a.len()).unwrap_or(0)
}

pub fn parse_int(s: &str) -> Option<i64> {
    let t = s.trim();
    t.parse::<i64>().ok()
}

fn arg_int(args: Option<&[String]>, i: usize, f: &str) -> Result<i64> {
    let s = arg(args, i, f)?;
    parse_int(s)
        .ok_or_else(|| EvalError::invalid(format!("Argument \"{s}\" of {f} is not an integer")))
}

fn arg_num(args: Option<&[String]>, i: usize, f: &str) -> Result<Num> {
    let s = arg(args, i, f)?;
    if let Some(v) = parse_int(s) {
        return Ok(Num::I(v));
    }
    s.trim()
        .parse::<f64>()
        .map(Num::D)
        .map_err(|_| EvalError::invalid(format!("Argument \"{s}\" of {f} is not a number")))
}

#[derive(Clone, Copy)]
enum Num {
    I(i64),
    D(f64),
}

impl Num {
    fn f(self) -> f64 {
        match self {
            Num::I(i) => i as f64,
            Num::D(d) => d,
        }
    }
}

fn arith(
    args: Option<&[String]>,
    f: &str,
    op: fn(i64, i64) -> Option<i64>,
    opd: fn(f64, f64) -> f64,
) -> Result<Val> {
    let a = arg_num(args, 0, f)?;
    let b = arg_num(args, 1, f)?;
    match (a, b) {
        (Num::I(x), Num::I(y)) => op(x, y)
            .map(Val::Int)
            .ok_or_else(|| EvalError::invalid(format!("Arithmetic error in {f}"))),
        _ => Ok(Val::Dbl(opd(a.f(), b.f()))),
    }
}

fn ignore_case_arg(args: Option<&[String]>, i: usize) -> bool {
    opt_arg(args, i).is_some_and(|s| s.to_ascii_lowercase().contains("ignorecase"))
}

/// Lenient version parsing used by `[MSBuild]::Version*` (SimpleVersion): optional leading v, stops at the first
/// non-version character (e.g. "-preview").
pub fn parse_simple_version(s: &str) -> Option<[i64; 4]> {
    let t = s.trim();
    let t = t.strip_prefix(['v', 'V']).unwrap_or(t);
    let end = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let t = &t[..end];
    if t.is_empty() {
        return None;
    }
    let mut v = [0i64; 4];
    for (i, p) in t.split('.').enumerate() {
        if i >= 4 {
            return None;
        }
        if p.is_empty() {
            return None;
        }
        v[i] = p.parse().ok()?;
    }
    Some(v)
}

/// Strict `System.Version.Parse`.
pub fn parse_system_version(s: &str) -> Option<Vec<i64>> {
    let parts: Vec<&str> = s.trim().split('.').collect();
    if parts.len() < 2 || parts.len() > 4 {
        return None;
    }
    parts
        .iter()
        .map(|p| p.trim().parse::<i64>().ok().filter(|v| *v >= 0))
        .collect()
}

fn version_cmp(args: Option<&[String]>, f: &str) -> Result<std::cmp::Ordering> {
    let a = arg(args, 0, f)?;
    let b = arg(args, 1, f)?;
    let va = parse_simple_version(a).ok_or_else(|| {
        EvalError::invalid(format!(
            "Version string \"{a}\" was not in a correct format"
        ))
    })?;
    let vb = parse_simple_version(b).ok_or_else(|| {
        EvalError::invalid(format!(
            "Version string \"{b}\" was not in a correct format"
        ))
    })?;
    Ok(va.cmp(&vb))
}

fn os_platform_matches(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    match n.as_str() {
        "windows" => cfg!(windows),
        "linux" => cfg!(target_os = "linux"),
        "osx" | "macos" => cfg!(target_os = "macos"),
        "freebsd" => cfg!(target_os = "freebsd"),
        _ => false,
    }
}

fn arch_name() -> &'static str {
    if cfg!(target_arch = "x86_64") {
        "X64"
    } else if cfg!(target_arch = "aarch64") {
        "Arm64"
    } else if cfg!(target_arch = "x86") {
        "X86"
    } else {
        "Arm"
    }
}

fn rid() -> String {
    let os = if cfg!(windows) {
        "win"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    format!("{}-{}", os, arch_name().to_ascii_lowercase())
}

/// MSBuild's legacy `StableStringHash` (CommunicationsUtilities.GetHashCode) over UTF-16 code units.
pub fn stable_string_hash(s: &str) -> i32 {
    let mut chars: Vec<u16> = s.encode_utf16().collect();
    // Reads past the end hit the string's null terminator (and we pad to complete the last int).
    chars.push(0);
    chars.push(0);
    chars.push(0);
    let mut hash1: i32 = (5381i32 << 16).wrapping_add(5381);
    let mut hash2: i32 = hash1;
    let mut len = s.encode_utf16().count() as i64;
    let mut idx = 0usize;
    let read = |i: usize| -> i32 { (chars[i] as u32 | ((chars[i + 1] as u32) << 16)) as i32 };
    while len > 0 {
        hash1 = (hash1
            .wrapping_shl(5)
            .wrapping_add(hash1)
            .wrapping_add(hash1 >> 27))
            ^ read(idx);
        if len <= 2 {
            break;
        }
        hash2 = (hash2
            .wrapping_shl(5)
            .wrapping_add(hash2)
            .wrapping_add(hash2 >> 27))
            ^ read(idx + 2);
        idx += 4;
        len -= 4;
    }
    hash1.wrapping_add(hash2.wrapping_mul(1566083941))
}

fn get_directory_name_of_file_above(start: &str, file: &str) -> String {
    let mut dir = paths::normalize(start);
    loop {
        if paths::file_exists(&paths::combine(&dir, file)) {
            return dir.trim_end_matches(paths::is_sep).to_string();
        }
        match paths::directory_name(dir.trim_end_matches(paths::is_sep)) {
            Some(parent)
                if parent.len() < dir.trim_end_matches(paths::is_sep).len()
                    && !parent.is_empty() =>
            {
                dir = parent.to_string()
            }
            _ => return String::new(),
        }
    }
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn civil(t: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (
        y,
        m,
        d,
        (secs / 3600) as u32,
        ((secs % 3600) / 60) as u32,
        (secs % 60) as u32,
    )
}

fn format_date(t: i64, fmt: &str) -> String {
    let (y, mo, d, h, mi, s) = civil(t);
    let mut out = String::new();
    let b: Vec<char> = fmt.chars().collect();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let mut n = 1;
        while i + n < b.len() && b[i + n] == c {
            n += 1;
        }
        match c {
            'y' => out.push_str(&if n <= 2 {
                format!("{:02}", y % 100)
            } else {
                format!("{:0width$}", y, width = n)
            }),
            'M' => out.push_str(&if n == 1 {
                mo.to_string()
            } else {
                format!("{:02}", mo)
            }),
            'd' => out.push_str(&if n == 1 {
                d.to_string()
            } else {
                format!("{:02}", d)
            }),
            'H' => out.push_str(&if n == 1 {
                h.to_string()
            } else {
                format!("{:02}", h)
            }),
            'h' => {
                let hh = if h % 12 == 0 { 12 } else { h % 12 };
                out.push_str(&if n == 1 {
                    hh.to_string()
                } else {
                    format!("{:02}", hh)
                })
            }
            'm' => out.push_str(&if n == 1 {
                mi.to_string()
            } else {
                format!("{:02}", mi)
            }),
            's' => out.push_str(&if n == 1 {
                s.to_string()
            } else {
                format!("{:02}", s)
            }),
            't' => out.push_str(if h < 12 { "AM" } else { "PM" }),
            other => {
                for _ in 0..n {
                    out.push(other);
                }
            }
        }
        i += n;
    }
    out
}

fn special_folder(name: &str) -> String {
    let n = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    match n.as_str() {
        "userprofile" => {
            if cfg!(windows) {
                env("USERPROFILE")
            } else {
                env("HOME")
            }
        }
        "programfiles" => env("ProgramFiles"),
        "programfilesx86" => env("ProgramFiles(x86)"),
        "commonprogramfiles" => env("CommonProgramFiles"),
        "commonprogramfilesx86" => env("CommonProgramFiles(x86)"),
        "applicationdata" => env("APPDATA"),
        "localapplicationdata" => env("LOCALAPPDATA"),
        "commonapplicationdata" => env("ProgramData"),
        "windows" => env("windir"),
        "system" => format!("{}\\System32", env("windir")),
        _ => String::new(),
    }
}

/// Normalizes `[System.IO.Path]` / `[System.IO.Path, mscorlib]` etc. to a lowercase type name.
fn normalize_type(t: &str) -> String {
    let t = t.split(',').next().unwrap_or(t).trim();
    let l = t.to_ascii_lowercase();
    match l.as_str() {
        "msbuild" | "microsoft.build.evaluation.intrinsicfunctions" => "msbuild".into(),
        _ => l
            .strip_prefix("system.")
            .map(|s| s.to_string())
            .unwrap_or(l),
    }
}

fn resolve(ctx: &CallCtx, p: &str) -> String {
    paths::full_path(ctx.project_dir, &paths::fix_separators(p))
}

pub fn call_static(
    ctx: &CallCtx,
    type_name: &str,
    method: &str,
    args: Option<&[String]>,
) -> Result<Val> {
    let ty = normalize_type(type_name);
    let m = method.to_ascii_lowercase();
    let f = format!("[{type_name}]::{method}");
    let unsupported = || {
        Err(EvalError::unsupported(format!(
            "Property function {f} is not supported by the native graph evaluator"
        )))
    };

    let r = match (ty.as_str(), m.as_str()) {
        // ------------------------------------------------ [MSBuild]
        ("msbuild", "add") => arith(args, &f, |a, b| a.checked_add(b), |a, b| a + b)?,
        ("msbuild", "subtract") => arith(args, &f, |a, b| a.checked_sub(b), |a, b| a - b)?,
        ("msbuild", "multiply") => arith(args, &f, |a, b| a.checked_mul(b), |a, b| a * b)?,
        ("msbuild", "divide") => arith(args, &f, |a, b| a.checked_div(b), |a, b| a / b)?,
        ("msbuild", "modulo") => arith(args, &f, |a, b| a.checked_rem(b), |a, b| a % b)?,
        ("msbuild", "bitwiseor") => Val::Int(arg_int(args, 0, &f)? | arg_int(args, 1, &f)?),
        ("msbuild", "bitwiseand") => Val::Int(arg_int(args, 0, &f)? & arg_int(args, 1, &f)?),
        ("msbuild", "bitwisexor") => Val::Int(arg_int(args, 0, &f)? ^ arg_int(args, 1, &f)?),
        ("msbuild", "bitwisenot") => Val::Int(!arg_int(args, 0, &f)?),
        ("msbuild", "escape") => Val::Str(escape(arg(args, 0, &f)?).into_owned()),
        // MSBuild special-cases Unescape: its result is inserted without re-escaping.
        ("msbuild", "unescape") => Val::Raw(unescape(arg(args, 0, &f)?).into_owned()),
        ("msbuild", "valueordefault") => {
            let a = arg(args, 0, &f)?;
            Val::Str(if a.is_empty() {
                opt_arg(args, 1).unwrap_or("").to_string()
            } else {
                a.to_string()
            })
        }
        ("msbuild", "ensuretrailingslash") => Val::Str(paths::ensure_trailing_slash(
            &paths::fix_separators(arg(args, 0, &f)?),
        )),
        ("msbuild", "normalizepath") | ("msbuild", "normalizedirectory") => {
            let parts = args.unwrap_or(&[]);
            let mut combined = String::new();
            for p in parts {
                combined = paths::combine(&combined, &paths::fix_separators(p));
            }
            let mut full = resolve(ctx, &combined);
            if m == "normalizedirectory" {
                full = paths::ensure_trailing_slash(&full);
            }
            Val::Str(full)
        }
        ("msbuild", "makerelative") => {
            Val::Str(paths::make_relative(arg(args, 0, &f)?, arg(args, 1, &f)?))
        }
        ("msbuild", "getdirectorynameoffileabove") => Val::Str(get_directory_name_of_file_above(
            &resolve(ctx, arg(args, 0, &f)?),
            arg(args, 1, &f)?,
        )),
        ("msbuild", "getpathoffileabove") => {
            let file = arg(args, 0, &f)?;
            let start = opt_arg(args, 1)
                .filter(|s| !s.is_empty())
                .map(|s| resolve(ctx, s))
                .unwrap_or_else(|| ctx.this_file_dir.to_string());
            let dir = get_directory_name_of_file_above(&start, file);
            Val::Str(if dir.is_empty() {
                dir
            } else {
                paths::combine(&dir, file)
            })
        }
        ("msbuild", "isosplatform") => Val::Bool(os_platform_matches(arg(args, 0, &f)?)),
        ("msbuild", "isosunixlike") => Val::Bool(!cfg!(windows)),
        ("msbuild", "isrunningfromvisualstudio") => Val::Bool(false),
        ("msbuild", "getvsinstallroot") => Val::Str(String::new()),
        ("msbuild", "getmsbuildextensionspath") => Val::Str(ctx.env.extensions_path.clone()),
        ("msbuild", "getmsbuildsdkspath") => Val::Str(ctx.env.sdks_path.clone()),
        ("msbuild", "gettoolsdirectory32")
        | ("msbuild", "gettoolsdirectory64")
        | ("msbuild", "getcurrenttoolsdirectory") => Val::Str(ctx.env.tools_path.clone()),
        ("msbuild", "getprogramfiles32") => {
            Val::Str(std::env::var("ProgramFiles(x86)").unwrap_or_default())
        }
        ("msbuild", "versionequals") => Val::Bool(version_cmp(args, &f)?.is_eq()),
        ("msbuild", "versionnotequals") => Val::Bool(!version_cmp(args, &f)?.is_eq()),
        ("msbuild", "versiongreaterthan") => Val::Bool(version_cmp(args, &f)?.is_gt()),
        ("msbuild", "versiongreaterthanorequals") => Val::Bool(version_cmp(args, &f)?.is_ge()),
        ("msbuild", "versionlessthan") => Val::Bool(version_cmp(args, &f)?.is_lt()),
        ("msbuild", "versionlessthanorequals") => Val::Bool(version_cmp(args, &f)?.is_le()),
        ("msbuild", "gettargetframeworkidentifier") => Val::Str(
            frameworks::parse(arg(args, 0, &f)?)
                .map(|fw| fw.identifier)
                .unwrap_or_else(|| "Unsupported".into()),
        ),
        ("msbuild", "gettargetframeworkversion") => {
            let parts = opt_arg(args, 1).and_then(parse_int).unwrap_or(2) as usize;
            Val::Str(
                frameworks::parse(arg(args, 0, &f)?)
                    .map(|fw| frameworks::format_version(&fw.version, parts))
                    .unwrap_or_else(|| "0.0".into()),
            )
        }
        ("msbuild", "gettargetplatformidentifier") => Val::Str(
            frameworks::parse(arg(args, 0, &f)?)
                .map(|fw| fw.platform)
                .unwrap_or_default(),
        ),
        ("msbuild", "gettargetplatformversion") => {
            let parts = opt_arg(args, 1).and_then(parse_int).unwrap_or(2) as usize;
            Val::Str(
                frameworks::parse(arg(args, 0, &f)?)
                    .map(|fw| frameworks::format_version(&fw.platform_version, parts))
                    .unwrap_or_else(|| frameworks::format_version(&[0; 4], parts)),
            )
        }
        ("msbuild", "istargetframeworkcompatible") => {
            match (
                frameworks::parse(arg(args, 0, &f)?),
                frameworks::parse(arg(args, 1, &f)?),
            ) {
                (Some(a), Some(b)) => Val::Bool(frameworks::is_compatible(&a, &b)),
                _ => Val::Bool(false),
            }
        }
        ("msbuild", "stablestringhash") => {
            if nargs(args) > 1 && !arg(args, 1, &f)?.eq_ignore_ascii_case("legacy") {
                return unsupported();
            }
            Val::Int(stable_string_hash(arg(args, 0, &f)?) as i64)
        }
        ("msbuild", "arefeaturesenabled") => {
            let wave = parse_simple_version(arg(args, 0, &f)?).unwrap_or([0; 4]);
            let disabled_from = std::env::var("MSBUILDDISABLEFEATURESFROMVERSION")
                .ok()
                .and_then(|v| parse_simple_version(&v));
            Val::Bool(disabled_from.is_none_or(|d| wave < d))
        }
        ("msbuild", "converttobase64") => Val::Str(base64_encode(arg(args, 0, &f)?.as_bytes())),
        ("msbuild", "convertfrombase64") => Val::Str(
            String::from_utf8_lossy(
                &base64_decode(arg(args, 0, &f)?)
                    .ok_or_else(|| EvalError::invalid("Invalid base64"))?,
            )
            .into_owned(),
        ),
        ("msbuild", "substringbyasciichars") => {
            let s: Vec<char> = arg(args, 0, &f)?.chars().collect();
            let start = arg_int(args, 1, &f)?.max(0) as usize;
            let len = arg_int(args, 2, &f)?.max(0) as usize;
            if start > s.len() {
                Val::Str(String::new())
            } else {
                let end = (start + len).min(s.len());
                Val::Str(
                    s[start..end]
                        .iter()
                        .map(|&c| if (' '..='~').contains(&c) && !"<>:\"/\\|?*".contains(c) { c } else { '_' })
                        .collect(),
                )
            }
        }
        ("msbuild", "getregistryvalue") | ("msbuild", "getregistryvaluefromview") => Val::Null,
        ("msbuild", "doestaskhostexist") => Val::Bool(true),
        ("msbuild", "isrunningfromvisualstudiodevenv") => Val::Bool(false),

        // ------------------------------------------------ System.String
        ("string", "isnullorempty") => Val::Bool(arg(args, 0, &f)?.is_empty()),
        ("string", "isnullorwhitespace") => Val::Bool(arg(args, 0, &f)?.trim().is_empty()),
        ("string", "copy") => Val::Str(arg(args, 0, &f)?.to_string()),
        ("string", "concat") => Val::Str(args.unwrap_or(&[]).concat()),
        ("string", "join") => {
            let sep = arg(args, 0, &f)?;
            Val::Str(args.unwrap_or(&[])[1..].join(sep))
        }
        ("string", "equals") => Val::Bool(arg(args, 0, &f)? == arg(args, 1, &f)?),
        ("string", "empty") => Val::Str(String::new()),
        ("string", "format") => {
            let fmt = arg(args, 0, &f)?;
            let mut s = fmt.to_string();
            for (i, a) in args.unwrap_or(&[]).iter().enumerate().skip(1) {
                s = s.replace(&format!("{{{}}}", i - 1), a);
            }
            if s.contains('{') {
                return unsupported();
            }
            Val::Str(s)
        }

        // ------------------------------------------------ System.IO.Path
        ("io.path", "combine") | ("io.path", "join") => {
            let mut combined = String::new();
            for p in args.unwrap_or(&[]) {
                combined = if m == "join" && !combined.is_empty() {
                    if combined.ends_with(paths::is_sep) || p.starts_with(paths::is_sep) {
                        format!("{combined}{p}")
                    } else {
                        format!("{combined}{}{p}", paths::SEP)
                    }
                } else {
                    paths::combine(&combined, p)
                };
            }
            Val::Str(combined)
        }
        ("io.path", "getfullpath") => Val::Str(resolve(ctx, arg(args, 0, &f)?)),
        ("io.path", "getdirectoryname") => {
            let p = arg(args, 0, &f)?;
            if p.is_empty() {
                Val::Null
            } else {
                let fixed = paths::fix_separators(p);
                Val::Str(
                    paths::directory_name(&fixed)
                        .map(|d| d.to_string())
                        .unwrap_or_default(),
                )
            }
        }
        ("io.path", "getfilename") => Val::Str(paths::file_name(arg(args, 0, &f)?).to_string()),
        ("io.path", "getfilenamewithoutextension") => {
            Val::Str(paths::file_name_without_extension(arg(args, 0, &f)?).to_string())
        }
        ("io.path", "getextension") => Val::Str(paths::extension(arg(args, 0, &f)?).to_string()),
        ("io.path", "hasextension") => Val::Bool(!paths::extension(arg(args, 0, &f)?).is_empty()),
        ("io.path", "ispathrooted") => Val::Bool(paths::is_rooted(arg(args, 0, &f)?)),
        ("io.path", "ispathfullyqualified") => {
            let p = arg(args, 0, &f)?;
            Val::Bool(
                paths::is_rooted(p)
                    && (!cfg!(windows)
                        || p.as_bytes().get(1) == Some(&b':')
                        || p.starts_with("\\\\")),
            )
        }
        ("io.path", "changeextension") => {
            let p = arg(args, 0, &f)?;
            let ext = arg(args, 1, &f)?;
            let cur = paths::extension(p);
            let base = &p[..p.len() - cur.len()];
            let ext = if ext.is_empty() || ext.starts_with('.') {
                ext.to_string()
            } else {
                format!(".{ext}")
            };
            Val::Str(format!("{base}{ext}"))
        }
        ("io.path", "getpathroot") => Val::Str(paths::path_root(arg(args, 0, &f)?).to_string()),
        ("io.path", "gettemppath") => Val::Str(paths::ensure_trailing_slash(
            &std::env::temp_dir().to_string_lossy(),
        )),
        ("io.path", "directoryseparatorchar") => Val::Char(paths::SEP),
        ("io.path", "altdirectoryseparatorchar") => Val::Char('/'),
        ("io.path", "pathseparator") => Val::Char(if cfg!(windows) { ';' } else { ':' }),
        ("io.path", "getrelativepath") => Val::Str(
            paths::make_relative(
                &resolve(ctx, arg(args, 0, &f)?),
                &resolve(ctx, arg(args, 1, &f)?),
            )
            .trim_end_matches(paths::is_sep)
            .to_string(),
        ),
        ("io.path", "trimendingdirectoryseparator") => {
            let p = arg(args, 0, &f)?;
            Val::Str(if p.len() > paths::path_root(p).len() {
                p.trim_end_matches(paths::is_sep).to_string()
            } else {
                p.to_string()
            })
        }

        // ------------------------------------------------ System.IO.File / Directory
        ("io.file", "exists") => Val::Bool({
            let p = arg(args, 0, &f)?;
            !p.is_empty() && paths::file_exists(&resolve(ctx, p))
        }),
        ("io.file", "readalltext") => Val::Str(
            std::fs::read_to_string(resolve(ctx, arg(args, 0, &f)?))
                .map_err(|e| EvalError::invalid(format!("{f}: {e}")))?,
        ),
        ("io.directory", "exists") => Val::Bool({
            let p = arg(args, 0, &f)?;
            !p.is_empty() && paths::dir_exists(&resolve(ctx, p))
        }),

        // ------------------------------------------------ System.Environment
        ("environment", "getenvironmentvariable") => match std::env::var(arg(args, 0, &f)?) {
            Ok(v) => Val::Str(v),
            Err(_) => Val::Null,
        },
        ("environment", "newline") => Val::Str(if cfg!(windows) { "\r\n" } else { "\n" }.into()),
        ("environment", "processorcount") => Val::Int(
            std::thread::available_parallelism()
                .map(|n| n.get() as i64)
                .unwrap_or(1),
        ),
        ("environment", "is64bitoperatingsystem") | ("environment", "is64bitprocess") => {
            Val::Bool(cfg!(target_pointer_width = "64"))
        }
        ("environment", "machinename") => Val::Str(
            std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_default(),
        ),
        ("environment", "username") => Val::Str(
            std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_default(),
        ),
        ("environment", "currentdirectory") => Val::Str(
            std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
        ("environment", "getfolderpath") => Val::Str(special_folder(arg(args, 0, &f)?)),

        // ------------------------------------------------ misc BCL
        ("version", "parse") => Val::Ver(
            parse_system_version(arg(args, 0, &f)?)
                .ok_or_else(|| EvalError::invalid(format!("{f}: invalid version")))?,
        ),
        ("text.regularexpressions.regex", "ismatch") => {
            Val::Bool(regex(arg(args, 1, &f)?, &f)?.is_match(arg(args, 0, &f)?))
        }
        ("text.regularexpressions.regex", "replace") => {
            let re = regex(arg(args, 1, &f)?, &f)?;
            Val::Str(
                re.replace_all(arg(args, 0, &f)?, arg(args, 2, &f)?)
                    .into_owned(),
            )
        }
        ("text.regularexpressions.regex", "match") => {
            let re = regex(arg(args, 1, &f)?, &f)?;
            match re.captures(arg(args, 0, &f)?) {
                Some(c) => Val::Match {
                    success: true,
                    value: c.get(0).map(|m| m.as_str().to_string()).unwrap_or_default(),
                    groups: c
                        .iter()
                        .map(|g| g.map(|m| m.as_str().to_string()).unwrap_or_default())
                        .collect(),
                },
                None => Val::Match {
                    success: false,
                    value: String::new(),
                    groups: vec![String::new()],
                },
            }
        }
        ("runtime.interopservices.runtimeinformation", "processarchitecture")
        | ("runtime.interopservices.runtimeinformation", "osarchitecture") => {
            Val::Str(arch_name().into())
        }
        ("runtime.interopservices.runtimeinformation", "runtimeidentifier") => Val::Str(rid()),
        ("runtime.interopservices.runtimeinformation", "osdescription") => {
            Val::Str(std::env::consts::OS.into())
        }
        ("runtime.interopservices.runtimeinformation", "isosplatform") => Val::Bool(
            os_platform_matches(arg(args, 0, &f)?.rsplit('.').next().unwrap_or("")),
        ),
        ("operatingsystem", "iswindows") => Val::Bool(cfg!(windows)),
        ("operatingsystem", "islinux") => Val::Bool(cfg!(target_os = "linux")),
        ("operatingsystem", "ismacos") => Val::Bool(cfg!(target_os = "macos")),
        ("operatingsystem", "isfreebsd") => Val::Bool(cfg!(target_os = "freebsd")),
        ("operatingsystem", "isosplatform") => Val::Bool(os_platform_matches(arg(args, 0, &f)?)),
        ("math", "max") | ("math", "min") => {
            let a = arg_num(args, 0, &f)?;
            let b = arg_num(args, 1, &f)?;
            match (a, b) {
                (Num::I(x), Num::I(y)) => Val::Int(if m == "max" { x.max(y) } else { x.min(y) }),
                _ => Val::Dbl(if m == "max" {
                    a.f().max(b.f())
                } else {
                    a.f().min(b.f())
                }),
            }
        }
        ("math", "abs") => match arg_num(args, 0, &f)? {
            Num::I(x) => Val::Int(x.abs()),
            Num::D(d) => Val::Dbl(d.abs()),
        },
        ("math", "floor") => Val::Dbl(arg_num(args, 0, &f)?.f().floor()),
        ("math", "ceiling") => Val::Dbl(arg_num(args, 0, &f)?.f().ceil()),
        ("int32", "parse") | ("int64", "parse") => Val::Int(arg_int(args, 0, &f)?),
        ("int32", "maxvalue") => Val::Int(i32::MAX as i64),
        ("int32", "minvalue") => Val::Int(i32::MIN as i64),
        ("double", "parse") => Val::Dbl(arg_num(args, 0, &f)?.f()),
        ("convert", "toint32") | ("convert", "toint64") => Val::Int(arg_int(args, 0, &f)?),
        ("convert", "tostring") => Val::Str(arg(args, 0, &f)?.to_string()),
        ("convert", "tochar") => Val::Char(
            arg(args, 0, &f)?
                .chars()
                .next()
                .ok_or_else(|| EvalError::invalid(format!("{f}: empty string")))?,
        ),
        ("datetimeoffset", "fromunixtimeseconds") => Val::Date(arg_int(args, 0, &f)?),
        ("guid", "newguid") => {
            let n = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            Val::Str(format!(
                "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
                (n >> 64) as u32 ^ n as u32,
                (n >> 16) as u16,
                n as u16 & 0xfff,
                (n >> 40) as u16 & 0xfff,
                n as u64 & 0xffff_ffff_ffff
            ))
        }
        ("datetime", "now") | ("datetime", "utcnow") => Val::Date(now_secs()),
        ("datetime", "today") => Val::Date(now_secs() / 86400 * 86400),
        ("stringcomparison", _) => Val::Str(method.to_string()),
        ("char", "isdigit") => Val::Bool(
            arg(args, 0, &f)?
                .chars()
                .nth(opt_arg(args, 1).and_then(parse_int).unwrap_or(0) as usize)
                .is_some_and(|c| c.is_ascii_digit()),
        ),
        // Windows SDK / reference assembly discovery: approximated as "not found". These feed SDK location
        // properties, not project references, so they don't affect graph shape in practice.
        ("microsoft.build.utilities.toollocationhelper", "getplatformsdklocation")
        | ("microsoft.build.utilities.toollocationhelper", "getplatformsdkdisplayname")
        | ("microsoft.build.utilities.toollocationhelper", "getpathtostandardlibraries")
        | ("microsoft.build.utilities.toollocationhelper", "getpathtoreferenceassemblies")
        | ("microsoft.build.utilities.toollocationhelper", "getlatestsdktargetplatformversion")
        | ("microsoft.build.utilities.toollocationhelper", "getplatformsdkpropsfilelocation")
        | ("microsoft.build.utilities.toollocationhelper", "getfoldersindirectory")
        | ("microsoft.build.utilities.toollocationhelper", "getpathtodotnetframeworksdk")
        | ("microsoft.build.utilities.toollocationhelper", "getpathtodotnetframework") => {
            ctx.env.approximate(&format!("[{type_name}]::{method}"));
            Val::Str(String::new())
        }
        _ => return unsupported(),
    };
    Ok(r)
}

fn regex(pattern: &str, f: &str) -> Result<regex::Regex> {
    regex::Regex::new(pattern).map_err(|e| {
        EvalError::unsupported(format!("{f}: regex not supported by native evaluator: {e}"))
    })
}

fn char_set(args: Option<&[String]>) -> Vec<char> {
    args.unwrap_or(&[]).iter().flat_map(|a| a.chars()).collect()
}

fn index_result(i: Option<usize>, s: &str) -> Val {
    // Convert byte index to UTF-16-ish char index (ASCII common case equal).
    Val::Int(i.map(|b| s[..b].chars().count() as i64).unwrap_or(-1))
}

fn char_index_to_byte(s: &str, ci: i64) -> Result<usize> {
    if ci < 0 {
        return Err(EvalError::invalid("Index was out of range"));
    }
    let mut count = 0;
    for (b, _) in s.char_indices() {
        if count == ci {
            return Ok(b);
        }
        count += 1;
    }
    if count == ci {
        return Ok(s.len());
    }
    Err(EvalError::invalid(format!(
        "Index {ci} was out of range for \"{s}\""
    )))
}

pub fn call_instance(
    ctx: &CallCtx,
    recv: Val,
    method: &str,
    args: Option<&[String]>,
) -> Result<Val> {
    let m = method.to_ascii_lowercase();
    let f = format!(".{method}");
    let unsupported = |what: &str| {
        Err(EvalError::unsupported(format!(
            "Property function {what}{f} is not supported by the native graph evaluator"
        )))
    };
    let _ = ctx;

    match recv {
        Val::Str(s) | Val::Raw(s) => string_method(s, &m, args, &f).or_else(|e| {
            if e.kind == crate::error::ErrorKind::Unsupported {
                unsupported("String")
            } else {
                Err(e)
            }
        }),
        Val::Ver(v) => match m.as_str() {
            "major" => Ok(Val::Int(v[0])),
            "minor" => Ok(Val::Int(*v.get(1).unwrap_or(&-1))),
            "build" => Ok(Val::Int(*v.get(2).unwrap_or(&-1))),
            "revision" => Ok(Val::Int(*v.get(3).unwrap_or(&-1))),
            "tostring" => {
                let n = opt_arg(args, 0)
                    .and_then(parse_int)
                    .map(|n| n as usize)
                    .unwrap_or(v.len());
                if n > v.len() {
                    return Err(EvalError::invalid(
                        "Version.ToString: field count too large",
                    ));
                }
                Ok(Val::Str(
                    v[..n]
                        .iter()
                        .map(|x| x.to_string())
                        .collect::<Vec<_>>()
                        .join("."),
                ))
            }
            "compareto" => {
                let other = parse_system_version(arg(args, 0, &f)?).unwrap_or_default();
                Ok(Val::Int(match v.cmp(&other) {
                    std::cmp::Ordering::Less => -1,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                }))
            }
            _ => unsupported("Version"),
        },
        Val::Match {
            success,
            value,
            groups,
        } => match m.as_str() {
            "groups" => Ok(Val::Arr(groups)),
            "success" => Ok(Val::Bool(success)),
            "value" | "tostring" => Ok(Val::Str(value)),
            _ => unsupported("Match"),
        },
        Val::Date(t) => match m.as_str() {
            "tostring" => Ok(Val::Str(format_date(
                t,
                opt_arg(args, 0).unwrap_or("M/d/yyyy h:mm:ss tt"),
            ))),
            "year" => Ok(Val::Int(civil(t).0)),
            "month" => Ok(Val::Int(civil(t).1 as i64)),
            "day" => Ok(Val::Int(civil(t).2 as i64)),
            "ticks" => Ok(Val::Int((t + 62_135_596_800) * 10_000_000)),
            "utcdatetime" | "datetime" | "touniversaltime" => Ok(Val::Date(t)),
            _ => unsupported("DateTime"),
        },
        Val::Arr(a) => match m.as_str() {
            "length" => Ok(Val::Int(a.len() as i64)),
            "getvalue" | "get_item" | "item" => Ok(Val::Str(
                a.get(arg_int(args, 0, &f)? as usize)
                    .cloned()
                    .unwrap_or_default(),
            )),
            "count" => Ok(Val::Int(a.len() as i64)),
            _ => unsupported("Array"),
        },
        other => {
            // Numbers, booleans, chars: support ToString/Equals/CompareTo through their string form.
            let s = other.to_plain_string();
            match m.as_str() {
                "tostring" => Ok(Val::Str(s)),
                "equals" => Ok(Val::Bool(crate::ci::eq_ignore_case(&s, arg(args, 0, &f)?))),
                _ => string_method(s, &m, args, &f),
            }
        }
    }
}

fn string_method(s: String, m: &str, args: Option<&[String]>, f: &str) -> Result<Val> {
    let n = nargs(args);
    Ok(match m {
        "length" => Val::Int(s.encode_utf16().count() as i64),
        "tostring" => Val::Str(s),
        "tolower" | "tolowerinvariant" => Val::Str(s.to_lowercase()),
        "toupper" | "toupperinvariant" => Val::Str(s.to_uppercase()),
        "trim" | "trimstart" | "trimend" => {
            let set = char_set(args);
            let pred = |c: char| {
                if set.is_empty() {
                    c.is_whitespace()
                } else {
                    set.contains(&c)
                }
            };
            Val::Str(match m {
                "trim" => s.trim_matches(pred).to_string(),
                "trimstart" => s.trim_start_matches(pred).to_string(),
                _ => s.trim_end_matches(pred).to_string(),
            })
        }
        "contains" | "startswith" | "endswith" | "equals" => {
            let x = arg(args, 0, f)?;
            let ic = ignore_case_arg(args, 1);
            let (a, b) = if ic {
                (crate::ci::lower(&s), crate::ci::lower(x))
            } else {
                (s.clone(), x.to_string())
            };
            Val::Bool(match m {
                "contains" => a.contains(&b),
                "startswith" => a.starts_with(&b),
                "endswith" => a.ends_with(&b),
                _ => a == b,
            })
        }
        "compareto" => Val::Int(match s.as_str().cmp(arg(args, 0, f)?) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }),
        "indexof" | "lastindexof" => {
            let x = arg(args, 0, f)?;
            let ic = ignore_case_arg(args, n.saturating_sub(1)) && n >= 2;
            let start = if n >= 2 && !ic {
                opt_arg(args, 1).and_then(parse_int)
            } else {
                None
            };
            let (hay, needle) = if ic {
                (crate::ci::lower(&s), crate::ci::lower(x))
            } else {
                (s.clone(), x.to_string())
            };
            if m == "indexof" {
                let from = match start {
                    Some(c) => char_index_to_byte(&hay, c)?,
                    None => 0,
                };
                index_result(hay[from..].find(&needle).map(|i| i + from), &hay)
            } else {
                index_result(hay.rfind(&needle), &hay)
            }
        }
        "indexofany" => {
            let set = arg(args, 0, f)?.chars().collect::<Vec<_>>();
            index_result(s.find(|c: char| set.contains(&c)), &s)
        }
        "substring" => {
            let start = char_index_to_byte(&s, arg_int(args, 0, f)?)?;
            if n >= 2 {
                let len = arg_int(args, 1, f)?;
                let rest = &s[start..];
                let end = char_index_to_byte(rest, len)?;
                Val::Str(rest[..end].to_string())
            } else {
                Val::Str(s[start..].to_string())
            }
        }
        "remove" => {
            let start = char_index_to_byte(&s, arg_int(args, 0, f)?)?;
            if n >= 2 {
                let rest = &s[start..];
                let end = char_index_to_byte(rest, arg_int(args, 1, f)?)?;
                Val::Str(format!("{}{}", &s[..start], &rest[end..]))
            } else {
                Val::Str(s[..start].to_string())
            }
        }
        "insert" => {
            let at = char_index_to_byte(&s, arg_int(args, 0, f)?)?;
            Val::Str(format!("{}{}{}", &s[..at], arg(args, 1, f)?, &s[at..]))
        }
        "replace" => {
            let a = arg(args, 0, f)?;
            if a.is_empty() {
                return Err(EvalError::invalid("String cannot be of zero length"));
            }
            Val::Str(s.replace(a, arg(args, 1, f)?))
        }
        "split" => {
            let set: Vec<char> = if n == 0 {
                vec![' ']
            } else {
                char_set(args.map(|a| &a[..1]))
            };
            let remove_empty = n >= 2
                && arg(args, n - 1, f)?
                    .to_ascii_lowercase()
                    .contains("removeemptyentries");
            Val::Arr(
                s.split(|c: char| set.contains(&c))
                    .filter(|p| !remove_empty || !p.is_empty())
                    .map(|p| p.to_string())
                    .collect(),
            )
        }
        "padleft" | "padright" => {
            let w = arg_int(args, 0, f)? as usize;
            let c = opt_arg(args, 1)
                .and_then(|x| x.chars().next())
                .unwrap_or(' ');
            let len = s.chars().count();
            let pad: String = std::iter::repeat_n(c, w.saturating_sub(len)).collect();
            Val::Str(if m == "padleft" { pad + &s } else { s + &pad })
        }
        "get_chars" | "chars" => {
            let i = arg_int(args, 0, f)?;
            Val::Char(
                s.chars()
                    .nth(i as usize)
                    .ok_or_else(|| EvalError::invalid("Index out of range"))?,
            )
        }
        // `Value` on a string: regex Group objects are represented as their string value.
        "normalize" | "value" => Val::Str(s),
        "toint32" | "toint64" => {
            Val::Int(parse_int(&s).ok_or_else(|| EvalError::invalid("Not an integer"))?)
        }
        _ => return Err(EvalError::unsupported(format!("String{f}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_hash_matches_msbuild() {
        // hash1 = hash2 = (5381 << 16) + 5381 for the empty string.
        let seed: i32 = (5381 << 16) + 5381;
        assert_eq!(
            stable_string_hash(""),
            seed.wrapping_add(seed.wrapping_mul(1566083941))
        );
    }

    #[test]
    fn simple_versions() {
        assert_eq!(parse_simple_version("v1.2.3-preview"), Some([1, 2, 3, 0]));
        assert_eq!(parse_simple_version("abc"), None);
    }

    #[test]
    fn date_format() {
        assert_eq!(format_date(0, "yyyy-MM-dd HH:mm:ss"), "1970-01-01 00:00:00");
    }
}
