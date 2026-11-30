//! Static graph construction: a port of Microsoft.Build.Graph.GraphBuilder, ProjectInterpretation and
//! ProjectGraph.GetTargetLists, operating on native evaluations.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use crate::ci::{eq_ignore_case, lower};
use crate::error::{ErrorKind, EvalError, Result};
use crate::escape::escape;
use crate::evaluator::{evaluate, EvaluatedProject, ExtractSpec, Shared};
use crate::items::Item;
use crate::paths;
use crate::props::GlobalProps;

pub const PROJECT_REFERENCE: &str = "ProjectReference";
pub const PROJECT_REFERENCE_TARGETS: &str = "ProjectReferenceTargets";
pub const INNER_BUILD_REFERENCE: &str = "_ProjectSelfReference";
pub const TRANSITIVE_REFERENCE: &str = "_TransitiveProjectReference";
const DEFAULT_TARGETS_MARKER: &str = ".default";
const PRT_OR_DEFAULT_MARKER: &str = ".projectReferenceTargetsOrDefaultTargets";

const GRAPH_PROPERTIES: &[&str] = &[
    "InnerBuildProperty",
    "InnerBuildPropertyValues",
    "CurrentSolutionConfigurationContents",
    "EnableDynamicPlatformResolution",
    "Platform",
    "Platforms",
    "PlatformLookupTable",
    "ShouldUnsetParentConfigurationAndPlatform",
    "AddTransitiveProjectReferencesInStaticGraph",
    "UsingMicrosoftNETSdk",
    "DisableTransitiveProjectReferences",
    "TargetFramework",
    "TargetFrameworks",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ProjectType {
    OuterBuild,
    InnerBuild,
    NonMultitargeting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphMode {
    Partial,
    Full,
}

#[derive(Debug, Clone)]
pub struct EntryPoint {
    pub path: String,
    pub global_props: GlobalProps,
}

pub struct GraphOptions {
    pub entry_points: Vec<EntryPoint>,
    pub mode: GraphMode,
    /// None: don't compute target lists. Some(empty): default targets.
    pub entry_targets: Option<Vec<String>>,
    pub extra_properties: Vec<String>,
    pub extra_item_types: Vec<String>,
    pub parallelism: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfigKey {
    path_key: String,
    props: GlobalProps,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: String,
    pub props: GlobalProps,
}

impl Config {
    fn key(&self) -> ConfigKey {
        ConfigKey {
            path_key: paths::path_key(&self.path),
            props: self.props.clone(),
        }
    }
}

/// The item that produced an edge (ProjectReference, synthesized inner-build or transitive reference).
#[derive(Debug, Clone)]
pub struct EdgeItem {
    pub item_type: String,
    pub include: String,
    /// Unescaped `Targets` metadata ("" if not set).
    pub targets: String,
}

struct ReferenceInfo {
    config: Config,
    item: EdgeItem,
}

struct ParsedProject {
    config: Config,
    eval: Arc<EvaluatedProject>,
    project_type: ProjectType,
    references: Vec<ReferenceInfo>,
}

pub struct Node {
    pub config: Config,
    pub eval: Arc<EvaluatedProject>,
    pub project_type: ProjectType,
    pub references: Vec<usize>,
    pub referencing: Vec<usize>,
}

pub struct ProjectGraph {
    pub nodes: Vec<Node>,
    pub edges: HashMap<(usize, usize), EdgeItem>,
    pub entry_points: Vec<usize>,
    pub roots: Vec<usize>,
    pub target_lists: Option<Vec<Vec<String>>>,
}

// ------------------------------------------------------------------------------------------------ helpers

fn valid_boolean_true(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "true" | "on" | "yes" | "!false" | "!off" | "!no"
    )
}

fn valid_boolean_false(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "false" | "off" | "no" | "!true" | "!on" | "!yes"
    )
}

/// `ConversionUtilities.ConvertStringToBool(s, nullOrWhitespaceIsFalse: true)`.
fn msbuild_string_is_true(s: &str) -> Result<bool> {
    if s.trim().is_empty() {
        return Ok(false);
    }
    if valid_boolean_true(s) {
        Ok(true)
    } else if valid_boolean_false(s) {
        Ok(false)
    } else {
        Err(EvalError::invalid(format!(
            "The string \"{s}\" cannot be converted to a boolean (true/false) value."
        )))
    }
}

/// `ExpressionShredder.SplitSemiColonSeparatedList`.
fn split_semicolon(s: &str) -> Vec<String> {
    s.split(';')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .collect()
}

/// `PropertyParser.GetTableWithEscaping` over a `;`-split (RemoveEmptyEntries) string.
fn split_property_pairs(syntax: &str, s: &str) -> Result<Vec<(String, String)>> {
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let mut list: Vec<(String, Vec<String>)> = Vec::new();
    for entry in s.split(';').filter(|e| !e.is_empty()) {
        match entry.find('=') {
            Some(eq) => {
                let name = entry[..eq].trim();
                if name.is_empty() {
                    return Err(EvalError::invalid(format!(
                        "MSB4177: Invalid property. \"{syntax}\" {s}"
                    )));
                }
                list.push((
                    name.to_string(),
                    vec![escape(entry[eq + 1..].trim()).into_owned()],
                ));
            }
            None => match list.last_mut() {
                Some(last) => last.1.push(escape(entry.trim()).into_owned()),
                None => {
                    return Err(EvalError::invalid(format!(
                        "MSB4177: Invalid property. \"{syntax}\" {s}"
                    )))
                }
            },
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in list {
        let joined = v.join(";");
        if let Some(e) = out.iter_mut().find(|(n, _)| eq_ignore_case(n, &k)) {
            e.1 = joined;
        } else {
            out.push((k, joined));
        }
    }
    Ok(out)
}

fn split_names(s: &str) -> Vec<String> {
    s.split(';')
        .filter(|x| !x.is_empty())
        .map(|x| x.to_string())
        .collect()
}

struct Parts {
    properties: Vec<(String, String)>,
    additional: Vec<(String, String)>,
    undefine: Vec<String>,
}

/// `PlatformNegotiation.GetNearestPlatform`.
#[allow(clippy::too_many_arguments)]
pub fn get_nearest_platform(
    override_value: &str,
    referenced_platform: &str,
    referenced_platforms: &str,
    referenced_lookup: &str,
    current_lookup: &str,
    current_platform: &str,
) -> String {
    fn table(s: &str) -> Option<Vec<(String, String)>> {
        if s.is_empty() {
            return None;
        }
        let mut t = Vec::new();
        for e in s.trim().split(';').filter(|e| !e.is_empty()) {
            let kv: Vec<&str> = e.trim().split('=').collect();
            if kv.len() != 2 || kv[0].is_empty() || kv[1].is_empty() {
                return None;
            }
            t.push((kv[0].to_string(), kv[1].to_string()));
        }
        Some(t)
    }
    fn lookup<'a>(t: &'a Option<Vec<(String, String)>>, k: &str) -> Option<&'a str> {
        t.as_ref()?
            .iter()
            .rev()
            .find(|(a, _)| eq_ignore_case(a, k))
            .map(|(_, v)| v.as_str())
    }

    let current_table = table(current_lookup);
    if referenced_platforms.is_empty() && referenced_platform.is_empty() {
        return String::new();
    }
    let ref_table = table(referenced_lookup);
    let platforms: Vec<&str> = referenced_platforms
        .split(';')
        .filter(|s| !s.is_empty())
        .collect();
    let contains = |p: &str| platforms.iter().any(|x| eq_ignore_case(x, p));

    let mut result = String::new();
    if !override_value.is_empty() {
        result = override_value.to_string();
    } else if !referenced_platform.is_empty()
        && eq_ignore_case(referenced_platform, current_platform)
    {
    } else if contains(current_platform) {
        result = current_platform.to_string();
    } else if let Some(v) = lookup(&ref_table, current_platform).filter(|v| contains(v)) {
        result = v.to_string();
    } else if let Some(v) = lookup(&current_table, current_platform).filter(|v| contains(v)) {
        result = v.to_string();
    } else if contains("AnyCPU") {
        result = "AnyCPU".to_string();
    }
    if !referenced_platform.is_empty() && eq_ignore_case(referenced_platform, &result) {
        result.clear();
    }
    result
}

/// Parsed `CurrentSolutionConfigurationContents`.
struct SolutionConfiguration {
    by_guid: HashMap<String, String>,
    by_path: HashMap<String, String>,
}

impl SolutionConfiguration {
    fn parse(xml: &str) -> Result<SolutionConfiguration> {
        let doc = roxmltree::Document::parse(xml)
            .map_err(|e| EvalError::invalid(format!("Invalid solution configuration: {e}")))?;
        let mut by_guid = HashMap::new();
        let mut by_path = HashMap::new();
        for n in doc
            .descendants()
            .filter(|n| n.has_tag_name("ProjectConfiguration"))
        {
            let text: String = n
                .children()
                .filter(|c| c.is_text())
                .map(|c| c.text().unwrap_or(""))
                .collect();
            if let Some(g) = n.attribute("Project") {
                by_guid.insert(lower(g), text.clone());
            }
            if let Some(p) = n.attribute("AbsolutePath") {
                by_path.insert(paths::path_key(&paths::normalize(p)), text);
            }
        }
        Ok(SolutionConfiguration { by_guid, by_path })
    }
}

// ------------------------------------------------------------------------------------------------ builder

struct Builder<'a> {
    shared: &'a Shared,
    mode: GraphMode,
    extract_props: Vec<String>,
    extract_items: Vec<String>,
    parsed: Mutex<HashMap<ConfigKey, Arc<ParsedProject>>>,
    visited: Mutex<HashSet<ConfigKey>>,
    error: Mutex<Option<EvalError>>,
    no_globals_cache: Mutex<HashMap<String, Arc<OnceLock<Result<Arc<EvaluatedProject>>>>>>,
}

