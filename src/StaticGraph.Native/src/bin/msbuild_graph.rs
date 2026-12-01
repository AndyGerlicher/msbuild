//! `msbuild-graph`: command-line front end for the native static graph parser.
//!
//! msbuild-graph [options] <project>...
//!   -p:Name=Value        global property (repeatable; also -property:)
//!   -t:A;B               entry targets for target-list computation (default: default targets)
//!   --tools <dir>        MSBuild bin directory (default: newest SDK next to `dotnet` on PATH, or $MSBUILD_TOOLS_PATH)
//!   --mode full          Full graph mode (default Partial)
//!   --props A,B          also return these properties for each node
//!   --items T,U          also return these item types for each node
//!   --parallelism N      degree of parallelism (default: #cores)
//!   --repeat N           run N times and report timings (benchmarking)
//!   --json               print the full JSON response
//!   --dot                print the graph in GraphViz dot format
//!   --request <file>     use a raw JSON GraphRequest

use std::collections::BTreeMap;
use std::time::Instant;

use msbuild_static_graph::api::{self, EntryPointRequest, GraphRequest, GraphResponse};

fn find_tools() -> Option<String> {
    if let Ok(t) = std::env::var("MSBUILD_TOOLS_PATH") {
        return Some(t);
    }
    let exe = if cfg!(windows) { "dotnet.exe" } else { "dotnet" };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.join(exe).is_file() {
            let sdk = dir.join("sdk");
            let mut best: Option<([i64; 4], String)> = None;
            for e in std::fs::read_dir(&sdk).ok()?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(v) = msbuild_static_graph::functions::parse_simple_version(&name) {
                    if e.path().join("MSBuild.dll").is_file() && best.as_ref().is_none_or(|(b, _)| v > *b) {
                        best = Some((v, e.path().to_string_lossy().into_owned()));
                    }
                }
            }
            return best.map(|(_, p)| p);
        }
    }
    None
}

