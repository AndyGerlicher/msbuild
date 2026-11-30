//! Prototype native MSBuild static graph parser.
//!
//! Evaluates MSBuild projects (properties, imports, SDKs, conditions, property functions, and -- lazily -- the
//! item types graph construction needs) and builds the same `ProjectGraph` MSBuild's managed GraphBuilder does.
//! Exposed as a Rust library, a C ABI (`ffi`), and a CLI (`msbuild-graph`).

pub mod api;
pub mod ci;
pub mod condition;
pub mod error;
pub mod escape;
pub mod evaluator;
pub mod expander;
pub mod ffi;
pub mod frameworks;
pub mod functions;
pub mod glob;
pub mod graph;
pub mod items;
pub mod paths;
pub mod props;
pub mod sdk;
pub mod session;
pub mod xml;
