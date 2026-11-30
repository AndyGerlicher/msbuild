//! JSON request/response API shared by the C ABI and the CLI.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::error::{ErrorKind, EvalError, Result};
use crate::escape::unescape;
use crate::evaluator::{is_per_project_reserved, is_valid_property_name, Shared};
use crate::functions::FnEnv;
use crate::graph::{build_graph, EntryPoint, GraphMode, GraphOptions, ProjectType};
use crate::paths;
use crate::props::GlobalProps;
use crate::sdk::{HostSdkResolver, SdkResolver};

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct EntryPointRequest {
    pub project_path: String,
    pub global_properties: Option<BTreeMap<String, String>>,
}

/// Describes the MSBuild installation/toolset to emulate.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ToolsetRequest {
    /// MSBuild bin directory (e.g. `<dotnet>/sdk/<version>`). Used to derive defaults for everything below.
    pub tools_path: Option<String>,
    pub extensions_path: Option<String>,
    pub sdks_path: Option<String>,
    pub msbuild_version: Option<String>,
    /// Explicit toolset (overridable) properties; replaces the derived defaults when present.
    pub properties: Option<BTreeMap<String, String>>,
    /// Explicit engine-reserved properties; replaces the derived defaults when present.
    pub reserved_properties: Option<BTreeMap<String, String>>,
    /// Environment variables to expose as properties. Defaults to the process environment.
    pub environment: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct GraphRequest {
    pub entry_points: Vec<EntryPointRequest>,
    /// Global properties applied to every entry point (entry point properties win).
    pub global_properties: BTreeMap<String, String>,
    /// Targets to compute per-node target lists for. Absent: default targets. Use `computeTargetLists: false` to skip.
    pub entry_targets: Option<Vec<String>>,
    pub compute_target_lists: Option<bool>,
    /// "Partial" (default) or "Full".
    pub graph_mode: Option<String>,
    pub max_degree_of_parallelism: Option<usize>,
    pub toolset: ToolsetRequest,
    pub nuget_packages_path: Option<String>,
    /// Additional MSBuildSDKsPath-style directories searched for `<Name>/Sdk`.
    pub sdks_paths: Vec<String>,
    /// Extra properties / item types to return for each node.
    pub properties_to_return: Vec<String>,
    pub item_types_to_return: Vec<String>,
    /// Item types whose items should include metadata in the response.
    pub include_item_metadata: Option<bool>,
    /// Target names to report as `existingTargets` on each node when the project defines them.
    pub targets_to_check: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemOut {
    pub include: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeOut {
    pub id: usize,
    pub project_path: String,
    pub global_properties: BTreeMap<String, String>,
    pub project_type: ProjectType,
    pub default_targets: Vec<String>,
    pub references: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub existing_targets: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub items: BTreeMap<String, Vec<ItemOut>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EdgeOut {
    pub from: usize,
    pub to: usize,
    pub item_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub targets: String,
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StatsOut {
    pub elapsed_ms: f64,
    pub evaluations: usize,
    pub files_parsed: usize,
    pub imports: usize,
    pub sdk_resolutions: usize,
    /// Cumulative across threads.
    pub sdk_resolve_ms: f64,
    pub xml_parse_ms: f64,
    pub pass1_ms: f64,
    pub pass2_ms: f64,
    pub items_ms: f64,
    pub fs_probes: usize,
}

#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GraphResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<EvalError>,
    pub nodes: Vec<NodeOut>,
    pub edges: Vec<EdgeOut>,
    pub entry_point_nodes: Vec<usize>,
    pub root_nodes: Vec<usize>,
    pub stats: StatsOut,
    /// Constructs that were approximated (not faithfully evaluated). Non-empty means results may differ from MSBuild.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub approximations: Vec<String>,
}

fn derive_toolset(
    req: &ToolsetRequest,
) -> (
    Vec<(String, String)>,
    Vec<(String, String)>,
    FnEnv,
    Vec<String>,
) {
    let tools = req
        .tools_path
        .clone()
        .unwrap_or_default()
        .trim_end_matches(paths::is_sep)
        .to_string();
    let extensions = req.extensions_path.clone().unwrap_or_else(|| tools.clone());
    let sdks = req
        .sdks_path
        .clone()
        .or_else(|| std::env::var("MSBuildSDKsPath").ok())
        .unwrap_or_else(|| {
            if tools.is_empty() {
                String::new()
            } else {
                paths::combine(&tools, "Sdks")
            }
        });
    let version = req
        .msbuild_version
        .clone()
        .unwrap_or_else(|| "18.0.0".to_string());
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    let toolset: Vec<(String, String)> = match &req.properties {
        Some(p) => p.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => {
            let mut v = vec![
                ("MSBuildExtensionsPath".to_string(), extensions.clone()),
                ("MSBuildExtensionsPath32".to_string(), extensions.clone()),
                ("MSBuildExtensionsPath64".to_string(), extensions.clone()),
                ("MSBuildSDKsPath".to_string(), sdks.clone()),
                (
                    "RoslynTargetsPath".to_string(),
                    if tools.is_empty() {
                        String::new()
                    } else {
                        paths::combine(&tools, "Roslyn")
                    },
                ),
                ("VisualStudioVersion".to_string(), "18.0".to_string()),
            ];
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                v.push((
                    "MSBuildUserExtensionsPath".to_string(),
                    paths::combine(&paths::combine(&local, "Microsoft"), "MSBuild"),
                ));
            }
            v
        }
    };

    let reserved: Vec<(String, String)> = match &req.reserved_properties {
        Some(p) => p.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => vec![
            ("MSBuildBinPath".to_string(), tools.clone()),
            ("MSBuildToolsPath".to_string(), tools.clone()),
            ("MSBuildToolsPath32".to_string(), tools.clone()),
            ("MSBuildToolsPath64".to_string(), tools.clone()),
            ("MSBuildToolsVersion".to_string(), "Current".to_string()),
            (
                "MSBuildToolsRoot".to_string(),
                paths::directory_name(&tools).unwrap_or("").to_string(),
            ),
            ("MSBuildRuntimeType".to_string(), "Core".to_string()),
            ("MSBuildVersion".to_string(), version.clone()),
            ("MSBuildAssemblyVersion".to_string(), "15.1.0.0".to_string()),
            ("MSBuildStartupDirectory".to_string(), cwd),
            ("MSBuildNodeCount".to_string(), "1".to_string()),
            (
                "MSBuildProgramFiles32".to_string(),
                std::env::var("ProgramFiles(x86)").unwrap_or_default(),
            ),
            ("MSBuildFrameworkToolsPath".to_string(), String::new()),
            ("MSBuildInteractive".to_string(), "false".to_string()),
        ],
    };

    let env_pairs: Vec<(String, String)> = match &req.environment {
        Some(e) => e.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => std::env::vars().collect(),
    };
    let reserved_names: Vec<String> = reserved
        .iter()
        .map(|(k, _)| k.to_ascii_lowercase())
        .collect();
    let mut normal: Vec<(String, String)> = env_pairs
        .into_iter()
        .filter(|(k, _)| {
            is_valid_property_name(k)
                && !is_per_project_reserved(k)
                && !reserved_names.contains(&k.to_ascii_lowercase())
        })
        .collect();
    normal.extend(toolset.iter().cloned());

    let sdks_effective = toolset
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("MSBuildSDKsPath"))
        .map(|(_, v)| unescape(v).into_owned())
        .unwrap_or(sdks);
    let tools_effective = reserved
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("MSBuildToolsPath"))
        .map(|(_, v)| unescape(v).into_owned())
        .unwrap_or(tools);
    let fn_env = FnEnv::new(tools_effective, extensions, sdks_effective.clone());
    let sdk_paths = if sdks_effective.is_empty() {
        Vec::new()
    } else {
        vec![sdks_effective]
    };
    (normal, reserved, fn_env, sdk_paths)
}

