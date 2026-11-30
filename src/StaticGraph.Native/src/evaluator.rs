//! Project evaluation, following MSBuild's pass structure:
//!   pass 0: environment, toolset, global and reserved properties
//!   pass 1: properties, imports (including SDK imports), Choose; records item definitions, items, targets
//!   pass 2: item definitions
//!   pass 3: items -- evaluated lazily, per item type, only for the types the caller needs (plus their dependencies).
//!
//! Lazy item evaluation is sound because properties never depend on items during evaluation, and an item operation
//! only observes other item types' state *at its position*, which `items_until` reproduces. This skips the most
//! expensive part of SDK-style evaluation for static graph purposes (Compile/None/Content globbing).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::ci::{ci_get, lower, CiMap, CiString};
use crate::condition::ConditionEvaluator;
use crate::error::{EvalError, Result};
use crate::escape::{escape, has_wildcards, unescape};
use crate::expander::{split_top_level, Expander, FileCtx, ItemLookup};
use crate::functions::FnEnv;
use crate::glob::{self, SpecMatcher, SpecSet};
use crate::items::{Item, MetadataList};
use crate::paths;
use crate::props::{GlobalProps, PropKind, PropTable};
use crate::sdk::{SdkReference, SdkResolution, SdkResolver};
use crate::xml::{self, Element, ProjectFile};

#[derive(Default)]
pub struct Stats {
    pub evaluations: AtomicUsize,
    pub files_parsed: AtomicUsize,
    pub imports: AtomicUsize,
    /// Cumulative (across threads) time per phase, in microseconds.
    pub parse_us: std::sync::atomic::AtomicU64,
    pub pass1_us: std::sync::atomic::AtomicU64,
    pub pass2_us: std::sync::atomic::AtomicU64,
    pub items_us: std::sync::atomic::AtomicU64,
}

fn add_elapsed(counter: &std::sync::atomic::AtomicU64, since: std::time::Instant) {
    counter.fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// State shared across all evaluations of one graph construction (thread-safe).
pub struct Shared {
    pub sdk: SdkResolver,
    pub fn_env: FnEnv,
    /// Environment-derived and toolset properties (overridable), escaped values.
    pub base_normal: Vec<(String, String)>,
    /// Engine-reserved properties (not overridable), escaped values.
    pub base_reserved: Vec<(String, String)>,
    xml_cache: Mutex<HashMap<String, Arc<std::sync::OnceLock<Result<Arc<ProjectFile>>>>>>,
    pub stats: Stats,
}

const PER_PROJECT_RESERVED: &[&str] = &[
    "MSBuildProjectDirectory",
    "MSBuildProjectDirectoryNoRoot",
    "MSBuildProjectFile",
    "MSBuildProjectExtension",
    "MSBuildProjectFullPath",
    "MSBuildProjectName",
    "MSBuildProjectDefaultTargets",
    "MSBuildThisFile",
    "MSBuildThisFileDirectory",
    "MSBuildThisFileDirectoryNoRoot",
    "MSBuildThisFileExtension",
    "MSBuildThisFileFullPath",
    "MSBuildThisFileName",
];

pub fn is_per_project_reserved(name: &str) -> bool {
    PER_PROJECT_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(name))
}

/// MSBuild property names must be valid XML element names; environment variables that aren't are skipped.
pub fn is_valid_property_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && (b[0].is_ascii_alphabetic() || b[0] == b'_')
        && b.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.')
}

impl Shared {
    pub fn new(sdk: SdkResolver, fn_env: FnEnv, base_normal: Vec<(String, String)>, base_reserved: Vec<(String, String)>) -> Self {
        Shared { sdk, fn_env, base_normal, base_reserved, xml_cache: Mutex::new(HashMap::new()), stats: Stats::default() }
    }

    pub fn load_xml(&self, path: &str) -> Result<Arc<ProjectFile>> {
        let key = paths::path_key(path);
        let cell = self.xml_cache.lock().unwrap().entry(key).or_default().clone();
        cell.get_or_init(|| {
            let tp = std::time::Instant::now();
            let r = xml::parse_file(path).map(Arc::new);
            add_elapsed(&self.stats.parse_us, tp);
            self.stats.files_parsed.fetch_add(1, Ordering::Relaxed);
            r
        })
        .clone()
    }
}

/// The result of an evaluation, reduced to what graph construction (and the caller) asked for.
#[derive(Debug, Clone)]
pub struct EvaluatedProject {
    pub path: String,
    pub global_props: GlobalProps,
    /// Unescaped values of the extracted properties.
    pub properties: CiMap<String>,
    pub items: CiMap<Vec<Item>>,
    pub targets: HashSet<CiString>,
    pub default_targets: Vec<String>,
    /// Full evaluation state, retained when requested (`ExtractSpec::retain`) so callers can query any property,
    /// item type, target, or expression later.
    pub state: Option<Arc<EvalState>>,
}

