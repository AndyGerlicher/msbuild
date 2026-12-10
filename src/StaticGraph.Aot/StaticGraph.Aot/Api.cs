using System.Diagnostics;
using System.Text.Encodings.Web;
using System.Text.Json;

namespace StaticGraph;

public sealed class EntryPointRequest
{
    public string ProjectPath { get; set; } = string.Empty;
    public SortedDictionary<string, string>? GlobalProperties { get; set; }
}

/// <summary>Describes the MSBuild installation/toolset to emulate.</summary>
public sealed class ToolsetRequest
{
    public string? ToolsPath { get; set; }
    public string? ExtensionsPath { get; set; }
    public string? SdksPath { get; set; }
    public string? MsBuildVersion { get; set; }
    public SortedDictionary<string, string>? Properties { get; set; }
    public SortedDictionary<string, string>? ReservedProperties { get; set; }
    public SortedDictionary<string, string>? Environment { get; set; }
}

/// <summary>Same shape as the Rust parser's JSON GraphRequest.</summary>
public sealed class GraphRequest
{
    public List<EntryPointRequest> EntryPoints { get; set; } = [];
    public SortedDictionary<string, string> GlobalProperties { get; set; } = new(StringComparer.Ordinal);
    public List<string>? EntryTargets { get; set; }
    public bool? ComputeTargetLists { get; set; }
    public string? GraphMode { get; set; }
    public int? MaxDegreeOfParallelism { get; set; }
    public ToolsetRequest Toolset { get; set; } = new();
    public string? NuGetPackagesPath { get; set; }
    public List<string> SdksPaths { get; set; } = [];
    public List<string> PropertiesToReturn { get; set; } = [];
    public List<string> ItemTypesToReturn { get; set; } = [];
    public bool? IncludeItemMetadata { get; set; }
    public List<string> TargetsToCheck { get; set; } = [];

    public static GraphRequest FromJson(string json)
    {
        using JsonDocument doc = JsonDocument.Parse(json);
        JsonElement r = doc.RootElement;
        var req = new GraphRequest();
        if (Prop(r, "entryPoints") is { ValueKind: JsonValueKind.Array } eps)
        {
            foreach (JsonElement ep in eps.EnumerateArray())
            {
                req.EntryPoints.Add(new EntryPointRequest
                {
                    ProjectPath = Str(Prop(ep, "projectPath")) ?? string.Empty,
                    GlobalProperties = Map(Prop(ep, "globalProperties")),
                });
            }
        }

        req.GlobalProperties = Map(Prop(r, "globalProperties")) ?? new(StringComparer.Ordinal);
        req.EntryTargets = List(Prop(r, "entryTargets"));
        req.ComputeTargetLists = Prop(r, "computeTargetLists") is { ValueKind: JsonValueKind.True or JsonValueKind.False } b ? b.GetBoolean() : null;
        req.GraphMode = Str(Prop(r, "graphMode"));
        req.MaxDegreeOfParallelism = Prop(r, "maxDegreeOfParallelism") is { ValueKind: JsonValueKind.Number } n ? n.GetInt32() : null;
        req.NuGetPackagesPath = Str(Prop(r, "nugetPackagesPath"));
        req.SdksPaths = List(Prop(r, "sdksPaths")) ?? [];
        req.PropertiesToReturn = List(Prop(r, "propertiesToReturn")) ?? [];
        req.ItemTypesToReturn = List(Prop(r, "itemTypesToReturn")) ?? [];
        req.IncludeItemMetadata = Prop(r, "includeItemMetadata") is { ValueKind: JsonValueKind.True or JsonValueKind.False } m ? m.GetBoolean() : null;
        req.TargetsToCheck = List(Prop(r, "targetsToCheck")) ?? [];
        if (Prop(r, "toolset") is { ValueKind: JsonValueKind.Object } ts)
        {
            req.Toolset = new ToolsetRequest
            {
                ToolsPath = Str(Prop(ts, "toolsPath")),
                ExtensionsPath = Str(Prop(ts, "extensionsPath")),
                SdksPath = Str(Prop(ts, "sdksPath")),
                MsBuildVersion = Str(Prop(ts, "msbuildVersion")),
                Properties = Map(Prop(ts, "properties")),
                ReservedProperties = Map(Prop(ts, "reservedProperties")),
                Environment = Map(Prop(ts, "environment")),
            };
        }

        return req;

        static JsonElement? Prop(JsonElement e, string name) => e.ValueKind == JsonValueKind.Object && e.TryGetProperty(name, out JsonElement v) ? v : null;
        static string? Str(JsonElement? e) => e is { ValueKind: JsonValueKind.String } s ? s.GetString() : null;
        static List<string>? List(JsonElement? e) => e is { ValueKind: JsonValueKind.Array } a ? [.. a.EnumerateArray().Select(x => x.GetString() ?? string.Empty)] : null;
        static SortedDictionary<string, string>? Map(JsonElement? e)
        {
            if (e is not { ValueKind: JsonValueKind.Object } o)
            {
                return null;
            }

            var d = new SortedDictionary<string, string>(StringComparer.Ordinal);
            foreach (JsonProperty p in o.EnumerateObject())
            {
                d[p.Name] = p.Value.GetString() ?? string.Empty;
            }

            return d;
        }
    }
}