pub fn run(req: &GraphRequest) -> Result<GraphResponse> {
    run_with_host(req, None)
}

pub fn run_with_host(req: &GraphRequest, host: Option<HostSdkResolver>) -> Result<GraphResponse> {
    let start = Instant::now();
    if req.entry_points.is_empty() {
        // Matches ProjectGraph: no entry points is an empty graph.
        return Ok(GraphResponse::default());
    }
    let (normal, reserved, fn_env, mut sdk_paths) = derive_toolset(&req.toolset);
    crate::paths::clear_fs_cache();
    let probes_before = crate::paths::FS_PROBES.load(Ordering::Relaxed);
    sdk_paths.extend(req.sdks_paths.iter().cloned());
    let mut resolver = SdkResolver::new(sdk_paths, req.nuget_packages_path.clone());
    resolver.host = host;
    let shared = Shared::new(resolver, fn_env, normal, reserved);

    let entry_points = req
        .entry_points
        .iter()
        .map(|e| {
            let mut props = GlobalProps::from_pairs(
                req.global_properties
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone())),
            );
            if let Some(g) = &e.global_properties {
                for (k, v) in g {
                    props.set(k, v.clone());
                }
            }
            EntryPoint {
                path: e.project_path.clone(),
                global_props: props,
            }
        })
        .collect();

    let mode = match req.graph_mode.as_deref().map(|s| s.to_ascii_lowercase()) {
        None => GraphMode::Partial,
        Some(m) if m == "partial" => GraphMode::Partial,
        Some(m) if m == "full" => GraphMode::Full,
        Some(m) => {
            return Err(EvalError::new(
                ErrorKind::InvalidRequest,
                format!("Unknown graph mode '{m}'"),
            ))
        }
    };

    let entry_targets = if req.compute_target_lists == Some(false) {
        None
    } else {
        Some(req.entry_targets.clone().unwrap_or_default())
    };
    let parallelism = req.max_degree_of_parallelism.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    });

    let opts = GraphOptions {
        entry_points,
        mode,
        entry_targets,
        extra_properties: req.properties_to_return.clone(),
        extra_item_types: req.item_types_to_return.clone(),
        parallelism,
    };
    let graph = build_graph(&shared, &opts)?;

    let include_md = req.include_item_metadata.unwrap_or(true);
    let nodes =
        graph
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| NodeOut {
                id: i,
                project_path: n.eval.path.clone(),
                global_properties: n
                    .config
                    .props
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                project_type: n.project_type,
                default_targets: n.eval.default_targets.clone(),
                references: n.references.clone(),
                targets: graph.target_lists.as_ref().map(|t| t[i].clone()),
                existing_targets: req.targets_to_check.iter().filter(|t| n.eval.has_target(t)).cloned().collect(),
                properties: req
                    .properties_to_return
                    .iter()
                    .map(|p| (p.clone(), n.eval.prop(p).to_string()))
                    .collect(),
                items: req
                    .item_types_to_return
                    .iter()
                    .map(|t| {
                        let items =
                            n.eval
                                .items(t)
                                .iter()
                                .map(|it| ItemOut {
                                    include: it.evaluated_include(),
                                    metadata: if include_md {
                                        let mut m: BTreeMap<String, String> = it
                                            .defaults
                                            .iter()
                                            .flat_map(|d| d.iter())
                                            .map(|(k, v)| (k.to_string(), unescape(v).into_owned()))
                                            .collect();
                                        m.extend(it.metadata.iter().map(|(k, v)| {
                                            (k.to_string(), unescape(v).into_owned())
                                        }));
                                        m
                                    } else {
                                        BTreeMap::new()
                                    },
                                })
                                .collect();
                        (t.clone(), items)
                    })
                    .collect(),
            })
            .collect();

    let mut edges: Vec<EdgeOut> = graph
        .edges
        .iter()
        .map(|(&(from, to), e)| EdgeOut {
            from,
            to,
            item_type: e.item_type.clone(),
            targets: e.targets.clone(),
        })
        .collect();
    edges.sort_by_key(|e| (e.from, e.to));

    let approximations: Vec<String> = shared
        .fn_env
        .approximations
        .lock()
        .unwrap()
        .iter()
        .cloned()
        .collect();
    Ok(GraphResponse {
        error: None,
        nodes,
        edges,
        entry_point_nodes: graph.entry_points.clone(),
        root_nodes: graph.roots.clone(),
        stats: StatsOut {
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
            evaluations: shared.stats.evaluations.load(Ordering::Relaxed),
            files_parsed: shared.stats.files_parsed.load(Ordering::Relaxed),
            imports: shared.stats.imports.load(Ordering::Relaxed),
            sdk_resolutions: shared.sdk.resolutions.load(Ordering::Relaxed),
            sdk_resolve_ms: shared.sdk.resolve_us.load(Ordering::Relaxed) as f64 / 1000.0,
            xml_parse_ms: shared.stats.parse_us.load(Ordering::Relaxed) as f64 / 1000.0,
            pass1_ms: shared.stats.pass1_us.load(Ordering::Relaxed) as f64 / 1000.0,
            pass2_ms: shared.stats.pass2_us.load(Ordering::Relaxed) as f64 / 1000.0,
            items_ms: shared.stats.items_us.load(Ordering::Relaxed) as f64 / 1000.0,
            fs_probes: crate::paths::FS_PROBES.load(Ordering::Relaxed) - probes_before,
        },
        approximations,
    })
}