/// A target definition (last definition by name wins), with the file that defines it.
pub struct TargetDef {
    pub file: FileCtx,
    pub el: Arc<Element>,
}

/// Owned evaluation state after passes 0-2, sufficient to evaluate any item type lazily and to expand expressions.
pub struct EvalState {
    pub props: PropTable,
    pub project_dir: Arc<str>,
    pub project_file: FileCtx,
    item_ops: Vec<ItemOp>,
    defs: CiMap<Arc<MetadataList>>,
    ops_by_type: CiMap<Vec<usize>>,
    /// Item lists by (lowercase type, number of that type's operations applied). An item operation only sees other
    /// items as of its own position, so prefixes are deterministic and shared by all queries and nested references.
    items_cache: Mutex<HashMap<(String, usize), Arc<Vec<Item>>>>,
    /// Targets in definition order; later definitions of the same name replace earlier ones.
    pub targets: Vec<(CiString, TargetDef)>,
    pub import_paths: Vec<String>,
    pub default_targets: Vec<String>,
    pub initial_targets: Vec<String>,
}

impl std::fmt::Debug for EvalState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalState").field("project_file", &self.project_file.path).field("properties", &self.props.len()).finish()
    }
}

impl EvalState {
    /// Final items of a type (thread-safe, cached).
    pub fn items(&self, env: &FnEnv, item_type: &str) -> Result<Arc<Vec<Item>>> {
        ItemPass::new(self, env).items_until(item_type, usize::MAX)
    }

    /// `ProjectInstance.ExpandString`: properties and item lists, result unescaped.
    pub fn expand_string(&self, env: &FnEnv, s: &str) -> Result<String> {
        let pass = ItemPass::new(self, env);
        let lookup = AtOp { pass: &pass, limit: usize::MAX };
        let e = Expander {
            props: &self.props,
            file: &self.project_file,
            project_dir: &self.project_dir,
            items: Some(&lookup),
            item: None,
            env,
        };
        let expanded = e.expand_props(s)?;
        let expanded = if expanded.contains("@(") { std::borrow::Cow::Owned(e.expand_items_to_string(&expanded)?) } else { expanded };
        Ok(unescape(&expanded).into_owned())
    }

    /// `ProjectInstance.EvaluateCondition`: properties and item lists, relative to the project directory.
    pub fn evaluate_condition(&self, env: &FnEnv, condition: &str) -> Result<bool> {
        let pass = ItemPass::new(self, env);
        let lookup = AtOp { pass: &pass, limit: usize::MAX };
        let e = Expander {
            props: &self.props,
            file: &self.project_file,
            project_dir: &self.project_dir,
            items: Some(&lookup),
            item: None,
            env,
        };
        ConditionEvaluator { expander: &e, directory: &self.project_dir }.evaluate(condition)
    }
}

impl EvaluatedProject {
    pub fn prop(&self, name: &str) -> &str {
        ci_get(&self.properties, name).map(|s| s.as_str()).unwrap_or("")
    }

    pub fn items(&self, item_type: &str) -> &[Item] {
        ci_get(&self.items, item_type).map(|v| v.as_slice()).unwrap_or(&[])
    }

    pub fn has_target(&self, name: &str) -> bool {
        self.targets.contains(crate::ci::CiStr::new(name))
    }
}

/// What to extract from an evaluation.
pub struct ExtractSpec<'a> {
    pub properties: &'a [String],
    pub item_types: &'a [String],
    /// Keep the full evaluation state (see `EvaluatedProject::state`).
    pub retain: bool,
}

struct ItemOp {
    file: FileCtx,
    group: Arc<Element>,
    group_start: usize,
    el: Arc<Element>,
}

struct Evaluator<'s> {
    shared: &'s Shared,
    project_dir: Arc<str>,
    props: PropTable,
    treat_as_local: HashSet<String>,
    imported: HashSet<String>,
    item_ops: Vec<ItemOp>,
    item_def_groups: Vec<(FileCtx, Arc<Element>)>,
    targets: HashSet<CiString>,
    target_defs: Vec<(CiString, TargetDef)>,
    first_target: Option<String>,
    default_targets_raw: Option<(String, FileCtx)>,
    initial_targets_raw: Vec<(String, FileCtx)>,
    import_paths: Vec<String>,
    import_stack: Vec<String>,
}