impl<'a> Builder<'a> {
    fn eval(&self, path: &str, props: &GlobalProps) -> Result<Arc<EvaluatedProject>> {
        let spec = ExtractSpec {
            properties: &self.extract_props,
            item_types: &self.extract_items,
        };
        evaluate(self.shared, path, props, &spec).map(Arc::new)
    }

    /// Evaluation with no global properties (platform negotiation, Full-mode TargetFramework discovery), cached.
    fn eval_no_globals(&self, path: &str) -> Result<Arc<EvaluatedProject>> {
        let cell = self
            .no_globals_cache
            .lock()
            .unwrap()
            .entry(paths::path_key(path))
            .or_default()
            .clone();
        cell.get_or_init(|| self.eval(path, &GlobalProps::new()))
            .clone()
    }

    fn fail(&self, e: EvalError) {
        let mut g = self.error.lock().unwrap();
        if g.is_none() {
            *g = Some(e);
        }
    }

    fn discover<'s>(&'s self, cfg: Config, scope: &rayon::Scope<'s>) {
        if self.error.lock().unwrap().is_some() {
            return;
        }
        let key = cfg.key();
        if !self.visited.lock().unwrap().insert(key.clone()) {
            return;
        }
        match self.parse(cfg) {
            Ok(p) => {
                for r in &p.references {
                    let c = r.config.clone();
                    scope.spawn(move |s| self.discover(c, s));
                }
                self.parsed.lock().unwrap().insert(key, Arc::new(p));
            }
            Err(e) => self.fail(e),
        }
    }

    fn parse(&self, cfg: Config) -> Result<ParsedProject> {
        let eval = self.eval(&cfg.path, &cfg.props)?;
        let project_type = project_type(&eval);
        let references = self.get_references(&eval, project_type)?;
        for r in &references {
            if r.config.path.to_ascii_lowercase().ends_with(".sln")
                || r.config.path.to_ascii_lowercase().ends_with(".slnx")
            {
                return Err(EvalError::new(
                    ErrorKind::InvalidProject,
                    format!("MSB4263: Project \"{}\" has a reference to solution file \"{}\". Referencing solutions is not supported in static graph.", eval.path, r.config.path),
                ));
            }
        }
        Ok(ParsedProject {
            config: cfg,
            eval,
            project_type,
            references,
        })
    }

    fn get_references(
        &self,
        requester: &EvaluatedProject,
        ptype: ProjectType,
    ) -> Result<Vec<ReferenceInfo>> {
        let inner_prop_name = requester.prop("InnerBuildProperty").to_string();

        // (items, apply ProjectReference modifier, inner build property to undefine)
        let synthesized: Vec<Item>;
        let (items, use_pr_modifier, undefine_inner): (&[Item], bool, Option<&str>) = match ptype {
            ProjectType::OuterBuild => {
                let values = requester.prop(requester.prop("InnerBuildPropertyValues"));
                synthesized = split_semicolon(values)
                    .into_iter()
                    .map(|v| {
                        let mut it = Item::new(
                            escape(&requester.path).into_owned(),
                            requester.path.as_str().into(),
                            "".into(),
                            None,
                        );
                        it.set_metadata(
                            "Properties",
                            escape(&format!("{inner_prop_name}={v}")).into_owned(),
                        );
                        it
                    })
                    .collect();
                (&synthesized, false, None)
            }
            ProjectType::InnerBuild => (
                requester.items(PROJECT_REFERENCE),
                true,
                Some(inner_prop_name.as_str()),
            ),
            ProjectType::NonMultitargeting => (requester.items(PROJECT_REFERENCE), true, None),
        };
        let item_type = if ptype == ProjectType::OuterBuild {
            INNER_BUILD_REFERENCE
        } else {
            PROJECT_REFERENCE
        };

        let sln_xml = requester.prop("CurrentSolutionConfigurationContents");
        let solution = if sln_xml.trim().is_empty() {
            None
        } else {
            Some(SolutionConfiguration::parse(sln_xml)?)
        };
        let dynamic_platforms =
            valid_boolean_true(requester.prop("EnableDynamicPlatformResolution"));

        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if !item.metadata_value("ToolsVersion").is_empty() {
                return Err(EvalError::invalid(format!(
                    "MSB4250: ProjectGraph does not support ProjectReference items with the ToolsVersion metadata set. Found ProjectReference \"{}\" with ToolsVersion in file \"{}\"",
                    item.evaluated_include(),
                    requester.path
                )));
            }
            let ref_path = if ptype == ProjectType::OuterBuild {
                requester.path.clone()
            } else {
                item.full_path()
            };

            let mut props = global_properties_for_item(
                item,
                &requester.global_props,
                use_pr_modifier,
                undefine_inner,
            )?;

            let mut configuration_defined = false;
            if let Some(sln) = &solution {
                let guid = lower(&item.metadata_value("Project"));
                let found = sln
                    .by_guid
                    .get(&guid)
                    .or_else(|| sln.by_path.get(&paths::path_key(&ref_path)));
                match found {
                    Some(cfg) => {
                        let parts: Vec<&str> = cfg.split('|').collect();
                        props.set("Configuration", parts[0].to_string());
                        if parts.len() > 1 {
                            props.set("Platform", parts[1].to_string());
                        } else {
                            props.remove("Platform");
                        }
                        configuration_defined = true;
                    }
                    None => {
                        if !valid_boolean_false(
                            requester.prop("ShouldUnsetParentConfigurationAndPlatform"),
                        ) {
                            props.remove("Configuration");
                            props.remove("Platform");
                        } else {
                            configuration_defined = true;
                        }
                    }
                }
            }

            if dynamic_platforms && !configuration_defined && !item.has_metadata("SetPlatform") {
                let referenced = self.eval_no_globals(&ref_path)?;
                let selected = get_nearest_platform(
                    &item.metadata_value("OverridePlatformNegotiationValue"),
                    referenced.prop("Platform"),
                    referenced.prop("Platforms"),
                    referenced.prop("PlatformLookupTable"),
                    requester.prop("PlatformLookupTable"),
                    requester.prop("Platform"),
                );
                if selected.is_empty() {
                    props.remove("Platform");
                } else {
                    props.set("Platform", selected);
                }
            }

            let edge = EdgeItem {
                item_type: item_type.to_string(),
                include: item.evaluated_include(),
                targets: item.metadata_value("Targets"),
            };

            if self.mode == GraphMode::Full && item.has_metadata("SetTargetFramework") {
                let discovery = self.eval_no_globals(&ref_path)?;
                if !discovery.prop("TargetFrameworks").trim().is_empty()
                    || !discovery.prop("TargetFramework").trim().is_empty()
                {
                    props.remove("TargetFramework");
                }
            }

            out.push(ReferenceInfo {
                config: Config {
                    path: ref_path,
                    props,
                },
                item: edge,
            });
        }
        Ok(out)
    }
}

