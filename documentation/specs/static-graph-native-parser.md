# Native (Rust) static graph parser — prototype

Status: **experimental prototype**. Not shipped, not built by default.

Static graph construction (`ProjectGraph`) is dominated by evaluating every project in the graph. Build engines
that drive MSBuild with static graph (e.g. QuickBuild's parser v2) pay that cost on every build, even when the build is
fully cached. This prototype ports the parts of evaluation that static graph construction needs to Rust
(`src/StaticGraph.Native`), and exposes the result through a C ABI so both MSBuild and external engines can call it.

## Scope

In scope: building the same graph `ProjectGraph` builds — nodes (project + global properties), edges, outer/inner build
classification, transitive references, platform negotiation, solution configuration metadata, Full graph mode, and
target-list propagation (`GetTargetLists` / the ProjectReferenceTargets protocol).

Out of scope: the construction/object model (no `Project`/`ProjectInstance` objects, no VS live-update scenarios),
target execution, and solution (`.sln`/`.slnx`) entry points (not yet ported; reported as `Unsupported`).

## Design

| Piece | Where |
|---|---|
| XML → owned element tree, parsed once per file per graph and shared across evaluations | `xml.rs` |
| Evaluation passes 0–2 (properties, imports, SDK imports, Choose, item definitions) | `evaluator.rs` |
| **Lazy** pass 3: only item types the graph needs (`ProjectReference`, `ProjectReferenceTargets`) plus whatever they reference | `evaluator.rs` |
| `$()`, `@()`, `%()` expansion, escaping, property functions (`[MSBuild]::*`, allow-listed BCL statics, string/version instance methods) | `expander.rs`, `functions.rs` |
| Conditions | `condition.rs` |
| SDK resolution: host callback (MSBuild's real resolvers), `MSBuildSDKsPath`, restored NuGet SDKs via `global.json` | `sdk.rs` |
| Port of `GraphBuilder`, `ProjectInterpretation`, `GetTargetLists` | `graph.rs` |
| JSON and protobuf request/response, C ABI, CLI | `api.rs`, `proto.rs`, `proto/static_graph.proto`, `ffi.rs`, `include/msbuild_static_graph.h`, `src/bin/msbuild_graph.rs` |

Lazy item evaluation is sound because properties never depend on items during evaluation, and an item operation only
observes other item types' state at its own position, which the lazy evaluator reproduces. It skips the most expensive
part of SDK-style evaluation (Compile/None/Content globbing) for graph purposes.

File-existence checks are cached for the duration of a graph construction, like MSBuild's shared `EvaluationContext`.

### Fidelity contract

Anything the native evaluator does not implement faithfully fails with error kind `Unsupported` (for example an
unknown property function). Callers treat that as "fall back to MSBuild", never as a user error. A small set of
functions that only feed SDK-location properties (e.g. `ToolLocationHelper::GetPlatformSDKLocation`) are approximated;
the response lists them in `approximations`.

## Interop

```c
uint32_t msbuild_graph_abi_version(void);
char* msbuild_graph_build(const char* request_json);
char* msbuild_graph_build_ex(const char* request_json, msbuild_graph_sdk_resolver resolver, void* context);
void msbuild_graph_free_string(char* s);
```

The request carries entry points and global properties, plus the toolset/reserved/environment properties to use. Hosts
capture these from a `ProjectCollection` by evaluating an empty in-memory project, so the native evaluator sees exactly
what MSBuild would. The optional SDK resolver callback lets the host resolve SDKs with MSBuild's own resolvers.

`src/Build/Graph/NativeStaticGraph.cs` is the managed bridge. It uses only public MSBuild APIs, so hosts that load a
shipped MSBuild (QuickBuild) can reuse it.

Host SDK resolution probes an in-memory project that imports a nonexistent file from the SDK
(`<Import Project="__probe__.props" Sdk="..." />` with `IgnoreMissingImports`). MSBuild reports the resolved path of the
skipped import in `ProjectImportedEventArgs.ImportedProjectFile`, which yields the SDK directories without evaluating
the SDK's props. On QuickBuild this cut host SDK resolution from ~1.7 s to ~10 ms.

### Sessions (evaluation data for predictors)

Sessions use a protobuf contract (`proto/static_graph.proto`) over the C ABI. Hosts issue hundreds of thousands of
small queries per build, so JSON per call was the dominant cost. Graph builds have a protobuf entry point too
(`msbuild_graph_build_pb`); the JSON entry points remain for MSBuild's bridge and the CLI.

```c
uint8_t* msbuild_graph_build_pb(const uint8_t* request, size_t request_len, msbuild_graph_sdk_resolver resolver, void* context, size_t* response_len);
void* msbuild_graph_session_create(const uint8_t* request, size_t request_len, msbuild_graph_sdk_resolver resolver, void* context, uint8_t** response, size_t* response_len);
uint8_t* msbuild_graph_session_query(const void* session, const uint8_t* query, size_t query_len, size_t* response_len);
void msbuild_graph_session_free(void* session);
void msbuild_graph_free_bytes(uint8_t* buffer, size_t length);
```

The Rust message types are derived with prost directly in `src/proto.rs`, so building needs no `protoc`; they must stay
in sync with the `.proto` file. Hosts generate their bindings from the `.proto` (QuickBuild uses Grpc.Tools). This is
in-process FFI, not RPC; a gRPC service could expose the same messages out of process if a host needs that.

A session builds the graph and keeps every node's evaluation state, so hosts can query evaluated data lazily:
* properties
* target headers (all targets without tasks, in one query)
* one target with its tasks
* final items of a type
* `ExpandString`/`EvaluateCondition` equivalents

Large responses intern repeated strings (file paths, metadata names) into per-response tables.

Items are evaluated on demand per type. Item lists as of each item operation are cached per node: an operation only
sees other item types as of its own position, so these prefixes are deterministic and shared by all queries.

Build engines run [MSBuild Prediction](https://github.com/microsoft/MSBuildPrediction) predictors on every node, which
needs evaluation data, not just the graph. Instead of porting ~60 predictors to Rust, MSBuildPrediction gets an
evaluation abstraction (`IProjectData`, `IProjectItemData`, `IProjectTargetData`, `IProjectGraphNodeData`, ...) with a
`ProjectInstance` adapter. Predictors are migrated to it, while their existing `ProjectInstance` APIs stay as bridging
overloads. QuickBuild implements `IProjectData` over session queries, so the same C# predictors run on native
evaluations.

## Validation ("shadow mode")

`MSBUILDNATIVEGRAPHVALIDATION` makes every `ProjectGraph` also build the graph natively and compare nodes, edges,
project types, default targets, target lists, entry/root nodes, and failure parity:

| Value | Behavior |
|---|---|
| `log` | Report only (to `MSBUILDNATIVEGRAPHVALIDATIONLOG` as JSON lines, or stderr) |
| `throw` | Also throw on mismatch (not on `Unsupported`) |
| `strict` | Also throw on `Unsupported` |

Graphs built with a custom `ProjectInstanceFactoryFunc` are compared but only logged, since a factory may legitimately
change evaluation. `MSBUILDNATIVEGRAPHPATH` points at the native library.

Running the existing graph test suites with `MSBUILDNATIVEGRAPHVALIDATION=throw` validates every graph they build:
202 of 203 graphs match. The one exception is a test whose custom factory returns `null`, which is expected.

## Results so far

Warm runs on a developer machine. "Native" is the time spent in the native library.

| Graph | Nodes / edges | Managed `ProjectGraph` | Native | Parity |
|---|---|---|---|---|
| dotnet/msbuild repo (all projects) | 103 / 1402 | 588 ms | 95 ms | match |
| QuickBuild repo via QuickBuild parser v2 | 454 / 2178 | 1.3–1.6 s | ~250 ms (including host SDK probes) | match, incl. 2020 entry targets |

With predictions (QuickBuild repo, 52 predictors that support `IProjectData`), all 165,336 predictions match. End to
end, graph plus predictions takes ~2.0 s managed (1.3 s graph + 0.65 s predictions) vs ~1.1–1.3 s native (0.25 s
graph + 0.85–1.1 s predictions over session queries).

On a large customer repo (2213 nodes, 67,211 edges, Rush/JS plus C#), the graph and all 1,700,090 predictions match.
Graph construction takes ~1 s native vs 10.5–11.9 s managed. Graph plus predictions takes ~6.5 s native vs ~17 s
managed (with the JSON session protocol it was ~8.3 s native). Getting there required MSBuild-equivalent caching:
* glob results with excludes applied, shared across evaluations
* directory listings
* compiled exclude regexes
* item path keys

It also required a scalable allocator (mimalloc): with the system heap, parallel item evaluation from many host
threads was ~10× slower than its single-threaded cost.

With the protobuf session protocol, native predictions run at about managed speed (QuickBuild repo: 0.76–0.81 s vs
0.70–0.78 s; customer repo: 5.6 s vs 5.2–5.4 s). The remaining per-query overhead is mostly target task lookups (one
query per target whose tasks a predictor reads) and conditions.

## Building and trying it

```powershell
cd src\StaticGraph.Native
cargo test
cargo build --release          # artifacts\cargo\release\msbuild_static_graph.dll, msbuild-graph.exe

# CLI
..\..\artifacts\cargo\release\msbuild-graph.exe --tools <dotnet>\sdk\<version> path\to\dirs.proj -t:Build

# Shadow-validate MSBuild's graph tests
$env:MSBUILDNATIVEGRAPHPATH = "$PWD\..\..\artifacts\cargo\release\msbuild_static_graph.dll"
$env:MSBUILDNATIVEGRAPHVALIDATION = 'throw'
dotnet test ..\Build.UnitTests\Microsoft.Build.Engine.UnitTests.csproj -f net11.0 -- --filter-class "Microsoft.Build.Graph.UnitTests.ProjectGraphTests"
```

`MSBUILD_STATIC_GRAPH_DUMP_REQUEST=<file>` captures the exact request a host sent (graph builds and sessions), so it
can be replayed with `msbuild-graph --request <file>`. Add `--session-items None,Compile` to replay it as a session
and query those item types for every node in parallel, the way a host running predictors does. The output includes
item evaluation timings.

## Parse-result caching: file-access fingerprints (experiment)

A host can cache its parse result (graph + predictions) and reuse it while nothing the evaluation observed has
changed. The evaluator records every content read (project/import XML, `ReadAllText`, global.json), existence probe and
directory listing (globs, wildcard imports). `msbuild-graph ... --fingerprint-out fp.json` writes that set;
`--validate fp.json` times re-validating it; `--usn-checkpoint fp.json` / `--usn-validate fp.json` (Windows) validate
by reading the USN journal since a checkpoint instead.

The customer repo (2213 nodes) touches 6074 files read (33.8 MB), 16124 probes (13410 missing) and 36724 listed
directories. Validation times (warm, 24 logical cores), against ~9 s for the whole QuickBuild parse:

| Mode | Sequential | Parallel |
|---|---|---|
| Stat each path (dir mtime for listings) | 836 ms | 558 ms |
| One enumeration per parent directory | 889 ms | 300 ms |
| Re-list listed directories | 2.0 s | 0.98 s |
| Content hashes + re-list (timestamp independent) | 2.3 s | 1.0 s |
| USN journal since checkpoint | 4–10 ms | |

The journal check reads ~95k records in ~10 ms and needs no elevation (`FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`).
Unprivileged reads omit file names, so it records file ids of every existing dependency and its ancestors: a record
for one of those ids, an entry change in a listed directory, or the creation of a probed-missing name (resolved with
`OpenFileById`) invalidates. A QuickBuild parse and an edit-and-build of a project caused no invalidations; changed
reads, new files in globbed directories and created probe targets were detected.

Open items for a real implementation: checkpoint the journal before parsing; also fingerprint environment variables,
global properties, SDK resolver results and the host's own file accesses (managed predictors); listings of wildcard
imports (e.g. NuGet's `obj\<project>.*.props`) invalidate on any new entry unless matched against the pattern; a
cross-machine cache needs content-based keys (hashes or source control tree ids), not the journal.

## C# Native AOT port

[`src/StaticGraph.Aot`](../../src/StaticGraph.Aot) is a .NET 11 Native AOT port of the Rust parser, written to compare
the two. It's a standalone rewrite (no code shared with MSBuild) that uses current .NET constructs: span-based XML
parsing, `SearchValues`, stack/pool-backed string building, `FileSystemEnumerable` listings, `GetFileAttributesW` probes,
`ConcurrentDictionary` caches and a dedicated worker pool. It also caches parsed conditions; the same cache was added
to the Rust parser so the comparison is like for like (it made no measurable difference there). It has the same CLI
flags, JSON request and JSON response as `msbuild-graph`.

Parity: identical graphs (nodes and ids, edges, edge items/targets, node types, default targets, target lists) on the
MSBuild repo (33 entry projects, 99 nodes), QuickBuild (227 nodes; also Full mode with `-t:Build;Pack`, extra
properties and six item types with metadata) and the customer repo (2213 nodes / 67211 edges; also with five item
types including Compile/None/Content globs: 72 MB of JSON). The Rust graph tests are ported (15 tests).

Graph construction, in-process, single graph (first run in a fresh process, best of 3 processes; 24 logical cores):

| Repo | Rust | C# Native AOT | Speedup | Whole process (Rust / AOT) |
|---|---|---|---|---|
| MSBuild repo (99 nodes) | 102 ms | 32 ms | 3.1x | 140 / 76 ms |
| QuickBuild (227 nodes) | 124 ms | 40 ms | 3.1x | 164 / 82 ms |
| Customer repo (2213 nodes) | 983 ms | 489 ms | 2.0x | 1050 / 655 ms |

Repeated graph builds in one process: customer repo min 267 ms (AOT) vs 983 ms (Rust). With all of Compile/None/Content
evaluated (I/O bound: 36.9k directory listings) the AOT build is ~1.3x faster.

Cumulative CPU per phase on the customer repo (both use ~17 cores effectively): property/import evaluation (pass 1)
8.1 s (AOT) vs 14.0 s (Rust); XML parsing 1.3 s vs 1.0 s; items 0.67 s vs 0.51 s; globbing 0.27 s vs 0.13 s. So the
difference is in expression expansion and property evaluation, not I/O; the Rust parser's per-byte case-insensitive
SipHash hashing in its property tables and the extra `String` copies in expansion are the likely candidates (not
profiled).

GC configuration dominates the AOT results: workstation GC makes the customer repo ~3x slower (1.47 s), and DATAS
(the .NET 9+ default for Server GC) costs 1.3x there and 2.5-3x on the smaller repos, so the project sets Server GC with
`GarbageCollectionAdaptationMode=0`.

## Known gaps / next steps

* Solution entry points; `MatchOnMetadata`; registry properties (empty); some property functions (reported as `Unsupported`).
* Predictors that only support `ProjectInstance` (several QuickBuild-specific ones) can't run on native evaluations
  until they're migrated to `IProjectData`. The same applies to other QuickBuild parser code that reads
  `ProjectInstance`s directly.
* Native predictions now run faster than managed (QuickBuild repo 0.57 s vs 0.64 s; customer repo 4.9–5.0 s vs
  5.3–5.8 s), so remaining prediction time is mostly the predictors themselves. Target headers carry task names, so
  hosts fetch task conditions and parameters only for targets with tasks of interest (customer repo: 295k → 3.4k
  target queries).
* Unix paths (`\` → `/` adjustment in property values) are not emulated yet; development and validation were on Windows.