pub fn evaluate(shared: &Shared, project_path: &str, global_props: &GlobalProps, extract: &ExtractSpec) -> Result<EvaluatedProject> {
    shared.stats.evaluations.fetch_add(1, Ordering::Relaxed);
    let project_path = paths::full_path(&cwd(), project_path);
    let pf = shared.load_xml(&project_path)?;
    let project_dir: Arc<str> = pf.dir.clone().into();

    let mut ev = Evaluator {
        shared,
        project_dir: project_dir.clone(),
        props: PropTable::with_capacity(1024),
        treat_as_local: HashSet::new(),
        imported: HashSet::new(),
        item_ops: Vec::new(),
        item_def_groups: Vec::new(),
        targets: HashSet::new(),
        target_defs: Vec::new(),
        first_target: None,
        default_targets_raw: None,
        initial_targets_raw: Vec::new(),
        import_paths: Vec::new(),
        import_stack: Vec::new(),
    };

    // ---- pass 0
    for (k, v) in &shared.base_normal {
        ev.props.set(k, v.clone(), PropKind::Normal);
    }
    for (k, v) in global_props.iter() {
        ev.props.set(k, v.to_string(), PropKind::Global);
    }
    for (k, v) in &shared.base_reserved {
        ev.props.set(k, v.clone(), PropKind::Reserved);
    }
    let dir_str: &str = &project_dir;
    let root_len = paths::path_root(dir_str).len();
    let reserved = [
        ("MSBuildProjectDirectory", dir_str.to_string()),
        ("MSBuildProjectDirectoryNoRoot", dir_str[root_len.min(dir_str.len())..].trim_start_matches(paths::is_sep).to_string()),
        ("MSBuildProjectFile", paths::file_name(&project_path).to_string()),
        ("MSBuildProjectExtension", paths::extension(&project_path).to_string()),
        ("MSBuildProjectFullPath", project_path.clone()),
        ("MSBuildProjectName", paths::file_name_without_extension(&project_path).to_string()),
        ("MSBuildProjectDefaultTargets", pf.root.attr("DefaultTargets").unwrap_or("").to_string()),
    ];
    for (k, v) in reserved {
        ev.props.set(k, escape(&v).into_owned(), PropKind::Reserved);
    }

    if let Some(tal) = pf.root.attr("TreatAsLocalProperty") {
        for n in tal.split(';').map(|s| s.trim()).filter(|s| !s.is_empty()) {
            ev.treat_as_local.insert(lower(n));
        }
    }

    // ---- pass 1
    let t1 = std::time::Instant::now();
    ev.imported.insert(paths::path_key(&project_path));
    let file = FileCtx::new(&project_path);
    ev.eval_project_file(&pf, &file).map_err(|e| e.in_file(&project_path))?;
    add_elapsed(&shared.stats.pass1_us, t1);

    // ---- pass 2
    let t2 = std::time::Instant::now();
    let defs = ev.eval_item_definitions().map_err(|e| e.in_file(&project_path))?;
    add_elapsed(&shared.stats.pass2_us, t2);

    // ---- extract properties (graph-required + requested + dynamically named inner build properties)
    let mut properties: CiMap<String> = HashMap::new();
    let mut names: Vec<String> = extract.properties.to_vec();
    for indirect in ["InnerBuildProperty", "InnerBuildPropertyValues"] {
        if let Some(p) = ev.props.get(indirect) {
            let n = unescape(&p.value).trim().to_string();
            if !n.is_empty() {
                names.push(n);
            }
        }
    }
    for n in names {
        let v = ev.props.get(&n).map(|p| unescape(&p.value).into_owned()).unwrap_or_default();
        properties.insert(CiString::new(&n), v);
    }

    // ---- default / initial targets
    let expand_targets = |raw: &str, f: &FileCtx, ev: &Evaluator| -> Result<Vec<String>> {
        let e = ev.expander(f, None);
        let s = e.expand_props(raw).map_err(|e| e.in_file(&project_path))?;
        Ok(unescape(&s).split(';').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect())
    };
    let default_targets = match &ev.default_targets_raw {
        Some((raw, f)) => expand_targets(raw, f, &ev)?,
        None => ev.first_target.iter().cloned().collect(),
    };
    let mut initial_targets = Vec::new();
    for (raw, f) in &ev.initial_targets_raw {
        initial_targets.extend(expand_targets(raw, f, &ev)?);
    }

    // ---- pass 3 (lazy)
    let t3 = std::time::Instant::now();
    let mut ops_by_type: CiMap<Vec<usize>> = HashMap::new();
    for (i, op) in ev.item_ops.iter().enumerate() {
        ops_by_type.entry(CiString::new(&op.el.name)).or_default().push(i);
    }
    let targets = std::mem::take(&mut ev.targets);
    let state = EvalState {
        props: std::mem::take(&mut ev.props),
        project_dir: project_dir.clone(),
        project_file: file,
        item_ops: std::mem::take(&mut ev.item_ops),
        defs,
        ops_by_type,
        items_cache: Mutex::new(HashMap::new()),
        targets: std::mem::take(&mut ev.target_defs),
        import_paths: std::mem::take(&mut ev.import_paths),
        default_targets: default_targets.clone(),
        initial_targets,
    };
    let mut items: CiMap<Vec<Item>> = HashMap::new();
    for t in extract.item_types {
        let list = state.items(&shared.fn_env, t).map_err(|e| e.in_file(&project_path))?;
        items.insert(CiString::new(t), (*list).clone());
    }
    add_elapsed(&shared.stats.items_us, t3);

    Ok(EvaluatedProject {
        path: project_path,
        global_props: global_props.clone(),
        properties,
        items,
        targets,
        default_targets,
        state: if extract.retain { Some(Arc::new(state)) } else { None },
    })
}