/// `ProjectInterpretation.GetGlobalPropertiesForItem` with the ProjectReference (and inner build) modifiers.
fn global_properties_for_item(
    item: &Item,
    requester: &GlobalProps,
    pr_modifier: bool,
    undefine_inner: Option<&str>,
) -> Result<GlobalProps> {
    let mut parts = Parts {
        properties: split_property_pairs("Properties", &item.metadata_value("Properties"))?,
        additional: split_property_pairs(
            "AdditionalProperties",
            &item.metadata_value("AdditionalProperties"),
        )?,
        undefine: split_names(&item.metadata_value("UndefineProperties")),
    };

    if pr_modifier {
        let to_remove = split_names(&item.metadata_value("GlobalPropertiesToRemove"));
        let mut undefine = parts.undefine.clone();
        undefine.extend(parts.undefine.iter().cloned());
        undefine.extend(to_remove);
        // Note: the managed modifier's `newUndefineProperties.Add("InnerBuildProperty")` discards its result, so
        // "InnerBuildProperty" is intentionally not undefined here either.
        if parts.properties.is_empty() {
            let c = item.metadata_value("SetConfiguration");
            let p = item.metadata_value("SetPlatform");
            let t = item.metadata_value("SetTargetFramework");
            if !c.is_empty() || !p.is_empty() || !t.is_empty() {
                parts.properties = split_property_pairs("Properties", &format!("{c};{p};{t}"))?;
            }
        }
        parts.undefine = undefine;
    }
    if let Some(inner) = undefine_inner {
        parts.undefine.push(inner.to_string());
    }

    let mut props = requester.clone();
    for (k, v) in parts.properties.into_iter().chain(parts.additional) {
        props.set(&k, v);
    }
    for u in parts.undefine {
        props.remove(&u);
    }
    Ok(props)
}