/// JSON in, JSON out. Never panics across the boundary (errors are reported in the `error` field).
pub fn run_json(request: &str) -> String {
    run_json_with_host(request, None)
}

pub fn run_json_with_host(request: &str, host: Option<HostSdkResolver>) -> String {
    // Diagnostics: capture the exact request a host sent, so it can be replayed with `msbuild-graph --request`.
    if let Ok(path) = std::env::var("MSBUILD_STATIC_GRAPH_DUMP_REQUEST") {
        let _ = std::fs::write(path, request);
    }
    let resp = match serde_json::from_str::<GraphRequest>(request) {
        Err(e) => GraphResponse {
            error: Some(EvalError::new(
                ErrorKind::InvalidRequest,
                format!("Invalid request JSON: {e}"),
            )),
            ..Default::default()
        },
        Ok(req) => match std::panic::catch_unwind(|| run_with_host(&req, host)) {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => GraphResponse {
                error: Some(e),
                ..Default::default()
            },
            Err(p) => {
                let msg = p
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_default();
                GraphResponse {
                    error: Some(EvalError::new(ErrorKind::Internal, format!("panic: {msg}"))),
                    ..Default::default()
                }
            }
        },
    };
    serde_json::to_string(&resp)
        .unwrap_or_else(|e| format!("{{\"error\":{{\"kind\":\"Internal\",\"message\":\"{e}\"}}}}"))
}