fn cwd() -> String {
    std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
}

impl<'s> Evaluator<'s> {
    fn expander<'a>(&'a self, file: &'a FileCtx, items: Option<&'a dyn ItemLookup>) -> Expander<'a> {
        Expander { props: &self.props, file, project_dir: &self.project_dir, items, item: None, env: &self.shared.fn_env }
    }

    fn condition(&self, el: &Element, file: &FileCtx, dir: &str) -> Result<bool> {
        let c = el.condition();
        if c.trim().is_empty() {
            return Ok(true);
        }
        let e = self.expander(file, None);
        ConditionEvaluator { expander: &e, directory: dir }.evaluate(c).map_err(|err| err.in_file(&file.path))
    }

    fn eval_project_file(&mut self, pf: &Arc<ProjectFile>, file: &FileCtx) -> Result<()> {
        let root = pf.root.clone();

        if self.default_targets_raw.is_none() {
            if let Some(dt) = root.attr("DefaultTargets").filter(|d| !d.trim().is_empty()) {
                self.default_targets_raw = Some((dt.to_string(), file.clone()));
            }
        }
        if let Some(it) = root.attr("InitialTargets").filter(|d| !d.trim().is_empty()) {
            self.initial_targets_raw.push((it.to_string(), file.clone()));
        }

        let mut sdks: Vec<SdkReference> = root.attr("Sdk").map(SdkReference::parse_list).unwrap_or_default();
        for c in root.children.iter().filter(|c| &*c.name == "Sdk") {
            sdks.push(SdkReference {
                name: c.attr("Name").unwrap_or("").to_string(),
                version: c.attr("Version").map(|s| s.to_string()),
                min_version: c.attr("MinimumVersion").map(|s| s.to_string()),
            });
        }

        for sdk in &sdks {
            self.import_from_sdk(sdk, "Sdk.props", file)?;
        }
        for child in &root.children {
            self.eval_element(child, file)?;
        }
        for sdk in &sdks {
            self.import_from_sdk(sdk, "Sdk.targets", file)?;
        }
        Ok(())
    }

    fn eval_element(&mut self, el: &Arc<Element>, file: &FileCtx) -> Result<()> {
        match &*el.name {
            "PropertyGroup" => {
                if self.condition(el, file, &file.dir)? {
                    for p in &el.children {
                        self.eval_property(p, file)?;
                    }
                }
            }
            "ItemGroup" => self.record_item_group(el, file),
            "ItemDefinitionGroup" => self.item_def_groups.push((file.clone(), el.clone())),
            "Import" => self.eval_import(el, file)?,
            "ImportGroup" => {
                if self.condition(el, file, &file.dir)? {
                    for i in &el.children {
                        if &*i.name != "Import" {
                            return Err(EvalError::invalid(format!("<{}> is not allowed in <ImportGroup>", i.name)).in_file(&file.path));
                        }
                        self.eval_import(i, file)?;
                    }
                }
            }
            "Choose" => self.eval_choose(el, file)?,
            "Target" => {
                if let Some(n) = el.attr("Name") {
                    let n = n.trim();
                    if self.first_target.is_none() {
                        self.first_target = Some(n.to_string());
                    }
                    self.targets.insert(CiString::new(n));
                    let key = CiString::new(n);
                    let def = TargetDef { file: file.clone(), el: el.clone() };
                    match self.target_defs.iter_mut().find(|(k, _)| *k == key) {
                        Some(existing) => existing.1 = def,
                        None => self.target_defs.push((key, def)),
                    }
                }
            }
            "UsingTask" | "ProjectExtensions" | "Sdk" => {}
            other => {
                return Err(EvalError::invalid(format!("The element <{other}> is unrecognized, or not supported in this context."))
                    .in_file(&file.path))
            }
        }
        Ok(())
    }

    fn record_item_group(&mut self, group: &Arc<Element>, file: &FileCtx) {
        let start = self.item_ops.len();
        for item in &group.children {
            self.item_ops.push(ItemOp { file: file.clone(), group: group.clone(), group_start: start, el: item.clone() });
        }
    }

    fn eval_choose(&mut self, choose: &Arc<Element>, file: &FileCtx) -> Result<()> {
        for branch in &choose.children {
            let take = match &*branch.name {
                "When" => self.condition(branch, file, &self.project_dir.clone())?,
                "Otherwise" => true,
                other => return Err(EvalError::invalid(format!("<{other}> is not allowed in <Choose>")).in_file(&file.path)),
            };
            if take {
                for c in &branch.children {
                    match &*c.name {
                        "PropertyGroup" | "ItemGroup" | "Choose" => self.eval_element(c, file)?,
                        other => {
                            return Err(EvalError::invalid(format!("<{other}> is not allowed in <When>/<Otherwise>")).in_file(&file.path))
                        }
                    }
                }
                return Ok(());
            }
        }
        Ok(())
    }

    fn eval_property(&mut self, el: &Element, file: &FileCtx) -> Result<()> {
        let dir = self.project_dir.clone();
        if !self.condition(el, file, &dir)? {
            return Ok(());
        }
        let value = {
            let e = self.expander(file, None);
            e.expand_all(&el.value).map_err(|err| err.in_file(&file.path))?.into_owned()
        };
        self.set_property(&el.name, value, file)
    }

    fn set_property(&mut self, name: &str, value: String, file: &FileCtx) -> Result<()> {
        if is_per_project_reserved(name) {
            return Err(EvalError::invalid(format!("The \"{name}\" property is reserved, and cannot be modified.")).in_file(&file.path));
        }
        match self.props.get(name).map(|p| p.kind) {
            Some(PropKind::Global) if !self.treat_as_local.contains(&lower(name)) => Ok(()),
            Some(PropKind::Reserved) => {
                Err(EvalError::invalid(format!("The \"{name}\" property is reserved, and cannot be modified.")).in_file(&file.path))
            }
            _ => {
                self.props.set(name, value, PropKind::Normal);
                Ok(())
            }
        }
    }

    fn import_from_sdk(&mut self, sdk: &SdkReference, file_name: &str, from: &FileCtx) -> Result<()> {
        let SdkResolution::Dirs(dirs) = self.shared.sdk.resolve(sdk, &self.project_dir).map_err(|e| e.in_file(&from.path))?;
        for d in &dirs {
            let path = paths::combine(d, file_name);
            if !paths::file_exists(&path) {
                if dirs.len() > 1 {
                    continue;
                }
                return Err(EvalError::invalid(format!("The imported project \"{path}\" was not found.")).in_file(&from.path));
            }
            self.import_file(&path)?;
        }
        Ok(())
    }

    fn eval_import(&mut self, el: &Element, file: &FileCtx) -> Result<()> {
        if !self.condition(el, file, &file.dir)? {
            return Ok(());
        }
        let project =
            el.attr("Project").ok_or_else(|| EvalError::invalid("<Import> is missing the Project attribute").in_file(&file.path))?;
        let expanded = {
            let e = self.expander(file, None);
            e.expand_props(project).map_err(|err| err.in_file(&file.path))?.into_owned()
        };
        if expanded.trim().is_empty() {
            return Err(EvalError::invalid(format!("The value \"{project}\" of the Project attribute in <Import> evaluates to empty."))
                .in_file(&file.path));
        }

        let base_dirs: Vec<String> = match el.attr("Sdk") {
            Some(sdk_attr) => {
                let mut sdk = SdkReference::parse(sdk_attr);
                if sdk.version.is_none() {
                    sdk.version = el.attr("Version").map(|s| s.to_string());
                }
                if sdk.min_version.is_none() {
                    sdk.min_version = el.attr("MinimumVersion").map(|s| s.to_string());
                }
                let SdkResolution::Dirs(d) = self.shared.sdk.resolve(&sdk, &self.project_dir).map_err(|e| e.in_file(&file.path))?;
                d
            }
            None => vec![file.dir.to_string()],
        };
        let skip_missing = base_dirs.len() > 1;

        for base_dir in &base_dirs {
            for part in expanded.split(';').map(|p| p.trim()).filter(|p| !p.is_empty()) {
                let wildcard = has_wildcards(part);
                let unescaped = unescape(part).into_owned();
                if wildcard {
                    let mut matches: Vec<String> =
                        glob::expand(base_dir, &unescaped).into_iter().map(|g| paths::full_path(base_dir, &g.include)).collect();
                    matches.sort_by_key(|p| lower(p));
                    for m in matches {
                        self.import_file(&m)?;
                    }
                    continue;
                }

                let path = paths::full_path(base_dir, &paths::fix_separators(&unescaped));
                if !paths::file_exists(&path) {
                    if skip_missing {
                        continue;
                    }
                    return Err(EvalError::invalid(format!("The imported project \"{path}\" was not found. Confirm that the expression in the Import declaration \"{project}\" is correct, and that the file exists on disk.")).in_file(&file.path));
                }
                self.import_file(&path)?;
            }
        }
        Ok(())
    }

    fn import_file(&mut self, path: &str) -> Result<()> {
        let key = paths::path_key(path);
        // Duplicate and circular imports are skipped (MSBuild warns MSB4011/MSB4210).
        if !self.imported.insert(key.clone()) {
            return Ok(());
        }
        self.shared.stats.imports.fetch_add(1, Ordering::Relaxed);
        self.import_paths.push(path.to_string());
        let pf = self.shared.load_xml(path)?;
        let file = FileCtx::new(&pf.path);
        self.import_stack.push(key);
        let r = self.eval_project_file(&pf, &file);
        self.import_stack.pop();
        r
    }

    fn eval_item_definitions(&self) -> Result<CiMap<Arc<MetadataList>>> {
        let mut defs: CiMap<MetadataList> = HashMap::new();
        for (file, group) in &self.item_def_groups {
            if !self.condition(group, file, &self.project_dir)? {
                continue;
            }
            for item_el in &group.children {
                if !self.condition(item_el, file, &self.project_dir)? {
                    continue;
                }
                let ty: &str = &item_el.name;
                let current = defs.entry(CiString::new(ty)).or_default();
                for (name, value, cond) in metadata_of(item_el) {
                    let mut tmp = Item::new(String::new(), file.path.clone(), self.project_dir.clone(), None);
                    tmp.metadata = current.clone();
                    let e = self.expander(file, None);
                    let e = e.with_item(ty, &tmp);
                    if !cond.trim().is_empty() && !(ConditionEvaluator { expander: &e, directory: &self.project_dir }).evaluate(cond)? {
                        continue;
                    }
                    let v = e.expand_all(value)?.into_owned();
                    if let Some(entry) = current.iter_mut().find(|(n, _)| crate::ci::eq_ignore_case(n, name)) {
                        entry.1 = v;
                    } else {
                        current.push((name.into(), v));
                    }
                }
            }
        }
        Ok(defs.into_iter().map(|(k, v)| (k, Arc::new(v))).collect())
    }
}

