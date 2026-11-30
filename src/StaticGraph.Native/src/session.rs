//! Sessions: a built graph whose per-node evaluations stay alive so a host can query them lazily (all properties,
//! any item type, targets/tasks, import paths, `ExpandString`, `EvaluateCondition`). This is what lets hosts run
//! MSBuild project predictors on native evaluations instead of re-evaluating with MSBuild.
//!
//! Queries and responses are protobuf messages (`proto/static_graph.proto`): hosts issue hundreds of thousands of
//! small queries, and large responses (items, targets) intern repeated strings such as file paths.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use crate::api::{run_core, GraphRequest, GraphResponse};
use crate::error::{ErrorKind, EvalError, Result};
use crate::escape::unescape;
use crate::evaluator::{EvalState, Shared, TargetDef};
use crate::graph::ProjectGraph;
use crate::proto::{self, query_response::Result as Answer, QueryKind, StringTable};
use crate::sdk::HostSdkResolver;

pub struct Session {
    shared: Arc<Shared>,
    graph: Option<ProjectGraph>,
    queries: AtomicUsize,
    items_us: AtomicU64,
    items_by_type: Mutex<std::collections::HashMap<String, u64>>,
    /// Per query kind: (count, microseconds).
    op_stats: Mutex<std::collections::HashMap<&'static str, (u64, u64)>>,
}

/// Task element attributes that are not task parameters (matches ProjectTaskInstance.Parameters).
const NON_PARAMETER_ATTRIBUTES: &[&str] = &["Condition", "ContinueOnError", "MSBuildRuntime", "MSBuildArchitecture"];