fn usage() -> ! {
    eprintln!("usage: msbuild-graph [-p:Name=Value] [-t:Targets] [--tools dir] [--mode full] [--props A,B] [--items T] [--parallelism N] [--repeat N] [--json|--dot] [--request file] <project>...");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut req = GraphRequest::default();
    let mut raw_request: Option<String> = None;
    let mut repeat = 1usize;
    let mut json = false;
    let mut dot = false;
    let mut tools: Option<String> = None;
    let mut items: Option<Vec<String>> = None;
    let mut parallelism: Option<usize> = None;
    let mut session_items: Vec<String> = Vec::new();
    let mut fingerprint_out: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut next = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| usage())
        };
        let lower = a.to_ascii_lowercase();
        if let Some(p) = lower.strip_prefix("-p:").or_else(|| lower.strip_prefix("-property:")).or_else(|| lower.strip_prefix("/p:")) {
            let orig = &a[a.len() - p.len()..];
            for pair in orig.split(';') {
                if let Some((k, v)) = pair.split_once('=') {
                    req.global_properties.insert(k.trim().to_string(), v.to_string());
                }
            }
        } else if let Some(t) = lower.strip_prefix("-t:").or_else(|| lower.strip_prefix("-target:")) {
            let orig = &a[a.len() - t.len()..];
            req.entry_targets = Some(orig.split(';').filter(|s| !s.is_empty()).map(|s| s.to_string()).collect());
        } else {
            match lower.as_str() {
                "--tools" => tools = Some(next()),
                "--mode" => req.graph_mode = Some(next()),
                "--props" => req.properties_to_return = next().split(',').map(|s| s.to_string()).collect(),
                "--items" => items = Some(next().split(',').map(|s| s.to_string()).collect()),
                "--session-items" => session_items = next().split(',').map(|s| s.to_string()).collect(),
                "--parallelism" => parallelism = next().parse().ok(),
                "--repeat" => repeat = next().parse().unwrap_or(1),
                "--json" => json = true,
                "--dot" => dot = true,
                "--request" => raw_request = Some(std::fs::read_to_string(next()).expect("cannot read request file")),
                "--fingerprint-out" => fingerprint_out = Some(next()),
                "--validate" => {
                    validate_benchmark(&next(), repeat);
                    return;
                }
                #[cfg(windows)]
                "--usn-checkpoint" => {
                    usn_checkpoint(&next());
                    return;
                }
                #[cfg(windows)]
                "--usn-validate" => {
                    usn_validate(&next());
                    return;
                }
                "-h" | "--help" | "-?" => usage(),
                _ if a.starts_with('-') => usage(),
                _ => req.entry_points.push(EntryPointRequest { project_path: a.clone(), global_properties: None }),
            }
        }
        i += 1;
    }

    if let Some(raw) = raw_request {
        req = serde_json::from_str(&raw).expect("invalid request JSON");
    }
    if let Some(items) = items {
        req.item_types_to_return = items;
    }
    if parallelism.is_some() {
        req.max_degree_of_parallelism = parallelism;
    }
    if !session_items.is_empty() {
        session_benchmark(&req, &session_items);
        if let Some(out) = &fingerprint_out {
            write_fingerprint(out);
        }
        return;
    }
    if req.toolset.tools_path.is_none() {
        req.toolset.tools_path = tools.or_else(find_tools);
    }
    if req.entry_points.is_empty() {
        usage();
    }

    let mut timings = Vec::new();
    let mut result: Option<GraphResponse> = None;
    for _ in 0..repeat {
        let t = Instant::now();
        let r = api::run(&req);
        timings.push(t.elapsed().as_secs_f64() * 1000.0);
        match r {
            Ok(r) => result = Some(r),
            Err(e) => {
                let resp = GraphResponse { error: Some(e.clone()), ..Default::default() };
                if json {
                    println!("{}", serde_json::to_string_pretty(&resp).unwrap());
                } else {
                    eprintln!("error: {e}");
                }
                std::process::exit(1);
            }
        }
    }
    let r = result.unwrap();
    if let Some(out) = &fingerprint_out {
        write_fingerprint(out);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&r).unwrap());
    } else if dot {
        println!("digraph g {{");
        for n in &r.nodes {
            let gp: Vec<String> = n.global_properties.iter().map(|(k, v)| format!("{k}={v}")).collect();
            println!(
                "  n{} [label=\"{}\\n{}\"]",
                n.id,
                std::path::Path::new(&n.project_path).file_name().unwrap().to_string_lossy(),
                gp.join("\\n")
            );
        }
        for e in &r.edges {
            println!("  n{} -> n{}", e.from, e.to);
        }
        println!("}}");
    } else {
        let mut by_type: BTreeMap<String, usize> = BTreeMap::new();
        for n in &r.nodes {
            *by_type.entry(format!("{:?}", n.project_type)).or_default() += 1;
        }
        println!(
            "nodes: {}  edges: {}  entry points: {}  roots: {}",
            r.nodes.len(),
            r.edges.len(),
            r.entry_point_nodes.len(),
            r.root_nodes.len()
        );
        println!("node types: {by_type:?}");
        println!("evaluations: {}  files parsed: {}  imports: {}", r.stats.evaluations, r.stats.files_parsed, r.stats.imports);
        if !r.approximations.is_empty() {
            println!("approximated: {}", r.approximations.join(", "));
        }
        let s = &r.stats;
        println!(
            "cumulative ms: xml parse {:.0}, pass1 {:.0}, pass2 {:.0}, items {:.0}, sdk resolve {:.0} ({} resolutions), fs probes {}",
            s.xml_parse_ms, s.pass1_ms, s.pass2_ms, s.items_ms, s.sdk_resolve_ms, s.sdk_resolutions, s.fs_probes
        );
    }

    if repeat > 1 || !json {
        let min = timings.iter().cloned().fold(f64::INFINITY, f64::min);
        let avg = timings.iter().sum::<f64>() / timings.len() as f64;
        eprintln!("time: first {:.1} ms, min {:.1} ms, avg {:.1} ms over {} run(s)", timings[0], min, avg, timings.len());
    }
}

