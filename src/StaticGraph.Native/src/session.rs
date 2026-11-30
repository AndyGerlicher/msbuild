//! Sessions: a built graph whose per-node evaluations stay alive so a host can query them lazily (all properties,
//! any item type, targets/tasks, import paths, `ExpandString`, `EvaluateCondition`). This is what lets hosts run
//! MSBuild project predictors on native evaluations instead of re-evaluating with MSBuild.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::api::{run_core, GraphRequest, GraphResponse};
use crate::error::{ErrorKind, EvalError, Result};
use crate::escape::unescape;
use crate::evaluator::{EvalState, Shared};
use crate::graph::ProjectGraph;
use crate::sdk::HostSdkResolver;

pub struct Session {
    shared: Arc<Shared>,
    graph: Option<ProjectGraph>,
    queries: std::sync::atomic::AtomicUsize,
    items_us: std::sync::atomic::AtomicU64,
    items_by_type: std::sync::Mutex<std::collections::HashMap<String, u64>>,
    op_stats: std::sync::Mutex<std::collections::HashMap<String, (u64, u64, u64)>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Query {
    op: String,
    #[serde(default)]
    node: usize,
    #[serde(default)]
    item_type: String,
    #[serde(default)]
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TaskOut {
    name: String,
    condition: String,
    file: String,
    parameters: BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TargetOut {
    name: String,
    condition: String,
    depends_on_targets: String,
    before_targets: String,
    after_targets: String,
    file: String,
    tasks: Vec<TaskOut>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectOut<'a> {
    full_path: &'a str,
    properties: BTreeMap<String, String>,
    targets: Vec<TargetOut>,
    import_paths: &'a [String],
    default_targets: &'a [String],
    initial_targets: &'a [String],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ItemOut {
    include: String,
    defining_file: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    recursive_dir: String,
    metadata: BTreeMap<String, String>,
}

/// Task element attributes that are not task parameters (matches ProjectTaskInstance.Parameters).
const NON_PARAMETER_ATTRIBUTES: &[&str] = &["Condition", "ContinueOnError", "MSBuildRuntime", "MSBuildArchitecture"];

fn error_json(e: &EvalError) -> String {
    serde_json::json!({ "error": e }).to_string()
}

impl Session {
    /// Builds the graph (retaining evaluations). Returns the session (None on failure) and the graph response JSON.
    pub fn create(request: &str, host: Option<HostSdkResolver>) -> (Option<Session>, String) {
        if let Ok(path) = std::env::var("MSBUILD_STATIC_GRAPH_DUMP_REQUEST") {
            let _ = std::fs::write(path, request);
        }
        let req = match serde_json::from_str::<GraphRequest>(request) {
            Ok(r) => r,
            Err(e) => {
                let resp = GraphResponse {
                    error: Some(EvalError::new(ErrorKind::InvalidRequest, format!("Invalid request JSON: {e}"))),
                    ..Default::default()
                };
                return (None, serde_json::to_string(&resp).unwrap_or_default());
            }
        };
        match std::panic::catch_unwind(|| run_core(&req, host, true)) {
            Ok(Ok((resp, shared, graph))) => {
                let json = serde_json::to_string(&resp).unwrap_or_default();
                if resp.error.is_some() {
                    return (None, json);
                }
                (
                    Some(Session {
                        shared,
                        graph,
                        queries: Default::default(),
                        items_us: Default::default(),
                        items_by_type: Default::default(),
                        op_stats: Default::default(),
                    }),
                    json,
                )
            }
            Ok(Err(e)) => (None, serde_json::to_string(&GraphResponse { error: Some(e), ..Default::default() }).unwrap_or_default()),
            Err(_) => (
                None,
                serde_json::to_string(&GraphResponse {
                    error: Some(EvalError::new(ErrorKind::Internal, "panic during graph construction")),
                    ..Default::default()
                })
                .unwrap_or_default(),
            ),
        }
    }

    fn state(&self, node: usize) -> Result<(&str, &Arc<EvalState>)> {
        let n = self
            .graph
            .as_ref()
            .and_then(|g| g.nodes.get(node))
            .ok_or_else(|| EvalError::new(ErrorKind::InvalidRequest, format!("No node {node}")))?;
        let st = n.eval.state.as_ref().ok_or_else(|| EvalError::new(ErrorKind::Internal, "Evaluation state was not retained"))?;
        Ok((&n.eval.path, st))
    }

    /// Answers one JSON query; never panics.
    pub fn query(&self, query: &str) -> String {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.query_inner(query))) {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => error_json(&e),
            Err(_) => error_json(&EvalError::new(ErrorKind::Internal, "panic during query")),
        }
    }

    fn query_inner(&self, query: &str) -> Result<String> {
        let q: Query = serde_json::from_str(query).map_err(|e| EvalError::new(ErrorKind::InvalidRequest, format!("Invalid query: {e}")))?;
        if q.op == "stats" {
            use std::sync::atomic::Ordering::Relaxed;
            let slowest: Vec<(String, f64)> = {
                let m = self.items_by_type.lock().unwrap();
                let mut v: Vec<(String, f64)> = m.iter().map(|(k, us)| (k.clone(), *us as f64 / 1000.0)).collect();
                v.sort_by(|a, b| b.1.total_cmp(&a.1));
                v.truncate(8);
                v
            };
            return Ok(serde_json::json!({
                "queries": self.queries.load(Relaxed),
                "itemQueryMs": self.items_us.load(Relaxed) as f64 / 1000.0,
                "globMs": crate::glob::GLOB_US.load(Relaxed) as f64 / 1000.0,
                "globDirectoriesListed": crate::glob::GLOB_DIRS_LISTED.load(Relaxed),
                "slowestItemTypesMs": slowest,
                "itemPhasesMs": crate::evaluator::ITEM_OP_NAMES.iter().zip(crate::evaluator::ITEM_OP_US.iter()).map(|(n, us)| (n.to_string(), serde_json::json!(us.load(Relaxed) as f64 / 1000.0))).collect::<serde_json::Map<_, _>>(),
                "ops": self.op_stats.lock().unwrap().iter().map(|(k, (n, us, bytes))| (k.clone(), serde_json::json!({ "count": n, "ms": *us as f64 / 1000.0, "mb": *bytes as f64 / 1048576.0 }))).collect::<serde_json::Map<_, _>>(),
            })
            .to_string());
        }
        self.queries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t0 = std::time::Instant::now();
        let (path, st) = self.state(q.node)?;
        let env = &self.shared.fn_env;
        let json = match q.op.as_str() {
            "project" => {
                let properties = st.props.iter().map(|p| (p.name.to_string(), unescape(&p.value).into_owned())).collect();
                // Targets are large (every SDK target and task); value "noTargets" omits them (see the "target" op).
                let targets =
                    if q.value == "noTargets" { Vec::new() } else { st.targets.iter().map(|(n, d)| target_out(n.as_str(), d)).collect() };
                serde_json::to_string(&ProjectOut {
                    full_path: path,
                    properties,
                    targets,
                    import_paths: &st.import_paths,
                    default_targets: &st.default_targets,
                    initial_targets: &st.initial_targets,
                })
            }
            "target" => {
                let t = st
                    .targets
                    .iter()
                    .rev()
                    .find(|(n, _)| crate::ci::eq_ignore_case(n.as_str(), &q.value))
                    .map(|(n, d)| target_out(n.as_str(), d));
                serde_json::to_string(&serde_json::json!({ "target": t }))
            }
            "targets" => serde_json::to_string(
                &serde_json::json!({ "targets": st.targets.iter().map(|(n, d)| { let mut t = target_out(n.as_str(), d); if q.value == "headers" { t.tasks.clear(); } t }).collect::<Vec<_>>() }),
            ),
            "items" => {
                let t = std::time::Instant::now();
                let items = st.items(env, &q.item_type).map_err(|e| e.in_file(path))?;
                let us = t.elapsed().as_micros() as u64;
                self.items_us.fetch_add(us, std::sync::atomic::Ordering::Relaxed);
                *self.items_by_type.lock().unwrap().entry(crate::ci::lower(&q.item_type)).or_default() += us;
                let out: Vec<ItemOut> = items
                    .iter()
                    .map(|it| {
                        let mut metadata: BTreeMap<String, String> =
                            it.defaults.iter().flat_map(|d| d.iter()).map(|(k, v)| (k.to_string(), unescape(v).into_owned())).collect();
                        metadata.extend(it.metadata.iter().map(|(k, v)| (k.to_string(), unescape(v).into_owned())));
                        ItemOut {
                            include: it.evaluated_include(),
                            defining_file: it.defining_file.to_string(),
                            recursive_dir: it.recursive_dir.clone().unwrap_or_default(),
                            metadata,
                        }
                    })
                    .collect();
                serde_json::to_string(&serde_json::json!({ "items": out }))
            }
            "expand" => {
                serde_json::to_string(&serde_json::json!({ "value": st.expand_string(env, &q.value).map_err(|e| e.in_file(path))? }))
            }
            "condition" => {
                serde_json::to_string(&serde_json::json!({ "value": st.evaluate_condition(env, &q.value).map_err(|e| e.in_file(path))? }))
            }
            other => return Err(EvalError::new(ErrorKind::InvalidRequest, format!("Unknown query op '{other}'"))),
        };
        if let Ok(s) = &json {
            let mut m = self.op_stats.lock().unwrap();
            let e = m.entry(q.op.clone()).or_default();
            e.0 += 1;
            e.1 += t0.elapsed().as_micros() as u64;
            e.2 += s.len() as u64;
        }
        json.map_err(|e| EvalError::new(ErrorKind::Internal, e.to_string()))
    }
}

fn target_out(name: &str, def: &crate::evaluator::TargetDef) -> TargetOut {
    let el = &def.el;
    TargetOut {
        name: name.to_string(),
        condition: el.condition().to_string(),
        depends_on_targets: el.attr("DependsOnTargets").unwrap_or("").to_string(),
        before_targets: el.attr("BeforeTargets").unwrap_or("").to_string(),
        after_targets: el.attr("AfterTargets").unwrap_or("").to_string(),
        file: def.file.path.to_string(),
        tasks: el
            .children
            .iter()
            .filter(|c| !matches!(&*c.name, "PropertyGroup" | "ItemGroup" | "OnError"))
            .map(|t| TaskOut {
                name: t.name.to_string(),
                condition: t.condition().to_string(),
                file: def.file.path.to_string(),
                parameters: t
                    .attrs
                    .iter()
                    .filter(|(n, _)| !NON_PARAMETER_ATTRIBUTES.contains(&&**n))
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect(),
            })
            .collect(),
    }
}
