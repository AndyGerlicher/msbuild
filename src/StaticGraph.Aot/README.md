# StaticGraph.Aot (prototype)

C# / .NET 11 Native AOT port of the Rust static graph parser in [`src/StaticGraph.Native`](../StaticGraph.Native), built to
compare the two implementations. It does not share code with MSBuild; it's a standalone, span-heavy rewrite of the Rust
evaluator (properties, imports, SDKs, conditions, property functions, lazy item evaluation) and graph builder. See
[documentation/specs/static-graph-native-parser.md](../../documentation/specs/static-graph-native-parser.md#c-native-aot-port).

The directory has its own `Directory.Build.props`/`Directory.Packages.props`, so it builds outside the repo's Arcade
infrastructure.

```powershell
dotnet test StaticGraph.Aot.Tests                          # unit + end-to-end tests (JIT)
dotnet publish StaticGraph.Aot -c Release -r win-x64       # NativeAOT: ..\..\artifacts\StaticGraph.Aot\publish\StaticGraph.Aot\release_win-x64\msbuild-graph-aot.exe
```

`msbuild-graph-aot` accepts the same flags and JSON request (`--request`) as the Rust `msbuild-graph` CLI and writes the
same JSON response shape (`--json`, or `--out <file>`), so outputs can be diffed directly. `--repeat N` reports timings.

Runtime configuration that matters (see the csproj): Server GC, non-concurrent, and DATAS off
(`GarbageCollectionAdaptationMode=0`). Graph construction is a short, allocation-heavy burst on all cores; workstation
GC is ~3x slower and DATAS (which starts with one heap) ~1.3-3x slower.

`MSBUILD_GRAPH_AOT_NO_CONDITION_CACHE=1` disables the parsed-condition cache (the Rust parser honors
`MSBUILD_GRAPH_NO_CONDITION_CACHE=1`).