public sealed class GraphStats
{
    public double ElapsedMs;
    public int Evaluations;
    public int FilesParsed;
    public int Imports;
    public int SdkResolutions;
    public double SdkResolveMs;
    public double XmlParseMs;
    public double Pass1Ms;
    public double Pass2Ms;
    public double ItemsMs;
    public int FsProbes;
    public double GlobMs;
    public int GlobDirectoriesListed;
}

public sealed class NodeOut
{
    public int Id;
    public string ProjectPath = string.Empty;
    public SortedDictionary<string, string> GlobalProperties = new(StringComparer.Ordinal);
    public ProjectType ProjectType;
    public List<string> DefaultTargets = [];
    public List<int> References = [];
    public List<string>? Targets;
    public List<string> ExistingTargets = [];
    public SortedDictionary<string, string> Properties = new(StringComparer.Ordinal);
    public SortedDictionary<string, List<(string Include, SortedDictionary<string, string> Metadata)>> Items = new(StringComparer.Ordinal);
}

public sealed record EdgeOut(int From, int To, string ItemType, string Targets);

public sealed class GraphResponse
{
    public EvalException? Error;
    public List<NodeOut> Nodes = [];
    public List<EdgeOut> Edges = [];
    public List<int> EntryPointNodes = [];
    public List<int> RootNodes = [];
    public GraphStats Stats = new();
    public List<string> Approximations = [];

    private static readonly JsonWriterOptions s_options = new() { Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping };

    public void WriteJson(Stream stream, bool indented)
    {
        using var w = new Utf8JsonWriter(stream, s_options with { Indented = indented });
        w.WriteStartObject();
        if (Error is not null)
        {
            w.WriteStartObject("error");
            w.WriteString("kind", Error.Kind.ToString());
            w.WriteString("message", Error.Message);
            if (Error.File is not null)
            {
                w.WriteString("file", Error.File);
            }

            w.WriteEndObject();
        }

        w.WriteStartArray("nodes");
        foreach (NodeOut n in Nodes)
        {
            w.WriteStartObject();
            w.WriteNumber("id", n.Id);
            w.WriteString("projectPath", n.ProjectPath);
            WriteMap(w, "globalProperties", n.GlobalProperties);
            w.WriteString("projectType", n.ProjectType.ToString());
            WriteStrings(w, "defaultTargets", n.DefaultTargets);
            w.WriteStartArray("references");
            n.References.ForEach(w.WriteNumberValue);
            w.WriteEndArray();
            if (n.Targets is not null)
            {
                WriteStrings(w, "targets", n.Targets);
            }

            if (n.ExistingTargets.Count > 0)
            {
                WriteStrings(w, "existingTargets", n.ExistingTargets);
            }

            if (n.Properties.Count > 0)
            {
                WriteMap(w, "properties", n.Properties);
            }

            if (n.Items.Count > 0)
            {
                w.WriteStartObject("items");
                foreach ((string type, List<(string Include, SortedDictionary<string, string> Metadata)> items) in n.Items)
                {
                    w.WriteStartArray(type);
                    foreach ((string include, SortedDictionary<string, string> metadata) in items)
                    {
                        w.WriteStartObject();
                        w.WriteString("include", include);
                        if (metadata.Count > 0)
                        {
                            WriteMap(w, "metadata", metadata);
                        }

                        w.WriteEndObject();
                    }

                    w.WriteEndArray();
                }

                w.WriteEndObject();
            }

            w.WriteEndObject();
        }

        w.WriteEndArray();
        w.WriteStartArray("edges");
        foreach (EdgeOut e in Edges)
        {
            w.WriteStartObject();
            w.WriteNumber("from", e.From);
            w.WriteNumber("to", e.To);
            w.WriteString("itemType", e.ItemType);
            if (e.Targets.Length > 0)
            {
                w.WriteString("targets", e.Targets);
            }

            w.WriteEndObject();
        }

        w.WriteEndArray();
        w.WriteStartArray("entryPointNodes");
        EntryPointNodes.ForEach(w.WriteNumberValue);
        w.WriteEndArray();
        w.WriteStartArray("rootNodes");
        RootNodes.ForEach(w.WriteNumberValue);
        w.WriteEndArray();
        w.WriteStartObject("stats");
        w.WriteNumber("elapsedMs", Stats.ElapsedMs);
        w.WriteNumber("evaluations", Stats.Evaluations);
        w.WriteNumber("filesParsed", Stats.FilesParsed);
        w.WriteNumber("imports", Stats.Imports);
        w.WriteNumber("sdkResolutions", Stats.SdkResolutions);
        w.WriteNumber("sdkResolveMs", Stats.SdkResolveMs);
        w.WriteNumber("xmlParseMs", Stats.XmlParseMs);
        w.WriteNumber("pass1Ms", Stats.Pass1Ms);
        w.WriteNumber("pass2Ms", Stats.Pass2Ms);
        w.WriteNumber("itemsMs", Stats.ItemsMs);
        w.WriteNumber("fsProbes", Stats.FsProbes);
        w.WriteNumber("globMs", Stats.GlobMs);
        w.WriteNumber("globDirectoriesListed", Stats.GlobDirectoriesListed);
        w.WriteEndObject();
        if (Approximations.Count > 0)
        {
            WriteStrings(w, "approximations", Approximations);
        }

        w.WriteEndObject();

        static void WriteMap(Utf8JsonWriter w, string name, SortedDictionary<string, string> map)
        {
            w.WriteStartObject(name);
            foreach ((string k, string v) in map)
            {
                w.WriteString(k, v);
            }

            w.WriteEndObject();
        }

        static void WriteStrings(Utf8JsonWriter w, string name, List<string> values)
        {
            w.WriteStartArray(name);
            values.ForEach(w.WriteStringValue);
            w.WriteEndArray();
        }
    }
}

/// <summary>Request/response API (same contract as the Rust parser's JSON API).</summary>
public static class Api
{
    private static double Ms(long ticks) => ticks * 1000.0 / Stopwatch.Frequency;