pub fn project_type(eval: &EvaluatedProject) -> ProjectType {
    let inner_value = eval.prop(eval.prop("InnerBuildProperty"));
    let inner_values = eval.prop(eval.prop("InnerBuildPropertyValues"));
    let is_inner = !inner_value.trim().is_empty();
    let is_outer = inner_value.trim().is_empty() && !inner_values.trim().is_empty();
    if is_outer {
        ProjectType::OuterBuild
    } else if is_inner {
        ProjectType::InnerBuild
    } else {
        ProjectType::NonMultitargeting
    }
}

// ------------------------------------------------------------------------------------------------ graph assembly

struct GraphState {
    references: Vec<Vec<usize>>,
    referencing: Vec<Vec<usize>>,
    edges: HashMap<(usize, usize), EdgeItem>,
}

impl GraphState {
    fn add_reference(
        &mut self,
        from: usize,
        to: usize,
        item: EdgeItem,
        default_targets: &[String],
    ) {
        if !self.references[from].contains(&to) {
            self.references[from].push(to);
        }
        if !self.referencing[to].contains(&from) {
            self.referencing[to].push(from);
        }
        match self.edges.get(&(from, to)) {
            None => {
                self.edges.insert((from, to), item);
            }
            Some(existing) => {
                let keep_new = eq_ignore_case(&existing.item_type, TRANSITIVE_REFERENCE)
                    && eq_ignore_case(&item.item_type, PROJECT_REFERENCE);
                let mut keep = if keep_new {
                    item.clone()
                } else {
                    existing.clone()
                };
                if !eq_ignore_case(&existing.targets, &item.targets) {
                    let eff = |t: &str| {
                        if t.trim().is_empty() {
                            default_targets.join(";")
                        } else {
                            t.to_string()
                        }
                    };
                    keep.targets = format!("{};{}", eff(&existing.targets), eff(&item.targets));
                }
                self.edges.insert((from, to), keep);
            }
        }
    }