const ITEM_RESERVED_ATTRS: &[&str] = &[
    "Include",
    "Exclude",
    "Remove",
    "Update",
    "Condition",
    "Label",
    "KeepMetadata",
    "RemoveMetadata",
    "KeepDuplicates",
    "MatchOnMetadata",
    "MatchOnMetadataOptions",
];

/// (name, value, condition) for metadata expressed as attributes and child elements, in order.
fn metadata_of(el: &Element) -> Vec<(&str, &str, &str)> {
    let mut v: Vec<(&str, &str, &str)> =
        el.attrs.iter().filter(|(n, _)| !ITEM_RESERVED_ATTRS.contains(&&**n)).map(|(n, val)| (&**n, &**val, "")).collect();
    for c in &el.children {
        v.push((&c.name, c.value.as_str(), c.condition()));
    }
    v
}

// ------------------------------------------------------------------------------------------------ pass 3

struct ItemPass<'e> {
    st: &'e EvalState,
    env: &'e FnEnv,
    group_cache: RefCell<HashMap<usize, bool>>,
}

struct AtOp<'p, 'e> {
    pass: &'p ItemPass<'e>,
    limit: usize,
}

impl ItemLookup for AtOp<'_, '_> {
    fn items_of(&self, item_type: &str) -> Result<Arc<Vec<Item>>> {
        self.pass.items_until(item_type, self.limit)
    }
}