    private static (List<KeyValuePair<string, string>> Normal, List<KeyValuePair<string, string>> Reserved, FnEnv Env, List<string> SdkPaths) DeriveToolset(ToolsetRequest req)
    {
        string tools = (req.ToolsPath ?? string.Empty).TrimEnd('/', '\\');
        string extensions = req.ExtensionsPath ?? tools;
        string sdks = req.SdksPath ?? Environment.GetEnvironmentVariable("MSBuildSDKsPath") ?? (tools.Length == 0 ? string.Empty : Paths.Combine(tools, "Sdks"));
        string version = req.MsBuildVersion ?? "18.0.0";
        string cwd = Environment.CurrentDirectory;

        List<KeyValuePair<string, string>> toolset;
        if (req.Properties is not null)
        {
            toolset = [.. req.Properties];
        }
        else
        {
            toolset =
            [
                new("MSBuildExtensionsPath", extensions),
                new("MSBuildExtensionsPath32", extensions),
                new("MSBuildExtensionsPath64", extensions),
                new("MSBuildSDKsPath", sdks),
                new("RoslynTargetsPath", tools.Length == 0 ? string.Empty : Paths.Combine(tools, "Roslyn")),
                new("VisualStudioVersion", "18.0"),
            ];
            if (Environment.GetEnvironmentVariable("LOCALAPPDATA") is { } local)
            {
                toolset.Add(new("MSBuildUserExtensionsPath", Paths.Combine(Paths.Combine(local, "Microsoft"), "MSBuild")));
            }
        }

        List<KeyValuePair<string, string>> reserved = req.ReservedProperties is not null
            ? [.. req.ReservedProperties]
            :
            [
                new("MSBuildBinPath", tools),
                new("MSBuildToolsPath", tools),
                new("MSBuildToolsPath32", tools),
                new("MSBuildToolsPath64", tools),
                new("MSBuildToolsVersion", "Current"),
                new("MSBuildToolsRoot", Paths.DirectoryName(tools) ?? string.Empty),
                new("MSBuildRuntimeType", "Core"),
                new("MSBuildVersion", version),
                new("MSBuildAssemblyVersion", "15.1.0.0"),
                new("MSBuildStartupDirectory", cwd),
                new("MSBuildNodeCount", "1"),
                new("MSBuildProgramFiles32", Environment.GetEnvironmentVariable("ProgramFiles(x86)") ?? string.Empty),
                new("MSBuildFrameworkToolsPath", string.Empty),
                new("MSBuildInteractive", "false"),
            ];

        List<KeyValuePair<string, string>> envPairs;
        if (req.Environment is not null)
        {
            envPairs = [.. req.Environment];
        }
        else
        {
            envPairs = [];
            foreach (System.Collections.DictionaryEntry e in Environment.GetEnvironmentVariables())
            {
                envPairs.Add(new((string)e.Key, (string?)e.Value ?? string.Empty));
            }
        }

        var reservedNames = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        foreach (KeyValuePair<string, string> kv in reserved)
        {
            reservedNames.Add(kv.Key);
        }

        var normal = envPairs.FindAll(kv => Evaluator.IsValidPropertyName(kv.Key) && !Evaluator.IsPerProjectReserved(kv.Key) && !reservedNames.Contains(kv.Key));
        normal.AddRange(toolset);

        string sdksEffective = toolset.Find(kv => Ci.Eq(kv.Key, "MSBuildSDKsPath")) is { Key: not null } s ? Escaping.Unescape(s.Value) : sdks;
        string toolsEffective = reserved.Find(kv => Ci.Eq(kv.Key, "MSBuildToolsPath")) is { Key: not null } t ? Escaping.Unescape(t.Value) : tools;
        var env = new FnEnv(toolsEffective, extensions, sdksEffective);
        List<string> sdkPaths = sdksEffective.Length == 0 ? [] : [sdksEffective];
        return (normal, reserved, env, sdkPaths);
    }