/// Mimics a host running predictors: builds a session, then queries the given item types for every node in parallel.
fn session_benchmark(req: &GraphRequest, item_types: &[String]) {
    use msbuild_static_graph::proto::{query_response::Result as Answer, Query, QueryKind};
    use prost::Message;
    use rayon::prelude::*;
    let t = Instant::now();
    let (session, response) = msbuild_static_graph::session::Session::create(req, None);
    let Some(session) = session else {
        eprintln!("session failed: {:?}", response.error);
        std::process::exit(1);
    };
    let nodes = response.nodes.len();
    println!("session: {nodes} nodes in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
    let t = Instant::now();
    let bytes: usize = (0..nodes)
        .into_par_iter()
        .map(|n| {
            item_types
                .iter()
                .map(|ty| {
                    let q = Query { kind: QueryKind::Items as i32, node: n as u32, item_type: ty.clone(), value: String::new() };
                    session.query(&q).encoded_len()
                })
                .sum::<usize>()
        })
        .sum();
    println!("items: {:.1} ms wall, {:.1} MB", t.elapsed().as_secs_f64() * 1000.0, bytes as f64 / 1048576.0);
    if let Some(Answer::Value(stats)) = session.query(&Query { kind: QueryKind::Stats as i32, ..Default::default() }).result {
        println!("{stats}");
    }
}

fn write_fingerprint(out: &str) {
    let t = Instant::now();
    let fp = msbuild_static_graph::fingerprint::capture();
    let capture_ms = t.elapsed().as_secs_f64() * 1000.0;
    std::fs::write(out, serde_json::to_vec(&fp).unwrap()).expect("cannot write fingerprint");
    eprintln!("fingerprint: captured in {capture_ms:.1} ms (includes content hashing) -> {out}");
    eprint!("{}", msbuild_static_graph::fingerprint::summary(&fp));
}

/// Times re-validating a fingerprint written by `--fingerprint-out` in every mode, sequentially and in parallel.
fn validate_benchmark(file: &str, repeat: usize) {
    use msbuild_static_graph::fingerprint::{self, Fingerprint, Mode};
    let t = Instant::now();
    let bytes = std::fs::read(file).expect("cannot read fingerprint");
    let fp: Fingerprint = serde_json::from_slice(&bytes).expect("invalid fingerprint");
    println!("loaded {:.1} MB fingerprint in {:.1} ms", bytes.len() as f64 / 1048576.0, t.elapsed().as_secs_f64() * 1000.0);
    print!("{}", fingerprint::summary(&fp));
    for mode in [Mode::Stat, Mode::Batched, Mode::Relist, Mode::Content] {
        for parallel in [false, true] {
            let runs: Vec<_> = (0..repeat.max(1)).map(|_| fingerprint::validate(&fp, mode, parallel)).collect();
            let first = runs[0].ms;
            let min = runs.iter().map(|r| r.ms).fold(f64::INFINITY, f64::min);
            let r = &runs[0];
            println!(
                "{:<8} {:<10} checks {:>7}  first {:>8.1} ms  min {:>8.1} ms  mismatches {}{}",
                format!("{mode:?}"),
                if parallel { "parallel" } else { "sequential" },
                r.checks,
                first,
                min,
                r.mismatches.len(),
                r.mismatches.first().map(|m| format!(" (e.g. {m})")).unwrap_or_default()
            );
        }
    }
}
/// Resolves the directories to watch and records the current USN of each volume, next to the fingerprint.
#[cfg(windows)]
fn usn_checkpoint(fp_file: &str) {
    use msbuild_static_graph::fingerprint::{usn, Fingerprint};
    let fp: Fingerprint = serde_json::from_slice(&std::fs::read(fp_file).expect("cannot read fingerprint")).expect("invalid fingerprint");
    let t = Instant::now();
    let cp = usn::checkpoint(&fp);
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let dirs: usize = cp.volumes.iter().map(|v| v.dirs.len()).sum();
    let entries: usize = cp.volumes.iter().map(|v| v.entries.len()).sum();
    println!(
        "usn checkpoint in {ms:.1} ms: {} volume(s), {entries} watched entries, {dirs} watched directories ({} paths resolved)",
        cp.volumes.len(),
        cp.paths_resolved
    );
    for v in &cp.volumes {
        println!("  {} journal {:x} next usn {}", v.root, v.journal_id, v.next_usn);
    }
    std::fs::write(format!("{fp_file}.usn"), serde_json::to_vec(&cp).unwrap()).unwrap();
}

#[cfg(windows)]
fn usn_validate(fp_file: &str) {
    use msbuild_static_graph::fingerprint::usn::{self, JournalCheckpoint};
    let t = Instant::now();
    let cp: JournalCheckpoint =
        serde_json::from_slice(&std::fs::read(format!("{fp_file}.usn")).expect("run --usn-checkpoint first")).unwrap();
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let r = usn::validate(&cp);
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    println!(
        "usn validate: load {load_ms:.1} ms, validate {ms:.1} ms, {} journal records ({:.1} MB), {} name lookups, {} invalidation(s)",
        r.records,
        r.bytes as f64 / 1048576.0,
        r.name_lookups,
        r.invalidations.len()
    );
    for i in r.invalidations.iter().take(10) {
        println!("  {i}");
    }
}
