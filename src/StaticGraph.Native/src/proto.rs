//! Protobuf types for the binary C ABI, hand-derived with prost to match `proto/static_graph.proto` (no protoc
//! needed to build). Keep field numbers and types in sync with the .proto file.

use std::collections::BTreeMap;

use crate::api;
use crate::error::EvalError;

#[derive(Clone, PartialEq, prost::Message)]
pub struct StringList {
    #[prost(string, repeated, tag = "1")]
    pub values: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct StringMap {
    #[prost(btree_map = "string, string", tag = "1")]
    pub values: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct EntryPoint {
    #[prost(string, tag = "1")]
    pub project_path: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub global_properties: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Toolset {
    #[prost(string, optional, tag = "1")]
    pub tools_path: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub extensions_path: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub sdks_path: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub msbuild_version: Option<String>,
    #[prost(message, optional, tag = "5")]
    pub properties: Option<StringMap>,
    #[prost(message, optional, tag = "6")]
    pub reserved_properties: Option<StringMap>,
    #[prost(message, optional, tag = "7")]
    pub environment: Option<StringMap>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GraphRequest {
    #[prost(message, repeated, tag = "1")]
    pub entry_points: Vec<EntryPoint>,
    #[prost(btree_map = "string, string", tag = "2")]
    pub global_properties: BTreeMap<String, String>,
    #[prost(message, optional, tag = "3")]
    pub entry_targets: Option<StringList>,
    #[prost(bool, optional, tag = "4")]
    pub compute_target_lists: Option<bool>,
    #[prost(string, optional, tag = "5")]
    pub graph_mode: Option<String>,
    #[prost(uint32, tag = "6")]
    pub max_degree_of_parallelism: u32,
    #[prost(message, optional, tag = "7")]
    pub toolset: Option<Toolset>,
    #[prost(string, optional, tag = "8")]
    pub nuget_packages_path: Option<String>,
    #[prost(string, repeated, tag = "9")]
    pub sdks_paths: Vec<String>,
    #[prost(string, repeated, tag = "10")]
    pub properties_to_return: Vec<String>,
    #[prost(string, repeated, tag = "11")]
    pub item_types_to_return: Vec<String>,
    #[prost(bool, optional, tag = "12")]
    pub include_item_metadata: Option<bool>,
    #[prost(string, repeated, tag = "13")]
    pub targets_to_check: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Error {
    #[prost(string, tag = "1")]
    pub kind: String,
    #[prost(string, tag = "2")]
    pub message: String,
    #[prost(string, optional, tag = "3")]
    pub file: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GraphItem {
    #[prost(string, tag = "1")]
    pub include: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub metadata: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GraphItemList {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<GraphItem>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Node {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(string, tag = "2")]
    pub project_path: String,
    #[prost(btree_map = "string, string", tag = "3")]
    pub global_properties: BTreeMap<String, String>,
    #[prost(string, tag = "4")]
    pub project_type: String,
    #[prost(string, repeated, tag = "5")]
    pub default_targets: Vec<String>,
    #[prost(uint32, repeated, tag = "6")]
    pub references: Vec<u32>,
    #[prost(message, optional, tag = "7")]
    pub targets: Option<StringList>,
    #[prost(string, repeated, tag = "8")]
    pub existing_targets: Vec<String>,
    #[prost(btree_map = "string, string", tag = "9")]
    pub properties: BTreeMap<String, String>,
    #[prost(btree_map = "string, message", tag = "10")]
    pub items: BTreeMap<String, GraphItemList>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Edge {
    #[prost(uint32, tag = "1")]
    pub from: u32,
    #[prost(uint32, tag = "2")]
    pub to: u32,
    #[prost(string, tag = "3")]
    pub item_type: String,
    #[prost(string, tag = "4")]
    pub targets: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GraphResponse {
    #[prost(message, optional, tag = "1")]
    pub error: Option<Error>,
    #[prost(message, repeated, tag = "2")]
    pub nodes: Vec<Node>,
    #[prost(message, repeated, tag = "3")]
    pub edges: Vec<Edge>,
    #[prost(uint32, repeated, tag = "4")]
    pub entry_point_nodes: Vec<u32>,
    #[prost(uint32, repeated, tag = "5")]
    pub root_nodes: Vec<u32>,
    #[prost(btree_map = "string, double", tag = "6")]
    pub stats: BTreeMap<String, f64>,
    #[prost(string, repeated, tag = "7")]
    pub approximations: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum QueryKind {
    Unspecified = 0,
    Project = 1,
    Target = 2,
    TargetHeaders = 3,
    Items = 4,
    Expand = 5,
    Condition = 6,
    Stats = 7,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Query {
    #[prost(enumeration = "QueryKind", tag = "1")]
    pub kind: i32,
    #[prost(uint32, tag = "2")]
    pub node: u32,
    #[prost(string, tag = "3")]
    pub item_type: String,
    #[prost(string, tag = "4")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Project {
    #[prost(string, tag = "1")]
    pub full_path: String,
    #[prost(btree_map = "string, string", tag = "2")]
    pub properties: BTreeMap<String, String>,
    #[prost(string, repeated, tag = "3")]
    pub import_paths: Vec<String>,
    #[prost(string, repeated, tag = "4")]
    pub default_targets: Vec<String>,
    #[prost(string, repeated, tag = "5")]
    pub initial_targets: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Task {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub condition: String,
    #[prost(btree_map = "string, string", tag = "3")]
    pub parameters: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Target {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub condition: String,
    #[prost(string, tag = "3")]
    pub depends_on_targets: String,
    #[prost(string, tag = "4")]
    pub before_targets: String,
    #[prost(string, tag = "5")]
    pub after_targets: String,
    #[prost(uint32, tag = "6")]
    pub file: u32,
    #[prost(message, repeated, tag = "7")]
    pub tasks: Vec<Task>,
    #[prost(uint32, repeated, tag = "8")]
    pub task_names: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TargetLookup {
    #[prost(bool, tag = "1")]
    pub found: bool,
    #[prost(message, optional, tag = "2")]
    pub target: Option<Target>,
    #[prost(string, repeated, tag = "3")]
    pub files: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct TargetList {
    #[prost(message, repeated, tag = "1")]
    pub targets: Vec<Target>,
    #[prost(string, repeated, tag = "2")]
    pub files: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    pub names: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Item {
    #[prost(string, tag = "1")]
    pub include: String,
    #[prost(uint32, tag = "2")]
    pub defining_file: u32,
    #[prost(string, tag = "3")]
    pub recursive_dir: String,
    #[prost(uint32, repeated, tag = "4")]
    pub metadata_names: Vec<u32>,
    #[prost(string, repeated, tag = "5")]
    pub metadata_values: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ItemList {
    #[prost(message, repeated, tag = "1")]
    pub items: Vec<Item>,
    #[prost(string, repeated, tag = "2")]
    pub names: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    pub files: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct QueryResponse {
    #[prost(oneof = "query_response::Result", tags = "1, 2, 3, 4, 5, 6, 7")]
    pub result: Option<query_response::Result>,
}

pub mod query_response {
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Result {
        #[prost(message, tag = "1")]
        Error(super::Error),
        #[prost(message, tag = "2")]
        Project(super::Project),
        #[prost(message, tag = "3")]
        Target(super::TargetLookup),
        #[prost(message, tag = "4")]
        Targets(super::TargetList),
        #[prost(message, tag = "5")]
        Items(super::ItemList),
        #[prost(string, tag = "6")]
        Value(String),
        #[prost(bool, tag = "7")]
        Condition(bool),
    }
}

/// Interns strings into a table, returning indexes (for file paths and metadata names repeated across entries).
#[derive(Default)]
pub struct StringTable {
    strings: Vec<String>,
    index: std::collections::HashMap<String, u32>,
}

impl StringTable {
    pub fn intern(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.index.get(s) {
            return i;
        }
        let i = self.strings.len() as u32;
        self.strings.push(s.to_string());
        self.index.insert(s.to_string(), i);
        i
    }

    pub fn into_strings(self) -> Vec<String> {
        self.strings
    }
}

impl From<&EvalError> for Error {
    fn from(e: &EvalError) -> Self {
        Error { kind: format!("{:?}", e.kind), message: e.message.clone(), file: e.file.clone() }
    }
}

impl From<GraphRequest> for api::GraphRequest {
    fn from(r: GraphRequest) -> Self {
        let toolset = r.toolset.unwrap_or_default();
        api::GraphRequest {
            entry_points: r
                .entry_points
                .into_iter()
                .map(|e| api::EntryPointRequest { project_path: e.project_path, global_properties: Some(e.global_properties) })
                .collect(),
            global_properties: r.global_properties,
            entry_targets: r.entry_targets.map(|t| t.values),
            compute_target_lists: r.compute_target_lists,
            graph_mode: r.graph_mode,
            max_degree_of_parallelism: (r.max_degree_of_parallelism > 0).then_some(r.max_degree_of_parallelism as usize),
            toolset: api::ToolsetRequest {
                tools_path: toolset.tools_path,
                extensions_path: toolset.extensions_path,
                sdks_path: toolset.sdks_path,
                msbuild_version: toolset.msbuild_version,
                properties: toolset.properties.map(|m| m.values),
                reserved_properties: toolset.reserved_properties.map(|m| m.values),
                environment: toolset.environment.map(|m| m.values),
            },
            nuget_packages_path: r.nuget_packages_path,
            sdks_paths: r.sdks_paths,
            properties_to_return: r.properties_to_return,
            item_types_to_return: r.item_types_to_return,
            include_item_metadata: r.include_item_metadata,
            targets_to_check: r.targets_to_check,
        }
    }
}

impl From<&api::GraphResponse> for GraphResponse {
    fn from(r: &api::GraphResponse) -> Self {
        let stats = match serde_json::to_value(&r.stats) {
            Ok(serde_json::Value::Object(m)) => m.into_iter().filter_map(|(k, v)| v.as_f64().map(|f| (k, f))).collect(),
            _ => BTreeMap::new(),
        };
        GraphResponse {
            error: r.error.as_ref().map(Error::from),
            nodes: r
                .nodes
                .iter()
                .map(|n| Node {
                    id: n.id as u32,
                    project_path: n.project_path.clone(),
                    global_properties: n.global_properties.clone(),
                    project_type: format!("{:?}", n.project_type),
                    default_targets: n.default_targets.clone(),
                    references: n.references.iter().map(|&x| x as u32).collect(),
                    targets: n.targets.as_ref().map(|t| StringList { values: t.clone() }),
                    existing_targets: n.existing_targets.clone(),
                    properties: n.properties.clone(),
                    items: n
                        .items
                        .iter()
                        .map(|(t, items)| {
                            let items =
                                items.iter().map(|i| GraphItem { include: i.include.clone(), metadata: i.metadata.clone() }).collect();
                            (t.clone(), GraphItemList { items })
                        })
                        .collect(),
                })
                .collect(),
            edges: r
                .edges
                .iter()
                .map(|e| Edge { from: e.from as u32, to: e.to as u32, item_type: e.item_type.clone(), targets: e.targets.clone() })
                .collect(),
            entry_point_nodes: r.entry_point_nodes.iter().map(|&x| x as u32).collect(),
            root_nodes: r.root_nodes.iter().map(|&x| x as u32).collect(),
            stats,
            approximations: r.approximations.clone(),
        }
    }
}