impl Session {
    /// Builds the graph (retaining evaluations). Returns the session (None on failure) and the graph response.
    pub fn create(req: &GraphRequest, host: Option<HostSdkResolver>) -> (Option<Session>, GraphResponse) {
        if let Ok(path) = std::env::var("MSBUILD_STATIC_GRAPH_DUMP_REQUEST") {
            let _ = std::fs::write(path, serde_json::to_string_pretty(req).unwrap_or_default());
        }
        match std::panic::catch_unwind(|| run_core(req, host, true)) {
            Ok(Ok((resp, shared, graph))) => {
                if resp.error.is_some() {
                    return (None, resp);
                }
                let session = Session {
                    shared,
                    graph,
                    queries: Default::default(),
                    items_us: Default::default(),
                    items_by_type: Default::default(),
                    op_stats: Default::default(),
                };
                (Some(session), resp)
            }
            Ok(Err(e)) => (None, GraphResponse { error: Some(e), ..Default::default() }),
            Err(_) => (
                None,
                GraphResponse { error: Some(EvalError::new(ErrorKind::Internal, "panic during graph construction")), ..Default::default() },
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

    /// Answers one query; never panics (errors are returned as `QueryResponse.error`).
    pub fn query(&self, q: &proto::Query) -> proto::QueryResponse {
        let result = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.query_inner(q))) {
            Ok(Ok(a)) => a,
            Ok(Err(e)) => Answer::Error((&e).into()),
            Err(_) => Answer::Error((&EvalError::new(ErrorKind::Internal, "panic during query")).into()),
        };
        proto::QueryResponse { result: Some(result) }
    }

    fn query_inner(&self, q: &proto::Query) -> Result<Answer> {
        let kind = QueryKind::try_from(q.kind).unwrap_or(QueryKind::Unspecified);
        if kind == QueryKind::Stats {
            return Ok(Answer::Value(self.stats_json()));
        }
        self.queries.fetch_add(1, Relaxed);
        let t0 = std::time::Instant::now();
        let (path, st) = self.state(q.node as usize)?;
        let env = &self.shared.fn_env;
        let (name, answer) = match kind {
            QueryKind::Project => (
                "project",
                Answer::Project(proto::Project {
                    full_path: path.to_string(),
                    properties: st.props.iter().map(|p| (p.name.to_string(), unescape(&p.value).into_owned())).collect(),
                    import_paths: st.import_paths.clone(),
                    default_targets: st.default_targets.clone(),
                    initial_targets: st.initial_targets.clone(),
                }),
            ),
            QueryKind::Target => {
                let mut files = StringTable::default();
                // Last definition wins.
                let target = st
                    .targets
                    .iter()
                    .rev()
                    .find(|(n, _)| crate::ci::eq_ignore_case(n.as_str(), &q.value))
                    .map(|(n, d)| target_message(n.as_str(), d, &mut files, None));
                ("target", Answer::Target(proto::TargetLookup { found: target.is_some(), target, files: files.into_strings() }))
            }
            QueryKind::TargetHeaders => {
                let (mut files, mut names) = (StringTable::default(), StringTable::default());
                let targets = st.targets.iter().map(|(n, d)| target_message(n.as_str(), d, &mut files, Some(&mut names))).collect();
                ("targetHeaders", Answer::Targets(proto::TargetList { targets, files: files.into_strings(), names: names.into_strings() }))
            }
            QueryKind::Items => {
                let t = std::time::Instant::now();
                let items = st.items(env, &q.item_type).map_err(|e| e.in_file(path))?;
                let us = t.elapsed().as_micros() as u64;
                self.items_us.fetch_add(us, Relaxed);
                *self.items_by_type.lock().unwrap().entry(crate::ci::lower(&q.item_type)).or_default() += us;
                ("items", Answer::Items(item_list(&items)))
            }
            QueryKind::Expand => ("expand", Answer::Value(st.expand_string(env, &q.value).map_err(|e| e.in_file(path))?)),
            QueryKind::Condition => ("condition", Answer::Condition(st.evaluate_condition(env, &q.value).map_err(|e| e.in_file(path))?)),
            QueryKind::Unspecified | QueryKind::Stats => {
                return Err(EvalError::new(ErrorKind::InvalidRequest, format!("Unknown query kind {}", q.kind)))
            }
        };
        let mut m = self.op_stats.lock().unwrap();
        let e = m.entry(name).or_default();
        e.0 += 1;
        e.1 += t0.elapsed().as_micros() as u64;
        Ok(answer)
    }

    fn stats_json(&self) -> String {
        let slowest: Vec<(String, f64)> = {
            let m = self.items_by_type.lock().unwrap();
            let mut v: Vec<(String, f64)> = m.iter().map(|(k, us)| (k.clone(), *us as f64 / 1000.0)).collect();
            v.sort_by(|a, b| b.1.total_cmp(&a.1));
            v.truncate(8);
            v
        };
        let phases: serde_json::Map<String, serde_json::Value> = crate::evaluator::ITEM_OP_NAMES
            .iter()
            .zip(crate::evaluator::ITEM_OP_US.iter())
            .map(|(n, us)| (n.to_string(), serde_json::json!(us.load(Relaxed) as f64 / 1000.0)))
            .collect();
        let ops: serde_json::Map<String, serde_json::Value> = self
            .op_stats
            .lock()
            .unwrap()
            .iter()
            .map(|(k, (n, us))| (k.to_string(), serde_json::json!({ "count": n, "ms": *us as f64 / 1000.0 })))
            .collect();
        serde_json::json!({
            "queries": self.queries.load(Relaxed),
            "itemQueryMs": self.items_us.load(Relaxed) as f64 / 1000.0,
            "globMs": crate::glob::GLOB_US.load(Relaxed) as f64 / 1000.0,
            "globDirectoriesListed": crate::glob::GLOB_DIRS_LISTED.load(Relaxed),
            "slowestItemTypesMs": slowest,
            "itemPhasesMs": phases,
            "ops": ops,
        })
        .to_string()
    }
}

/// A target message: with `header_names`, task names only (interned there); otherwise full tasks.
fn target_message(name: &str, def: &TargetDef, files: &mut StringTable, header_names: Option<&mut StringTable>) -> proto::Target {
    let el = &def.el;
    let task_elements = el.children.iter().filter(|c| !matches!(&*c.name, "PropertyGroup" | "ItemGroup" | "OnError"));
    let (tasks, task_names) = if let Some(names) = header_names {
        (Vec::new(), task_elements.map(|t| names.intern(&t.name)).collect())
    } else {
        let tasks = task_elements
            .map(|t| proto::Task {
                name: t.name.to_string(),
                condition: t.condition().to_string(),
                parameters: t
                    .attrs
                    .iter()
                    .filter(|(n, _)| !NON_PARAMETER_ATTRIBUTES.contains(&&**n))
                    .map(|(n, v)| (n.to_string(), v.to_string()))
                    .collect(),
            })
            .collect();
        (tasks, Vec::new())
    };
    proto::Target {
        name: name.to_string(),
        condition: el.condition().to_string(),
        depends_on_targets: el.attr("DependsOnTargets").unwrap_or("").to_string(),
        before_targets: el.attr("BeforeTargets").unwrap_or("").to_string(),
        after_targets: el.attr("AfterTargets").unwrap_or("").to_string(),
        file: files.intern(&def.file.path),
        tasks,
        task_names,
    }
}

fn item_list(items: &[crate::items::Item]) -> proto::ItemList {
    let mut names = StringTable::default();
    let mut files = StringTable::default();
    let items = items
        .iter()
        .map(|it| {
            // Item definition defaults, overridden by direct metadata.
            let mut metadata: BTreeMap<&str, &str> = it.defaults.iter().flat_map(|d| d.iter()).map(|(k, v)| (&**k, v.as_str())).collect();
            metadata.extend(it.metadata.iter().map(|(k, v)| (&**k, v.as_str())));
            proto::Item {
                include: it.evaluated_include(),
                defining_file: files.intern(&it.defining_file),
                recursive_dir: it.recursive_dir.clone().unwrap_or_default(),
                metadata_names: metadata.keys().map(|k| names.intern(k)).collect(),
                metadata_values: metadata.values().map(|v| unescape(v).into_owned()).collect(),
            }
        })
        .collect();
    proto::ItemList { items, names: names.into_strings(), files: files.into_strings() }
}
