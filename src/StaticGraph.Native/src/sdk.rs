//! MSBuild project SDK resolution, covering the resolvers that matter for static graph:
//!  * Host callback: the embedding process (MSBuild/QuickBuild) resolves with MSBuild's real resolvers
//!  * DefaultSdkResolver: `<MSBuildSDKsPath>/<Name>/Sdk`
//!  * NuGet SDK resolver: already-restored packages, version from the reference or global.json `msbuild-sdks`
//!  * .NET SDK workload locators: resolved to "no imports" unless present on disk (see docs)

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::Mutex;

use crate::error::{EvalError, Result};
use crate::paths;

#[derive(Debug, Clone, PartialEq)]
pub enum SdkResolution {
    /// Directories containing the SDK's Sdk.props/Sdk.targets (more than one for e.g. workload resolvers;
    /// none when the SDK resolved successfully but contributes no imports).
    Dirs(Vec<String>),
}

/// Host-provided SDK resolver. Returns NULL if the host can't resolve the SDK (the native resolvers are tried),
/// "" if it resolved to no imports, otherwise `;`-separated SDK directories. The returned string is owned by
/// the host and must stay valid until the graph build call returns.
pub type SdkResolveCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    name: *const c_char,
    version: *const c_char,
    project_dir: *const c_char,
) -> *const c_char;

#[derive(Clone, Copy)]
pub struct HostSdkResolver {
    pub callback: SdkResolveCallback,
    pub context: *mut c_void,
}

// SAFETY: the host promises the callback is thread-safe (documented in the C header).
unsafe impl Send for HostSdkResolver {}
unsafe impl Sync for HostSdkResolver {}