    /// <summary>Builds the graph. Errors are reported in <see cref="GraphResponse.Error"/>.</summary>
    public static GraphResponse Run(GraphRequest req)
    {
        long start = Stopwatch.GetTimestamp();
        var resp = new GraphResponse();
        Shared? shared = null;
        int probesBefore = Paths.Probes, globDirsBefore = Glob.DirsListed;
        long globTicksBefore = Glob.Ticks;
        try
        {
            (List<KeyValuePair<string, string>> normal, List<KeyValuePair<string, string>> reserved, FnEnv fnEnv, List<string> sdkPaths) = DeriveToolset(req.Toolset);
            Paths.ClearFsCache();
            sdkPaths.AddRange(req.SdksPaths);
            shared = new Shared(new SdkResolver(sdkPaths, req.NuGetPackagesPath), fnEnv, normal, reserved);
            if (req.EntryPoints.Count == 0)
            {
                // Matches ProjectGraph: no entry points is an empty graph.
                return resp;
            }

            var entryPoints = new List<EntryPoint>();
            foreach (EntryPointRequest e in req.EntryPoints)
            {
                var props = new GlobalProps();
                foreach ((string k, string v) in req.GlobalProperties)
                {
                    props.Set(k, v);
                }

                if (e.GlobalProperties is not null)
                {
                    foreach ((string k, string v) in e.GlobalProperties)
                    {
                        props.Set(k, v);
                    }
                }

                entryPoints.Add(new EntryPoint(e.ProjectPath, props));
            }

            GraphMode mode = req.GraphMode?.ToLowerInvariant() switch
            {
                null or "partial" => GraphMode.Partial,
                "full" => GraphMode.Full,
                string m => throw new EvalException(ErrorKind.InvalidRequest, $"Unknown graph mode '{m}'"),
            };

            var opts = new GraphOptions
            {
                EntryPoints = entryPoints,
                Mode = mode,
                EntryTargets = req.ComputeTargetLists == false ? null : req.EntryTargets ?? [],
                ExtraProperties = req.PropertiesToReturn,
                ExtraItemTypes = req.ItemTypesToReturn,
                Parallelism = req.MaxDegreeOfParallelism ?? Environment.ProcessorCount,
            };

            ProjectGraph graph = GraphBuilder.Build(shared, opts);
            bool includeMd = req.IncludeItemMetadata ?? true;
            for (int i = 0; i < graph.Nodes.Count; i++)
            {
                GraphNode n = graph.Nodes[i];
                var node = new NodeOut
                {
                    Id = i,
                    ProjectPath = n.Eval.Path,
                    ProjectType = n.ProjectType,
                    DefaultTargets = n.Eval.DefaultTargets,
                    References = n.References,
                    Targets = graph.TargetLists?[i],
                    ExistingTargets = req.TargetsToCheck.FindAll(n.Eval.HasTarget),
                };
                foreach (KeyValuePair<string, string> kv in n.Config.Props.Entries)
                {
                    node.GlobalProperties[kv.Key] = kv.Value;
                }

                foreach (string p in req.PropertiesToReturn)
                {
                    node.Properties[p] = n.Eval.Prop(p);
                }

                foreach (string t in req.ItemTypesToReturn)
                {
                    var list = new List<(string, SortedDictionary<string, string>)>();
                    foreach (Item it in n.Eval.ItemsOf(t))
                    {
                        var md = new SortedDictionary<string, string>(StringComparer.Ordinal);
                        if (includeMd)
                        {
                            it.Defaults?.ForEach(kv => md[kv.Key] = Escaping.Unescape(kv.Value));
                            it.Metadata?.ForEach(kv => md[kv.Key] = Escaping.Unescape(kv.Value));
                        }

                        list.Add((it.EvaluatedInclude, md));
                    }

                    node.Items[t] = list;
                }

                resp.Nodes.Add(node);
            }

            foreach (((int from, int to), EdgeItem e) in graph.Edges)
            {
                resp.Edges.Add(new EdgeOut(from, to, e.ItemType, e.Targets));
            }

            resp.Edges.Sort(static (a, b) => a.From != b.From ? a.From.CompareTo(b.From) : a.To.CompareTo(b.To));
            resp.EntryPointNodes = graph.EntryPoints;
            resp.RootNodes = graph.Roots;
        }
        catch (EvalException e)
        {
            resp.Error = e;
        }
        catch (Exception e)
        {
            resp.Error = new EvalException(ErrorKind.Internal, e.ToString());
        }
        finally
        {
            resp.Stats = new GraphStats
            {
                ElapsedMs = Ms(Stopwatch.GetTimestamp() - start),
                Evaluations = shared?.Stats.Evaluations ?? 0,
                FilesParsed = shared?.Stats.FilesParsed ?? 0,
                Imports = shared?.Stats.Imports ?? 0,
                SdkResolutions = shared?.Sdk.Resolutions ?? 0,
                SdkResolveMs = Ms(shared?.Sdk.ResolveTicks ?? 0),
                XmlParseMs = Ms(shared?.Stats.ParseTicks ?? 0),
                Pass1Ms = Ms(shared?.Stats.Pass1Ticks ?? 0),
                Pass2Ms = Ms(shared?.Stats.Pass2Ticks ?? 0),
                ItemsMs = Ms(shared?.Stats.ItemsTicks ?? 0),
                FsProbes = Paths.Probes - probesBefore,
                GlobMs = Ms(Glob.Ticks - globTicksBefore),
                GlobDirectoriesListed = Glob.DirsListed - globDirsBefore,
            };
            if (shared is not null)
            {
                resp.Approximations = [.. shared.FnEnv.Approximations.Keys.Order(StringComparer.Ordinal)];
            }
        }

        return resp;
    }
}