    fn remove_reference(&mut self, from: usize, to: usize) {
        self.references[from].retain(|&x| x != to);
        self.referencing[to].retain(|&x| x != from);
        self.edges.remove(&(from, to));
    }
}

pub fn build_graph(shared: &Shared, opts: &GraphOptions) -> Result<ProjectGraph> {
    for ep in &opts.entry_points {
        let l = ep.path.to_ascii_lowercase();
        if l.ends_with(".sln") || l.ends_with(".slnx") || l.ends_with(".slnf") {
            return Err(EvalError::unsupported(
                "Solution entry points are not yet supported by the native graph builder",
            ));
        }
    }

    let mut extract_props: Vec<String> = GRAPH_PROPERTIES.iter().map(|s| s.to_string()).collect();
    extract_props.extend(opts.extra_properties.iter().cloned());
    let mut extract_items = vec![
        PROJECT_REFERENCE.to_string(),
        PROJECT_REFERENCE_TARGETS.to_string(),
    ];
    for t in &opts.extra_item_types {
        if !extract_items.iter().any(|x| eq_ignore_case(x, t)) {
            extract_items.push(t.clone());
        }
    }

    let builder = Builder {
        shared,
        mode: opts.mode,
        extract_props,
        extract_items,
        parsed: Mutex::new(HashMap::new()),
        visited: Mutex::new(HashSet::new()),
        error: Mutex::new(None),
        no_globals_cache: Mutex::new(HashMap::new()),
    };

    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let entry_configs: Vec<Config> = opts
        .entry_points
        .iter()
        .map(|ep| {
            let mut props = ep.global_props.clone();
            if !props.contains("IsGraphBuild") {
                props.set("IsGraphBuild", "true".to_string());
            }
            Config {
                path: paths::full_path(&cwd, &paths::fix_separators(&ep.path)),
                props,
            }
        })
        .collect();

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(opts.parallelism.max(1))
        .build()
        .map_err(|e| {
            EvalError::new(
                ErrorKind::Internal,
                format!("Failed to create thread pool: {e}"),
            )
        })?;
    pool.scope(|s| {
        for c in &entry_configs {
            let c = c.clone();
            let b = &builder;
            s.spawn(move |s| b.discover(c, s));
        }
    });

    if let Some(e) = builder.error.into_inner().unwrap() {
        return Err(e);
    }

    let parsed = builder.parsed.into_inner().unwrap();
    // Deterministic node order.
    let mut keys: Vec<&ConfigKey> = parsed.keys().collect();
    keys.sort_by(|a, b| {
        a.path_key.cmp(&b.path_key).then_with(|| {
            let sa: Vec<(String, &str)> = a.props.iter().map(|(k, v)| (lower(k), v)).collect();
            let sb: Vec<(String, &str)> = b.props.iter().map(|(k, v)| (lower(k), v)).collect();
            sa.cmp(&sb)
        })
    });
    let index: HashMap<ConfigKey, usize> = keys
        .iter()
        .enumerate()
        .map(|(i, k)| ((*k).clone(), i))
        .collect();
    let projects: Vec<Arc<ParsedProject>> = keys.iter().map(|k| parsed[*k].clone()).collect();
    let n = projects.len();

    let mut st = GraphState {
        references: vec![Vec::new(); n],
        referencing: vec![Vec::new(); n],
        edges: HashMap::new(),
    };

    // Direct + transitive edges.
    let mut transitive_cache: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, p) in projects.iter().enumerate() {
        let requires_transitive = requires_transitive(p)?;
        for r in &p.references {
            let target = index[&r.config.key()];
            st.add_reference(
                i,
                target,
                r.item.clone(),
                &projects[target].eval.default_targets,
            );
            if requires_transitive {
                let trans = transitive_refs(target, &projects, &index, &mut transitive_cache);
                for t in trans {
                    let item = EdgeItem {
                        item_type: TRANSITIVE_REFERENCE.into(),
                        include: r.config.path.clone(),
                        targets: String::new(),
                    };
                    st.add_reference(i, t, item, &projects[t].eval.default_targets);
                }
            }
        }
    }

    // AddInnerBuildEdges.
    for outer in 0..n {
        if projects[outer].project_type != ProjectType::OuterBuild
            || st.referencing[outer].is_empty()
        {
            continue;
        }
        let inners = st.references[outer].clone();
        let referencing = st.referencing[outer].clone();
        for &inner in &inners {
            for &r in &referencing {
                let new_edge = st.edges[&(r, outer)].clone();
                if st.references[r].contains(&inner) {
                    let existing = &st.edges[&(r, inner)];
                    if eq_ignore_case(&existing.item_type, TRANSITIVE_REFERENCE) {
                        st.remove_reference(r, inner);
                    }
                }
                st.add_reference(r, inner, new_edge, &projects[inner].eval.default_targets);
            }
        }
    }

    let entry_points: Vec<usize> = entry_configs.iter().map(|c| index[&c.key()]).collect();
    detect_cycles(&entry_points, &st.references, &projects)?;
    let roots: Vec<usize> = entry_points
        .iter()
        .copied()
        .filter(|&e| st.referencing[e].is_empty())
        .collect();

    let GraphState {
        references,
        referencing,
        edges,
    } = st;
    let nodes: Vec<Node> = projects
        .iter()
        .zip(references.into_iter().zip(referencing))
        .map(|(p, (refs, refd))| Node {
            config: p.config.clone(),
            eval: p.eval.clone(),
            project_type: p.project_type,
            references: refs,
            referencing: refd,
        })
        .collect();

    let mut graph = ProjectGraph {
        nodes,
        edges,
        entry_points,
        roots,
        target_lists: None,
    };
    if let Some(t) = &opts.entry_targets {
        graph.target_lists = Some(get_target_lists(&graph, t)?);
    }
    Ok(graph)
}