/// Splits an (escaped, property-expanded) include into fragments, keeping `@(...)` expressions intact.
fn split_fragments(s: &str) -> Vec<&str> {
    split_top_level(s, b';').into_iter().map(|f| f.trim()).filter(|f| !f.is_empty()).collect()
}

fn whole_item_expression(frag: &str) -> Option<&str> {
    if frag.starts_with("@(") && frag.ends_with(')') {
        let b = frag.as_bytes();
        if crate::expander::find_close_paren(b, 1) == Some(b.len() - 1) {
            return Some(&frag[2..frag.len() - 1]);
        }
    }
    None
}

impl<'e> ItemPass<'e> {
    fn new(st: &'e EvalState, env: &'e FnEnv) -> Self {
        ItemPass { st, env, group_cache: RefCell::new(HashMap::new()) }
    }

    fn items_until(&self, item_type: &str, limit: usize) -> Result<Arc<Vec<Item>>> {
        let ops: &[usize] = ci_get(&self.st.ops_by_type, item_type).map(|v| v.as_slice()).unwrap_or(&[]);
        let n = ops.partition_point(|&i| i < limit);
        if n == 0 {
            return Ok(Arc::default());
        }
        let ty = crate::ci::lower(item_type);
        let (mut list, start) = {
            let cache = self.st.items_cache.lock().unwrap();
            if let Some(v) = cache.get(&(ty.clone(), n)) {
                return Ok(v.clone());
            }
            (1..n).rev().find_map(|m| cache.get(&(ty.clone(), m)).map(|v| ((**v).clone(), m))).unwrap_or_default()
        };
        for &i in &ops[start..n] {
            self.apply_op(i, &mut list)?;
        }
        let list = Arc::new(list);
        self.st.items_cache.lock().unwrap().insert((ty, n), list.clone());
        Ok(list)
    }