impl HostSdkResolver {
    fn resolve(&self, sdk: &SdkReference, project_dir: &str) -> Option<SdkResolution> {
        let name = CString::new(sdk.name.as_str()).ok()?;
        let version = CString::new(
            sdk.version
                .clone()
                .or_else(|| sdk.min_version.clone())
                .unwrap_or_default(),
        )
        .ok()?;
        let dir = CString::new(project_dir).ok()?;
        // SAFETY: arguments are valid NUL-terminated strings for the duration of the call.
        let r =
            unsafe { (self.callback)(self.context, name.as_ptr(), version.as_ptr(), dir.as_ptr()) };
        if r.is_null() {
            return None;
        }
        // SAFETY: host guarantees a valid NUL-terminated UTF-8 string.
        let s = unsafe { CStr::from_ptr(r) }.to_string_lossy().into_owned();
        Some(SdkResolution::Dirs(
            s.split(';')
                .map(|d| d.trim())
                .filter(|d| !d.is_empty())
                .map(|d| d.to_string())
                .collect(),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct SdkReference {
    pub name: String,
    pub version: Option<String>,
    pub min_version: Option<String>,
}

impl SdkReference {
    /// Parses `Name`, `Name/Version` or `Name/min=Version`.
    pub fn parse(s: &str) -> SdkReference {
        let s = s.trim();
        match s.split_once('/') {
            Some((n, v)) => {
                let v = v.trim();
                if let Some(min) = v.strip_prefix("min=") {
                    SdkReference {
                        name: n.trim().into(),
                        version: None,
                        min_version: Some(min.into()),
                    }
                } else {
                    SdkReference {
                        name: n.trim().into(),
                        version: Some(v.into()),
                        min_version: None,
                    }
                }
            }
            None => SdkReference {
                name: s.into(),
                version: None,
                min_version: None,
            },
        }
    }

    pub fn parse_list(s: &str) -> Vec<SdkReference> {
        s.split(';')
            .map(|x| x.trim())
            .filter(|x| !x.is_empty())
            .map(SdkReference::parse)
            .collect()
    }
}

pub struct SdkResolver {
    pub sdks_paths: Vec<String>,
    pub nuget_packages: Option<String>,
    global_json: Mutex<HashMap<String, Option<HashMap<String, String>>>>,
    global_json_paths: Mutex<HashMap<String, Option<String>>>,
    cache: Mutex<HashMap<String, std::sync::Arc<std::sync::OnceLock<Result<SdkResolution>>>>>,
    pub host: Option<HostSdkResolver>,
    pub resolutions: std::sync::atomic::AtomicUsize,
    pub resolve_us: std::sync::atomic::AtomicU64,
}

const WORKLOAD_LOCATORS: &[&str] = &[
    "Microsoft.NET.SDK.WorkloadAutoImportPropsLocator",
    "Microsoft.NET.SDK.WorkloadManifestTargetsLocator",
];

impl SdkResolver {
    pub fn new(sdks_paths: Vec<String>, nuget_packages: Option<String>) -> Self {
        let nuget_packages = nuget_packages
            .or_else(|| std::env::var("NUGET_PACKAGES").ok())
            .or_else(|| {
                let home =
                    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).ok()?;
                Some(paths::combine(&paths::combine(&home, ".nuget"), "packages"))
            });
        SdkResolver {
            sdks_paths,
            nuget_packages,
            global_json: Mutex::new(HashMap::new()),
            global_json_paths: Mutex::new(HashMap::new()),
            cache: Mutex::new(HashMap::new()),
            host: None,
            resolutions: Default::default(),
            resolve_us: Default::default(),
        }
    }

    pub fn resolve(&self, sdk: &SdkReference, project_dir: &str) -> Result<SdkResolution> {
        // SDK resolution depends on the SDK reference and the nearest global.json (which pins both the .NET SDK and
        // NuGet SDK versions), not on the individual project directory.
        let key = format!(
            "{}|{}|{}",
            crate::ci::lower(&sdk.name),
            sdk.version.as_deref().unwrap_or(""),
            self.nearest_global_json(project_dir).unwrap_or_default()
        );
        let cell = self.cache.lock().unwrap().entry(key).or_default().clone();
        // OnceLock: concurrent requests for the same SDK wait for a single resolution.
        cell.get_or_init(|| {
            let t = std::time::Instant::now();
            let r = self.resolve_uncached(sdk, project_dir);
            self.resolve_us.fetch_add(t.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
            self.resolutions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            r
        })
        .clone()
    }

    /// Path (lowercase) of the nearest global.json at or above `dir`, memoized per directory.
    fn nearest_global_json(&self, dir: &str) -> Option<String> {
        let key = crate::ci::lower(dir.trim_end_matches(paths::is_sep));
        if let Some(v) = self.global_json_paths.lock().unwrap().get(&key) {
            return v.clone();
        }
        let candidate = paths::combine(&key, "global.json");
        let result = if paths::file_exists(&candidate) {
            Some(candidate)
        } else {
            match paths::directory_name(&key) {
                Some(p) if p.len() < key.len() && !p.is_empty() => self.nearest_global_json(p),
                _ => None,
            }
        };
        self.global_json_paths.lock().unwrap().insert(key, result.clone());
        result
    }

    fn resolve_uncached(&self, sdk: &SdkReference, project_dir: &str) -> Result<SdkResolution> {
        if let Some(host) = &self.host {
            if let Some(r) = host.resolve(sdk, project_dir) {
                return Ok(r);
            }
        }

        for p in &self.sdks_paths {
            let dir = paths::combine(&paths::combine(p, &sdk.name), "Sdk");
            if paths::dir_exists(&dir) {
                return Ok(SdkResolution::Dirs(vec![dir]));
            }
        }

        let version = sdk
            .version
            .clone()
            .or_else(|| self.global_json_version(project_dir, &sdk.name));
        if let (Some(v), Some(root)) = (version.as_ref(), self.nuget_packages.as_ref()) {
            let dir = paths::combine(
                &paths::combine(
                    &paths::combine(root, &sdk.name.to_ascii_lowercase()),
                    &v.to_ascii_lowercase(),
                ),
                "Sdk",
            );
            if paths::dir_exists(&dir) {
                return Ok(SdkResolution::Dirs(vec![dir]));
            }
            return Err(EvalError::unsupported(format!(
                "SDK '{}/{}' is not restored in '{}'; the native evaluator does not restore NuGet SDKs",
                sdk.name, v, root
            )));
        }

        if WORKLOAD_LOCATORS
            .iter()
            .any(|w| w.eq_ignore_ascii_case(&sdk.name))
        {
            return Ok(SdkResolution::Dirs(Vec::new()));
        }

        Err(EvalError::invalid(format!(
            "Could not resolve SDK \"{}\".",
            sdk.name
        )))
    }

    fn global_json_version(&self, project_dir: &str, name: &str) -> Option<String> {
        let sdks = self.global_json_sdks(project_dir)?;
        sdks.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    }

    fn global_json_sdks(&self, start: &str) -> Option<HashMap<String, String>> {
        let key = crate::ci::lower(start);
        if let Some(v) = self.global_json.lock().unwrap().get(&key) {
            return v.clone();
        }
        let mut dir = start.to_string();
        let found = loop {
            let candidate = paths::combine(&dir, "global.json");
            if paths::file_exists(&candidate) {
                break Some(candidate);
            }
            match paths::directory_name(dir.trim_end_matches(paths::is_sep)) {
                Some(p) if p.len() < dir.trim_end_matches(paths::is_sep).len() && !p.is_empty() => {
                    dir = p.to_string()
                }
                _ => break None,
            }
        };
        let result = found.and_then(|f| {
            let text = std::fs::read_to_string(f).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let sdks = v.get("msbuild-sdks")?.as_object()?;
            Some(
                sdks.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect(),
            )
        });
        self.global_json.lock().unwrap().insert(key, result.clone());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_references() {
        let r = SdkReference::parse("Microsoft.Build.Traversal/4.1.0");
        assert_eq!(r.name, "Microsoft.Build.Traversal");
        assert_eq!(r.version.as_deref(), Some("4.1.0"));
        assert_eq!(SdkReference::parse_list("A; B/min=1.0").len(), 2);
    }
}