fn requires_transitive(p: &ParsedProject) -> Result<bool> {
    if p.project_type == ProjectType::OuterBuild {
        return Ok(false);
    }
    let e = &p.eval;
    if e.prop("AddTransitiveProjectReferencesInStaticGraph")
        .trim()
        .is_empty()
        && msbuild_string_is_true(e.prop("UsingMicrosoftNETSdk"))?
        && !msbuild_string_is_true(e.prop("DisableTransitiveProjectReferences"))?
    {
        return Ok(true);
    }
    msbuild_string_is_true(e.prop("AddTransitiveProjectReferencesInStaticGraph"))
}

/// `GetTransitiveProjectReferencesExcludingSelf`, insertion-ordered.
fn transitive_refs(
    node: usize,
    projects: &[Arc<ParsedProject>],
    index: &HashMap<ConfigKey, usize>,
    cache: &mut HashMap<usize, Vec<usize>>,
) -> Vec<usize> {
    if let Some(v) = cache.get(&node) {
        return v.clone();
    }
    // Insert early (incomplete) to terminate cycles, like the managed implementation.
    cache.insert(node, Vec::new());
    let mut result: Vec<usize> = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let p = &projects[node];
    for r in &p.references {
        let target = index[&r.config.key()];
        if !(p.project_type == ProjectType::OuterBuild
            && projects[target].project_type == ProjectType::InnerBuild)
            && seen.insert(target)
        {
            result.push(target);
        }
        for t in transitive_refs(target, projects, index, cache) {
            if seen.insert(t) {
                result.push(t);
            }
        }
    }
    cache.insert(node, result.clone());
    result
}