    fn expander<'a>(&'a self, op: &'a ItemOp, lookup: &'a AtOp<'a, 'e>) -> Expander<'a> {
        Expander {
            props: &self.st.props,
            file: &op.file,
            project_dir: &self.st.project_dir,
            items: Some(lookup),
            item: None,
            env: &self.env,
        }
    }

    fn group_condition(&self, op: &ItemOp) -> Result<bool> {
        if op.group.condition().trim().is_empty() {
            return Ok(true);
        }
        if let Some(&v) = self.group_cache.borrow().get(&op.group_start) {
            return Ok(v);
        }
        let lookup = AtOp { pass: self, limit: op.group_start };
        let e = self.expander(op, &lookup);
        let v = ConditionEvaluator { expander: &e, directory: &self.st.project_dir }.evaluate(op.group.condition())?;
        self.group_cache.borrow_mut().insert(op.group_start, v);
        Ok(v)
    }

    fn matchers(&self, e: &Expander, spec: &str) -> Result<SpecSet> {
        let t = std::time::Instant::now();
        let r = self.matchers_inner(e, spec);
        item_timing(T_MATCHERS, t);
        r
    }

    fn matchers_inner(&self, e: &Expander, spec: &str) -> Result<SpecSet> {
        let expanded = e.expand_props(spec)?;
        let mut out = SpecSet::default();
        for frag in split_fragments(&expanded) {
            if let Some(body) = whole_item_expression(frag) {
                let (vals, _) = e.eval_item_expression(body)?;
                for v in vals {
                    out.push(SpecMatcher::new(&self.st.project_dir, &unescape(&v.value)));
                }
            } else {
                out.push(SpecMatcher::new(&self.st.project_dir, &unescape(frag)));
            }
        }
        Ok(out)
    }

    fn apply_op(&self, i: usize, list: &mut Vec<Item>) -> Result<()> {
        let op = &self.st.item_ops[i];
        let el = &op.el;
        let ty: &str = &el.name;
        let lookup = AtOp { pass: self, limit: i };
        let e = self.expander(op, &lookup);
        let project_dir = &self.st.project_dir;
        let wrap = |err: EvalError| err.in_file(&op.file.path);

        if !self.group_condition(op).map_err(wrap)? {
            return Ok(());
        }
        let cond = el.condition();
        let per_item_condition = crate::expander::has_bare_metadata(cond);
        if !per_item_condition && !(ConditionEvaluator { expander: &e, directory: project_dir }).evaluate(cond).map_err(wrap)? {
            return Ok(());
        }

        if let Some(include) = el.attr("Include") {
            if per_item_condition {
                return Err(wrap(EvalError::invalid(format!(
                    "Item metadata references are not allowed in the condition of <{ty} Include=...> outside targets"
                ))));
            }
            let defaults = ci_get(&self.st.defs, ty).cloned();
            let expanded = e.expand_props(include).map_err(wrap)?;

            // Excludes are computed up front so that globs never walk into fully excluded directories.
            let mut exclude_key: Option<String> = None;
            let (excludes, prune) = match el.attr("Exclude") {
                Some(exclude) => {
                    let expanded_exclude = e.expand_props(exclude).map_err(wrap)?;
                    // Without item references, the expanded text fully determines the excludes, so excluded glob
                    // results can be shared across evaluations.
                    if !expanded_exclude.contains("@(") {
                        exclude_key = Some(expanded_exclude.to_string());
                    }
                    let prune: Vec<SpecMatcher> = split_fragments(&expanded_exclude)
                        .into_iter()
                        .filter(|f| whole_item_expression(f).is_none())
                        .filter_map(|f| SpecMatcher::dir_prefix(project_dir, &unescape(f)))
                        .collect();
                    (self.matchers(&e, exclude).map_err(wrap)?, prune)
                }
                None => {
                    exclude_key = Some(String::new());
                    (SpecSet::default(), Vec::new())
                }
            };

            let mut new_items: Vec<Item> = Vec::new();
            // Whether each new item still needs the Exclude filter (glob results may come pre-filtered).
            let mut needs_exclude: Vec<bool> = Vec::new();
            for frag in split_fragments(&expanded) {
                if let Some(body) = whole_item_expression(frag) {
                    let (vals, _) = e.eval_item_expression(body).map_err(wrap)?;
                    for v in vals {
                        let mut it = Item::new(v.value, op.file.path.clone(), project_dir.clone(), defaults.clone());
                        if let Some(src) = v.source {
                            let mut md: MetadataList = src.defaults.as_ref().map(|d| (**d).clone()).unwrap_or_default();
                            for (n, val) in &src.metadata {
                                md.retain(|(x, _)| !crate::ci::eq_ignore_case(x, n));
                                md.push((n.clone(), val.clone()));
                            }
                            it.metadata = md;
                            // Built-in RecursiveDir travels with items copied from other items.
                            it.recursive_dir = src.recursive_dir.clone();
                        }
                        new_items.push(it);
                        needs_exclude.push(true);
                    }
                } else if has_wildcards(frag) {
                    let pattern = unescape(frag);
                    let (matches, filtered) = match &exclude_key {
                        Some(k) => (glob::expand_excluding(project_dir, &pattern, &prune, &excludes, k), true),
                        None => (Arc::new(glob::expand_pruned(project_dir, &pattern, &prune)), false),
                    };
                    for g in matches.iter() {
                        let mut it =
                            Item::new(escape(&g.include).into_owned(), op.file.path.clone(), project_dir.clone(), defaults.clone());
                        it.recursive_dir = Some(g.recursive_dir.clone());
                        new_items.push(it);
                        needs_exclude.push(!filtered);
                    }
                } else {
                    new_items.push(Item::new(frag.to_string(), op.file.path.clone(), project_dir.clone(), defaults.clone()));
                    needs_exclude.push(true);
                }
            }

            let t_ex = std::time::Instant::now();
            if !excludes.is_empty() {
                let mut flags = needs_exclude.into_iter();
                new_items.retain(|it| {
                    if !flags.next().unwrap_or(true) {
                        return true;
                    }
                    let (full, key) = it.full_path_and_key();
                    !excludes.matches(full, key)
                });
            }

            item_timing(T_EXCLUDE, t_ex);
            let t_md = std::time::Instant::now();
            self.apply_metadata(&e, ty, el, &mut new_items).map_err(wrap)?;
            item_timing(T_METADATA, t_md);
            list.extend(new_items);
            return Ok(());
        }

        if let Some(remove) = el.attr("Remove") {
            if el.has_attr("MatchOnMetadata") {
                return Err(wrap(EvalError::unsupported("Item Remove with MatchOnMetadata is not supported by the native evaluator")));
            }
            let ms = self.matchers(&e, remove).map_err(wrap)?;
            let t = std::time::Instant::now();
            list.retain(|it| {
                let (full, key) = it.full_path_and_key();
                !ms.matches(full, key)
            });
            item_timing(T_REMOVE, t);
            return Ok(());
        }

        if let Some(update) = el.attr("Update") {
            let ms = self.matchers(&e, update).map_err(wrap)?;
            let t_up = std::time::Instant::now();
            let mut matched: Vec<usize> = Vec::new();
            for (idx, it) in list.iter().enumerate() {
                let (full, key) = it.full_path_and_key();
                if ms.matches(full, key) {
                    if per_item_condition {
                        let ie = e.with_item(ty, it);
                        if !(ConditionEvaluator { expander: &ie, directory: project_dir }).evaluate(cond).map_err(wrap)? {
                            continue;
                        }
                    }
                    matched.push(idx);
                }
            }
            if matched.is_empty() {
                return Ok(());
            }
            let mut subset: Vec<Item> = matched.iter().map(|&k| list[k].clone()).collect();
            self.apply_metadata(&e, ty, el, &mut subset).map_err(wrap)?;
            for (k, it) in matched.into_iter().zip(subset) {
                list[k] = it;
            }
            item_timing(T_UPDATE, t_up);
            return Ok(());
        }

        Err(wrap(EvalError::invalid(format!("The <{ty}> item element requires an Include, Remove or Update attribute."))))
    }

    fn apply_metadata(&self, e: &Expander, ty: &str, el: &Element, items: &mut [Item]) -> Result<()> {
        for (name, value, cond) in metadata_of(el) {
            let per_item = value.contains("%(") || value.contains("@(") || cond.contains("%(");
            if !per_item {
                if !cond.trim().is_empty() && !(ConditionEvaluator { expander: e, directory: &self.st.project_dir }).evaluate(cond)? {
                    continue;
                }
                let v = e.expand_all(value)?.into_owned();
                for it in items.iter_mut() {
                    it.set_metadata(name, v.clone());
                }
                continue;
            }
            for it in items.iter_mut() {
                let v = {
                    let ie = e.with_item(ty, it);
                    if !cond.trim().is_empty() && !(ConditionEvaluator { expander: &ie, directory: &self.st.project_dir }).evaluate(cond)? {
                        continue;
                    }
                    ie.expand_all(value)?.into_owned()
                };
                it.set_metadata(name, v);
            }
        }
        Ok(())
    }
}

/// Inclusive timings of item operation phases (diagnostics; nested item references are counted in their own phases).
pub static ITEM_OP_US: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
pub const ITEM_OP_NAMES: [&str; 5] = ["excludeMs", "metadataMs", "removeMs", "updateMs", "matchersMs"];
const T_EXCLUDE: usize = 0;
const T_METADATA: usize = 1;
const T_REMOVE: usize = 2;
const T_UPDATE: usize = 3;
const T_MATCHERS: usize = 4;

fn item_timing(slot: usize, start: std::time::Instant) {
    ITEM_OP_US[slot].fetch_add(start.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
}