fn detect_cycles(
    entry_points: &[usize],
    refs: &[Vec<usize>],
    projects: &[Arc<ParsedProject>],
) -> Result<()> {
    #[derive(PartialEq, Clone, Copy)]
    enum S {
        InProcess,
        Processed,
    }
    let path = |i: usize| projects[i].eval.path.clone();
    let format = |cycle: &[String]| -> String {
        let mut s = String::from("\n");
        for (k, p) in cycle.iter().rev().enumerate() {
            s.push_str(p);
            if k != cycle.len() - 1 {
                s.push_str(" ->\n");
            }
        }
        s
    };
    fn visit(
        node: usize,
        refs: &[Vec<usize>],
        state: &mut HashMap<usize, S>,
        path: &dyn Fn(usize) -> String,
        format: &dyn Fn(&[String]) -> String,
    ) -> Result<Option<Vec<String>>> {
        state.insert(node, S::InProcess);
        for &r in &refs[node] {
            match state.get(&r) {
                Some(S::InProcess) => {
                    if r == node {
                        let msg = format(&[path(node), path(node)]);
                        return Err(EvalError::new(ErrorKind::CircularDependency, format!("MSB4251: There is a circular dependency involving the following projects: {msg}")));
                    }
                    return Ok(Some(vec![path(r)]));
                }
                Some(S::Processed) => {}
                None => {
                    if let Some(mut cycle) = visit(r, refs, state, path, format)? {
                        if eq_ignore_case(&cycle[0], &path(node)) {
                            cycle.push(path(r));
                            cycle.push(path(node));
                            let msg = format(&cycle);
                            return Err(EvalError::new(ErrorKind::CircularDependency, format!("MSB4251: There is a circular dependency involving the following projects: {msg}")));
                        }
                        cycle.push(path(r));
                        return Ok(Some(cycle));
                    }
                }
            }
        }
        state.insert(node, S::Processed);
        Ok(None)
    }
    let mut state: HashMap<usize, S> = HashMap::new();
    for &e in entry_points {
        if !state.contains_key(&e) {
            visit(e, refs, &mut state, &path, &format)?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------ target lists

struct TargetSpec {
    target: String,
    skip_if_nonexistent: bool,
}

fn targets_to_propagate(
    project: &EvaluatedProject,
    entry_targets: &[String],
) -> Result<(Vec<TargetSpec>, Vec<TargetSpec>)> {
    let mut outer = Vec::new();
    let mut inner = Vec::new();
    let prts = project.items(PROJECT_REFERENCE_TARGETS);
    for entry in entry_targets {
        for prt in prts {
            if eq_ignore_case(&prt.evaluated_include(), entry) {
                let skip = msbuild_string_is_true(&prt.metadata_value("SkipNonexistentTargets"))?;
                let is_outer = msbuild_string_is_true(&prt.metadata_value("OuterBuild"))?;
                let dest = if is_outer { &mut outer } else { &mut inner };
                for t in split_semicolon(&prt.metadata_value("Targets")) {
                    dest.push(TargetSpec {
                        target: t,
                        skip_if_nonexistent: skip,
                    });
                }
            }
        }
    }
    Ok((outer, inner))
}

fn expand_default_targets(
    targets: &[String],
    default_targets: &[String],
    edge: &EdgeItem,
) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let mut add = |t: &str, out: &mut Vec<String>| {
        if seen.insert(lower(t)) {
            out.push(t.to_string());
        }
    };
    for t in targets {
        if eq_ignore_case(t, DEFAULT_TARGETS_MARKER) {
            for d in default_targets {
                add(d, &mut out);
            }
        } else if eq_ignore_case(t, PRT_OR_DEFAULT_MARKER) {
            if edge.targets.is_empty() {
                for d in default_targets {
                    add(d, &mut out);
                }
            } else {
                for d in split_semicolon(&edge.targets) {
                    add(&d, &mut out);
                }
            }
        } else {
            add(t, &mut out);
        }
    }
    out
}

pub fn get_target_lists(
    graph: &ProjectGraph,
    entry_targets: &[String],
) -> Result<Vec<Vec<String>>> {
    if entry_targets.iter().any(|t| t.trim().is_empty()) {
        return Err(EvalError::new(
            ErrorKind::InvalidRequest,
            "Target names cannot be null or empty",
        ));
    }
    let n = graph.nodes.len();
    let mut lists: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut encountered: HashSet<(usize, Vec<String>)> = HashSet::new();
    let mut queue: VecDeque<(usize, Vec<String>)> = VecDeque::new();
    let enqueue = |node: usize,
                   targets: Vec<String>,
                   encountered: &mut HashSet<(usize, Vec<String>)>,
                   queue: &mut VecDeque<(usize, Vec<String>)>| {
        let key = (node, targets.iter().map(|t| lower(t)).collect::<Vec<_>>());
        if encountered.insert(key) {
            queue.push_back((node, targets));
        }
    };

    if entry_targets.is_empty() {
        for &e in &graph.entry_points {
            enqueue(
                e,
                graph.nodes[e].eval.default_targets.clone(),
                &mut encountered,
                &mut queue,
            );
        }
    } else {
        for t in entry_targets {
            for &e in &graph.entry_points {
                let targets = if eq_ignore_case(t, "Build") {
                    graph.nodes[e].eval.default_targets.clone()
                } else {
                    vec![t.clone()]
                };
                enqueue(e, targets, &mut encountered, &mut queue);
            }
        }
    }

    while let Some((node, requested)) = queue.pop_front() {
        lists[node].extend(requested.iter().cloned());
        let gnode = &graph.nodes[node];
        if gnode.references.is_empty() {
            continue;
        }
        let (outer, inner) = targets_to_propagate(&gnode.eval, &requested)?;
        for &r in &gnode.references {
            let rnode = &graph.nodes[r];
            let specs: Box<dyn Iterator<Item = &TargetSpec>> = match rnode.project_type {
                ProjectType::OuterBuild => Box::new(outer.iter()),
                _ => Box::new(outer.iter().chain(inner.iter())),
            };
            let applicable: Vec<String> = specs
                .filter(|s| !s.skip_if_nonexistent || rnode.eval.has_target(&s.target))
                .map(|s| s.target.clone())
                .collect();
            if applicable.is_empty() {
                continue;
            }
            let expanded = expand_default_targets(
                &applicable,
                &rnode.eval.default_targets,
                &graph.edges[&(node, r)],
            );
            enqueue(r, expanded, &mut encountered, &mut queue);
        }
    }

    for l in lists.iter_mut() {
        let mut seen = HashSet::new();
        l.retain(|t| seen.insert(lower(t)));
    }
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn property_pairs() {
        let p = split_property_pairs("Properties", "A=1;B= x ;C").unwrap();
        assert_eq!(
            p,
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "x;C".to_string())
            ]
        );
        assert!(split_property_pairs("Properties", "NoEquals").is_err());
        assert_eq!(
            split_property_pairs("P", ";;A=$(x)").unwrap()[0].1,
            "%24%28x%29"
        );
    }

    #[test]
    fn nearest_platform() {
        assert_eq!(
            get_nearest_platform("", "", "x64;AnyCPU", "", "", "x86"),
            "AnyCPU"
        );
        assert_eq!(
            get_nearest_platform("", "", "x64;x86", "", "", "x86"),
            "x86"
        );
        assert_eq!(
            get_nearest_platform("", "", "x64", "", "x86=x64", "x86"),
            "x64"
        );
        assert_eq!(get_nearest_platform("", "x86", "x86", "", "", "x86"), "");
    }
}
