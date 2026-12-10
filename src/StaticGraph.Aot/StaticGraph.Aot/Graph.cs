using System.Collections.Concurrent;
using System.Xml;

namespace StaticGraph;

public enum ProjectType
{
    OuterBuild,
    InnerBuild,
    NonMultitargeting,
}

internal enum GraphMode
{
    Partial,
    Full,
}

internal sealed record EntryPoint(string Path, GlobalProps GlobalProps);

internal sealed class GraphOptions
{
    public required List<EntryPoint> EntryPoints { get; init; }
    public GraphMode Mode { get; init; }

    /// <summary>Null: don't compute target lists. Empty: default targets.</summary>
    public List<string>? EntryTargets { get; init; }
    public List<string> ExtraProperties { get; init; } = [];
    public List<string> ExtraItemTypes { get; init; } = [];
    public int Parallelism { get; init; } = Environment.ProcessorCount;
}

internal readonly struct ConfigKey(string path, GlobalProps props) : IEquatable<ConfigKey>
{
    public readonly string Path = path;
    public readonly GlobalProps Props = props;

    public bool Equals(ConfigKey other) => Ci.Eq(Path, other.Path) && Props.Equals(other.Props);

    public override bool Equals(object? obj) => obj is ConfigKey k && Equals(k);

    public override int GetHashCode() => HashCode.Combine(StringComparer.OrdinalIgnoreCase.GetHashCode(Path), Props.GetHashCode());
}

/// <summary>The item that produced an edge (ProjectReference, synthesized inner-build or transitive reference).</summary>
internal sealed record EdgeItem(string ItemType, string Include, string Targets);

internal sealed record ReferenceInfo(ConfigKey Config, EdgeItem Item);

internal sealed record ParsedProject(ConfigKey Config, EvaluatedProject Eval, ProjectType ProjectType, List<ReferenceInfo> References);

internal sealed class GraphNode(ConfigKey config, EvaluatedProject eval, ProjectType projectType, List<int> references, List<int> referencing)
{
    public readonly ConfigKey Config = config;
    public readonly EvaluatedProject Eval = eval;
    public readonly ProjectType ProjectType = projectType;
    public readonly List<int> References = references;
    public readonly List<int> Referencing = referencing;
}

internal sealed class ProjectGraph(List<GraphNode> nodes, Dictionary<(int, int), EdgeItem> edges, List<int> entryPoints, List<int> roots)
{
    public readonly List<GraphNode> Nodes = nodes;
    public readonly Dictionary<(int From, int To), EdgeItem> Edges = edges;
    public readonly List<int> EntryPoints = entryPoints;
    public readonly List<int> Roots = roots;
    public List<List<string>>? TargetLists;
}

/// <summary>
/// Static graph construction: a port of Microsoft.Build.Graph.GraphBuilder, ProjectInterpretation and
/// ProjectGraph.GetTargetLists, operating on native evaluations.
/// </summary>
internal sealed class GraphBuilder
{
    public const string ProjectReference = "ProjectReference";
    public const string ProjectReferenceTargets = "ProjectReferenceTargets";
    public const string InnerBuildReference = "_ProjectSelfReference";
    public const string TransitiveReference = "_TransitiveProjectReference";
    private const string DefaultTargetsMarker = ".default";
    private const string PrtOrDefaultMarker = ".projectReferenceTargetsOrDefaultTargets";

    private static readonly string[] s_graphProperties =
    [
        "InnerBuildProperty", "InnerBuildPropertyValues", "CurrentSolutionConfigurationContents", "EnableDynamicPlatformResolution",
        "Platform", "Platforms", "PlatformLookupTable", "ShouldUnsetParentConfigurationAndPlatform",
        "AddTransitiveProjectReferencesInStaticGraph", "UsingMicrosoftNETSdk", "DisableTransitiveProjectReferences",
        "TargetFramework", "TargetFrameworks",
    ];

    private readonly Shared _shared;
    private readonly GraphMode _mode;
    private readonly ExtractSpec _extract;
    private readonly ConcurrentDictionary<ConfigKey, ParsedProject> _parsed = new();
    private readonly ConcurrentDictionary<ConfigKey, byte> _visited = new();
    private readonly ConcurrentDictionary<string, Lazy<EvaluatedProject>> _noGlobalsCache = new(StringComparer.OrdinalIgnoreCase);
    private Exception? _error;

    private GraphBuilder(Shared shared, GraphMode mode, ExtractSpec extract)
    {
        _shared = shared;
        _mode = mode;
        _extract = extract;
    }

    // ------------------------------------------------------------------------------------------------- helpers

    private static bool ValidBooleanTrue(string s) => s.Trim().ToLowerInvariant() is "true" or "on" or "yes" or "!false" or "!off" or "!no";

    private static bool ValidBooleanFalse(string s) => s.Trim().ToLowerInvariant() is "false" or "off" or "no" or "!true" or "!on" or "!yes";

    /// <summary><c>ConversionUtilities.ConvertStringToBool(s, nullOrWhitespaceIsFalse: true)</c>.</summary>
    private static bool MsBuildStringIsTrue(string s)
    {
        if (string.IsNullOrWhiteSpace(s))
        {
            return false;
        }

        if (ValidBooleanTrue(s))
        {
            return true;
        }

        return ValidBooleanFalse(s)
            ? false
            : throw EvalException.Invalid($"The string \"{s}\" cannot be converted to a boolean (true/false) value.");
    }

    /// <summary><c>ExpressionShredder.SplitSemiColonSeparatedList</c>.</summary>
    private static string[] SplitSemicolon(string s) => s.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries);

    /// <summary><c>PropertyParser.GetTableWithEscaping</c> over a <c>;</c>-split (RemoveEmptyEntries) string.</summary>
    internal static List<KeyValuePair<string, string>> SplitPropertyPairs(string syntax, string s)
    {
        var output = new List<KeyValuePair<string, string>>();
        if (s.Length == 0)
        {
            return output;
        }

        var list = new List<(string Name, List<string> Values)>();
        foreach (string entry in s.Split(';', StringSplitOptions.RemoveEmptyEntries))
        {
            int eq = entry.IndexOf('=');
            if (eq >= 0)
            {
                string name = entry[..eq].Trim();
                if (name.Length == 0)
                {
                    throw EvalException.Invalid($"MSB4177: Invalid property. \"{syntax}\" {s}");
                }

                list.Add((name, [Escaping.Escape(entry[(eq + 1)..].Trim())]));
            }
            else if (list.Count > 0)
            {
                list[^1].Values.Add(Escaping.Escape(entry.Trim()));
            }
            else
            {
                throw EvalException.Invalid($"MSB4177: Invalid property. \"{syntax}\" {s}");
            }
        }

        foreach ((string k, List<string> v) in list)
        {
            string joined = string.Join(';', v);
            int idx = output.FindIndex(e => Ci.Eq(e.Key, k));
            if (idx >= 0)
            {
                output[idx] = new(output[idx].Key, joined);
            }
            else
            {
                output.Add(new(k, joined));
            }
        }

        return output;
    }

    private static string[] SplitNames(string s) => s.Split(';', StringSplitOptions.RemoveEmptyEntries);

    /// <summary><c>PlatformNegotiation.GetNearestPlatform</c>.</summary>
    internal static string GetNearestPlatform(string overrideValue, string referencedPlatform, string referencedPlatforms, string referencedLookup, string currentLookup, string currentPlatform)
    {
        static List<(string K, string V)>? Table(string s)
        {
            if (s.Length == 0)
            {
                return null;
            }

            var t = new List<(string, string)>();
            foreach (string e in s.Trim().Split(';', StringSplitOptions.RemoveEmptyEntries))
            {
                string[] kv = e.Trim().Split('=');
                if (kv.Length != 2 || kv[0].Length == 0 || kv[1].Length == 0)
                {
                    return null;
                }

                t.Add((kv[0], kv[1]));
            }

            return t;
        }

        static string? Lookup(List<(string K, string V)>? t, string k)
        {
            if (t is null)
            {
                return null;
            }

            for (int i = t.Count - 1; i >= 0; i--)
            {
                if (Ci.Eq(t[i].K, k))
                {
                    return t[i].V;
                }
            }

            return null;
        }

        List<(string, string)>? currentTable = Table(currentLookup);
        if (referencedPlatforms.Length == 0 && referencedPlatform.Length == 0)
        {
            return string.Empty;
        }

        List<(string, string)>? refTable = Table(referencedLookup);
        string[] platforms = referencedPlatforms.Split(';', StringSplitOptions.RemoveEmptyEntries);
        bool Contains(string p) => Array.Exists(platforms, x => Ci.Eq(x, p));

        string result = string.Empty;
        if (overrideValue.Length > 0)
        {
            result = overrideValue;
        }
        else if (referencedPlatform.Length > 0 && Ci.Eq(referencedPlatform, currentPlatform))
        {
        }
        else if (Contains(currentPlatform))
        {
            result = currentPlatform;
        }
        else if (Lookup(refTable, currentPlatform) is { } v1 && Contains(v1))
        {
            result = v1;
        }
        else if (Lookup(currentTable, currentPlatform) is { } v2 && Contains(v2))
        {
            result = v2;
        }
        else if (Contains("AnyCPU"))
        {
            result = "AnyCPU";
        }

        if (referencedPlatform.Length > 0 && Ci.Eq(referencedPlatform, result))
        {
            result = string.Empty;
        }

        return result;
    }

    /// <summary>Parsed <c>CurrentSolutionConfigurationContents</c>.</summary>
    private sealed class SolutionConfiguration
    {
        public readonly Dictionary<string, string> ByGuid = new(StringComparer.OrdinalIgnoreCase);
        public readonly Dictionary<string, string> ByPath = new(StringComparer.OrdinalIgnoreCase);

        public static SolutionConfiguration Parse(string xml)
        {
            var sc = new SolutionConfiguration();
            try
            {
                using var reader = XmlReader.Create(new StringReader(xml), new XmlReaderSettings { DtdProcessing = DtdProcessing.Ignore });
                while (reader.Read())
                {
                    if (reader.NodeType == XmlNodeType.Element && reader.LocalName == "ProjectConfiguration")
                    {
                        string? guid = reader.GetAttribute("Project");
                        string? path = reader.GetAttribute("AbsolutePath");
                        string text = reader.IsEmptyElement ? string.Empty : reader.ReadElementContentAsString();
                        if (guid is not null)
                        {
                            sc.ByGuid[guid] = text;
                        }

                        if (path is not null)
                        {
                            sc.ByPath[Paths.Normalize(path)] = text;
                        }
                    }
                }
            }
            catch (XmlException e)
            {
                throw EvalException.Invalid($"Invalid solution configuration: {e.Message}");
            }

            return sc;
        }
    }

    // ------------------------------------------------------------------------------------------------- discovery

    private EvaluatedProject Eval(string path, GlobalProps props) => Evaluator.Evaluate(_shared, path, props, _extract);

    /// <summary>Evaluation with no global properties (platform negotiation, Full-mode TargetFramework discovery), cached.</summary>
    private EvaluatedProject EvalNoGlobals(string path) =>
        _noGlobalsCache.GetOrAdd(path, p => new Lazy<EvaluatedProject>(() => Eval(p, new GlobalProps()))).Value;

    private ParsedProject Parse(ConfigKey cfg)
    {
        EvaluatedProject eval = Eval(cfg.Path, cfg.Props);
        ProjectType type = GetProjectType(eval);
        List<ReferenceInfo> references = GetReferences(eval, type);
        foreach (ReferenceInfo r in references)
        {
            if (r.Config.Path.EndsWith(".sln", StringComparison.OrdinalIgnoreCase) || r.Config.Path.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase))
            {
                throw new EvalException(ErrorKind.InvalidProject,
                    $"MSB4263: Project \"{eval.Path}\" has a reference to solution file \"{r.Config.Path}\". Referencing solutions is not supported in static graph.");
            }
        }

        return new ParsedProject(cfg, eval, type, references);
    }

    private List<ReferenceInfo> GetReferences(EvaluatedProject requester, ProjectType ptype)
    {
        string innerPropName = requester.Prop("InnerBuildProperty");
        IReadOnlyList<Item> items;
        bool usePrModifier;
        string? undefineInner;
        switch (ptype)
        {
            case ProjectType.OuterBuild:
                {
                    string values = requester.Prop(requester.Prop("InnerBuildPropertyValues"));
                    var synthesized = new List<Item>();
                    foreach (string v in SplitSemicolon(values))
                    {
                        var it = new Item(Escaping.Escape(requester.Path), requester.Path, string.Empty, null);
                        it.SetMetadata("Properties", Escaping.Escape($"{innerPropName}={v}"));
                        synthesized.Add(it);
                    }

                    items = synthesized;
                    usePrModifier = false;
                    undefineInner = null;
                    break;
                }

            case ProjectType.InnerBuild:
                items = requester.ItemsOf(ProjectReference);
                usePrModifier = true;
                undefineInner = innerPropName;
                break;
            default:
                items = requester.ItemsOf(ProjectReference);
                usePrModifier = true;
                undefineInner = null;
                break;
        }

        string itemType = ptype == ProjectType.OuterBuild ? InnerBuildReference : ProjectReference;
        string slnXml = requester.Prop("CurrentSolutionConfigurationContents");
        SolutionConfiguration? solution = string.IsNullOrWhiteSpace(slnXml) ? null : SolutionConfiguration.Parse(slnXml);
        bool dynamicPlatforms = ValidBooleanTrue(requester.Prop("EnableDynamicPlatformResolution"));

        var output = new List<ReferenceInfo>(items.Count);
        foreach (Item item in items)
        {
            if (item.MetadataValue("ToolsVersion").Length > 0)
            {
                throw EvalException.Invalid(
                    $"MSB4250: ProjectGraph does not support ProjectReference items with the ToolsVersion metadata set. Found ProjectReference \"{item.EvaluatedInclude}\" with ToolsVersion in file \"{requester.Path}\"");
            }

            string refPath = ptype == ProjectType.OuterBuild ? requester.Path : item.FullPath;
            GlobalProps props = GlobalPropertiesForItem(item, requester.GlobalProps, usePrModifier, undefineInner);

            bool configurationDefined = false;
            if (solution is not null)
            {
                string guid = item.MetadataValue("Project");
                if (solution.ByGuid.TryGetValue(guid, out string? cfg) || solution.ByPath.TryGetValue(refPath, out cfg))
                {
                    string[] parts = cfg.Split('|');
                    props.Set("Configuration", parts[0]);
                    if (parts.Length > 1)
                    {
                        props.Set("Platform", parts[1]);
                    }
                    else
                    {
                        props.Remove("Platform");
                    }

                    configurationDefined = true;
                }
                else if (!ValidBooleanFalse(requester.Prop("ShouldUnsetParentConfigurationAndPlatform")))
                {
                    props.Remove("Configuration");
                    props.Remove("Platform");
                }
                else
                {
                    configurationDefined = true;
                }
            }

            if (dynamicPlatforms && !configurationDefined && !item.HasMetadata("SetPlatform"))
            {
                EvaluatedProject referenced = EvalNoGlobals(refPath);
                string selected = GetNearestPlatform(
                    item.MetadataValue("OverridePlatformNegotiationValue"),
                    referenced.Prop("Platform"),
                    referenced.Prop("Platforms"),
                    referenced.Prop("PlatformLookupTable"),
                    requester.Prop("PlatformLookupTable"),
                    requester.Prop("Platform"));
                if (selected.Length == 0)
                {
                    props.Remove("Platform");
                }
                else
                {
                    props.Set("Platform", selected);
                }
            }

            var edge = new EdgeItem(itemType, item.EvaluatedInclude, item.MetadataValue("Targets"));

            if (_mode == GraphMode.Full && item.HasMetadata("SetTargetFramework"))
            {
                EvaluatedProject discovery = EvalNoGlobals(refPath);
                if (!string.IsNullOrWhiteSpace(discovery.Prop("TargetFrameworks")) || !string.IsNullOrWhiteSpace(discovery.Prop("TargetFramework")))
                {
                    props.Remove("TargetFramework");
                }
            }

            output.Add(new ReferenceInfo(new ConfigKey(refPath, props), edge));
        }

        return output;
    }

    /// <summary><c>ProjectInterpretation.GetGlobalPropertiesForItem</c> with the ProjectReference (and inner build) modifiers.</summary>
    private static GlobalProps GlobalPropertiesForItem(Item item, GlobalProps requester, bool prModifier, string? undefineInner)
    {
        List<KeyValuePair<string, string>> properties = SplitPropertyPairs("Properties", item.MetadataValue("Properties"));
        List<KeyValuePair<string, string>> additional = SplitPropertyPairs("AdditionalProperties", item.MetadataValue("AdditionalProperties"));
        var undefine = new List<string>(SplitNames(item.MetadataValue("UndefineProperties")));

        if (prModifier)
        {
            // The managed modifier's `newUndefineProperties.Add("InnerBuildProperty")` discards its result, so
            // "InnerBuildProperty" is intentionally not undefined here either.
            undefine.AddRange([.. undefine]);
            undefine.AddRange(SplitNames(item.MetadataValue("GlobalPropertiesToRemove")));
            if (properties.Count == 0)
            {
                string c = item.MetadataValue("SetConfiguration"), p = item.MetadataValue("SetPlatform"), t = item.MetadataValue("SetTargetFramework");
                if (c.Length > 0 || p.Length > 0 || t.Length > 0)
                {
                    properties = SplitPropertyPairs("Properties", $"{c};{p};{t}");
                }
            }
        }

        if (undefineInner is not null)
        {
            undefine.Add(undefineInner);
        }

        GlobalProps props = requester.Clone();
        foreach (KeyValuePair<string, string> kv in properties)
        {
            props.Set(kv.Key, kv.Value);
        }

        foreach (KeyValuePair<string, string> kv in additional)
        {
            props.Set(kv.Key, kv.Value);
        }

        foreach (string u in undefine)
        {
            props.Remove(u);
        }

        return props;
    }

    internal static ProjectType GetProjectType(EvaluatedProject eval)
    {
        string innerValue = eval.Prop(eval.Prop("InnerBuildProperty"));
        string innerValues = eval.Prop(eval.Prop("InnerBuildPropertyValues"));
        bool isInner = !string.IsNullOrWhiteSpace(innerValue);
        bool isOuter = !isInner && !string.IsNullOrWhiteSpace(innerValues);
        return isOuter ? ProjectType.OuterBuild : isInner ? ProjectType.InnerBuild : ProjectType.NonMultitargeting;
    }

    /// <summary>Evaluates the graph in parallel: a dedicated worker pool draining a queue of configurations.</summary>
    private void Discover(List<ConfigKey> entries, int parallelism)
    {
        var queue = new ConcurrentQueue<ConfigKey>();
        using var available = new SemaphoreSlim(0);
        int pending = 0;
        bool done = false;

        void Enqueue(ConfigKey c)
        {
            if (!_visited.TryAdd(c, 0))
            {
                return;
            }

            Interlocked.Increment(ref pending);
            queue.Enqueue(c);
            available.Release();
        }

        foreach (ConfigKey c in entries)
        {
            Enqueue(c);
        }

        if (pending == 0)
        {
            return;
        }

        void Worker()
        {
            while (true)
            {
                available.Wait();
                if (Volatile.Read(ref done))
                {
                    return;
                }

                if (!queue.TryDequeue(out ConfigKey cfg))
                {
                    continue;
                }

                if (Volatile.Read(ref _error) is null)
                {
                    try
                    {
                        ParsedProject p = Parse(cfg);
                        _parsed[cfg] = p;
                        foreach (ReferenceInfo r in p.References)
                        {
                            Enqueue(r.Config);
                        }
                    }
                    catch (Exception e)
                    {
                        Interlocked.CompareExchange(ref _error, e, null);
                    }
                }

                if (Interlocked.Decrement(ref pending) == 0)
                {
                    Volatile.Write(ref done, true);
                    available.Release(parallelism);
                    return;
                }
            }
        }

        var threads = new Thread[Math.Max(1, parallelism)];
        for (int i = 0; i < threads.Length; i++)
        {
            threads[i] = new Thread(Worker, 16 * 1024 * 1024) { IsBackground = true, Name = $"graph-{i}" };
            threads[i].Start();
        }

        foreach (Thread t in threads)
        {
            t.Join();
        }
    }

    // ------------------------------------------------------------------------------------------------- assembly

    private sealed class GraphState(int n)
    {
        public readonly List<int>[] References = NewLists(n);
        public readonly List<int>[] Referencing = NewLists(n);
        public readonly Dictionary<(int, int), EdgeItem> Edges = [];

        private static List<int>[] NewLists(int n)
        {
            var a = new List<int>[n];
            for (int i = 0; i < n; i++)
            {
                a[i] = [];
            }

            return a;
        }

        public void AddReference(int from, int to, EdgeItem item, List<string> defaultTargets)
        {
            if (!References[from].Contains(to))
            {
                References[from].Add(to);
            }

            if (!Referencing[to].Contains(from))
            {
                Referencing[to].Add(from);
            }

            if (!Edges.TryGetValue((from, to), out EdgeItem? existing))
            {
                Edges[(from, to)] = item;
                return;
            }

            bool keepNew = Ci.Eq(existing.ItemType, TransitiveReference) && Ci.Eq(item.ItemType, ProjectReference);
            EdgeItem keep = keepNew ? item : existing;
            if (!Ci.Eq(existing.Targets, item.Targets))
            {
                string Eff(string t) => string.IsNullOrWhiteSpace(t) ? string.Join(';', defaultTargets) : t;
                keep = keep with { Targets = $"{Eff(existing.Targets)};{Eff(item.Targets)}" };
            }

            Edges[(from, to)] = keep;
        }

        public void RemoveReference(int from, int to)
        {
            References[from].Remove(to);
            Referencing[to].Remove(from);
            Edges.Remove((from, to));
        }
    }

    public static ProjectGraph Build(Shared shared, GraphOptions opts)
    {
        foreach (EntryPoint ep in opts.EntryPoints)
        {
            if (ep.Path.EndsWith(".sln", StringComparison.OrdinalIgnoreCase) || ep.Path.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase) || ep.Path.EndsWith(".slnf", StringComparison.OrdinalIgnoreCase))
            {
                throw EvalException.Unsupported("Solution entry points are not yet supported by the native graph builder");
            }
        }

        var extractProps = new List<string>(s_graphProperties);
        extractProps.AddRange(opts.ExtraProperties);
        var extractItems = new List<string> { ProjectReference, ProjectReferenceTargets };
        foreach (string t in opts.ExtraItemTypes)
        {
            if (!extractItems.Exists(x => Ci.Eq(x, t)))
            {
                extractItems.Add(t);
            }
        }

        var builder = new GraphBuilder(shared, opts.Mode, new ExtractSpec(extractProps, extractItems));
        string cwd = Environment.CurrentDirectory;
        var entryConfigs = new List<ConfigKey>();
        foreach (EntryPoint ep in opts.EntryPoints)
        {
            GlobalProps props = ep.GlobalProps.Clone();
            if (!props.Contains("IsGraphBuild"))
            {
                props.Set("IsGraphBuild", "true");
            }

            entryConfigs.Add(new ConfigKey(Paths.FullPath(cwd, Paths.FixSeparators(ep.Path)), props));
        }

        builder.Discover(entryConfigs, opts.Parallelism);
        if (builder._error is { } error)
        {
            if (error is EvalException)
            {
                System.Runtime.ExceptionServices.ExceptionDispatchInfo.Throw(error);
            }

            throw new EvalException(ErrorKind.Internal, error.ToString());
        }

        // Deterministic node order.
        ConfigKey[] keys = [.. builder._parsed.Keys];
        Array.Sort(keys, static (a, b) =>
        {
            int c = Ci.Compare(a.Path, b.Path);
            return c != 0 ? c : GlobalProps.CompareForOrder(a.Props, b.Props);
        });
        var index = new Dictionary<ConfigKey, int>(keys.Length);
        var projects = new ParsedProject[keys.Length];
        for (int i = 0; i < keys.Length; i++)
        {
            index[keys[i]] = i;
            projects[i] = builder._parsed[keys[i]];
        }

        int n = projects.Length;
        var st = new GraphState(n);

        // Direct + transitive edges.
        var transitiveCache = new Dictionary<int, List<int>>();
        for (int i = 0; i < n; i++)
        {
            ParsedProject p = projects[i];
            bool requiresTransitive = RequiresTransitive(p);
            foreach (ReferenceInfo r in p.References)
            {
                int target = index[r.Config];
                st.AddReference(i, target, r.Item, projects[target].Eval.DefaultTargets);
                if (requiresTransitive)
                {
                    foreach (int t in TransitiveRefs(target, projects, index, transitiveCache))
                    {
                        st.AddReference(i, t, new EdgeItem(TransitiveReference, r.Config.Path, string.Empty), projects[t].Eval.DefaultTargets);
                    }
                }
            }
        }

        // AddInnerBuildEdges.
        for (int outer = 0; outer < n; outer++)
        {
            if (projects[outer].ProjectType != ProjectType.OuterBuild || st.Referencing[outer].Count == 0)
            {
                continue;
            }

            int[] inners = [.. st.References[outer]];
            int[] referencing = [.. st.Referencing[outer]];
            foreach (int inner in inners)
            {
                foreach (int r in referencing)
                {
                    EdgeItem newEdge = st.Edges[(r, outer)];
                    if (st.References[r].Contains(inner) && Ci.Eq(st.Edges[(r, inner)].ItemType, TransitiveReference))
                    {
                        st.RemoveReference(r, inner);
                    }

                    st.AddReference(r, inner, newEdge, projects[inner].Eval.DefaultTargets);
                }
            }
        }

        var entryPoints = entryConfigs.ConvertAll(c => index[c]);
        DetectCycles(entryPoints, st.References, projects);
        List<int> roots = entryPoints.FindAll(e => st.Referencing[e].Count == 0);

        var nodes = new List<GraphNode>(n);
        for (int i = 0; i < n; i++)
        {
            nodes.Add(new GraphNode(projects[i].Config, projects[i].Eval, projects[i].ProjectType, st.References[i], st.Referencing[i]));
        }

        var graph = new ProjectGraph(nodes, st.Edges, entryPoints, roots);
        if (opts.EntryTargets is not null)
        {
            graph.TargetLists = GetTargetLists(graph, opts.EntryTargets);
        }

        return graph;
    }

    private static bool RequiresTransitive(ParsedProject p)
    {
        if (p.ProjectType == ProjectType.OuterBuild)
        {
            return false;
        }

        EvaluatedProject e = p.Eval;
        if (string.IsNullOrWhiteSpace(e.Prop("AddTransitiveProjectReferencesInStaticGraph"))
            && MsBuildStringIsTrue(e.Prop("UsingMicrosoftNETSdk"))
            && !MsBuildStringIsTrue(e.Prop("DisableTransitiveProjectReferences")))
        {
            return true;
        }

        return MsBuildStringIsTrue(e.Prop("AddTransitiveProjectReferencesInStaticGraph"));
    }

    /// <summary><c>GetTransitiveProjectReferencesExcludingSelf</c>, insertion-ordered.</summary>
    private static List<int> TransitiveRefs(int node, ParsedProject[] projects, Dictionary<ConfigKey, int> index, Dictionary<int, List<int>> cache)
    {
        if (cache.TryGetValue(node, out List<int>? v))
        {
            return v;
        }

        // Insert early (incomplete) to terminate cycles, like the managed implementation.
        cache[node] = [];
        var result = new List<int>();
        var seen = new HashSet<int>();
        ParsedProject p = projects[node];
        foreach (ReferenceInfo r in p.References)
        {
            int target = index[r.Config];
            if (!(p.ProjectType == ProjectType.OuterBuild && projects[target].ProjectType == ProjectType.InnerBuild) && seen.Add(target))
            {
                result.Add(target);
            }

            foreach (int t in TransitiveRefs(target, projects, index, cache))
            {
                if (seen.Add(t))
                {
                    result.Add(t);
                }
            }
        }

        cache[node] = result;
        return result;
    }

    private static void DetectCycles(List<int> entryPoints, List<int>[] refs, ParsedProject[] projects)
    {
        // 1 = in process, 2 = processed.
        var state = new byte[refs.Length];

        string Format(List<string> cycle)
        {
            var sb = new System.Text.StringBuilder("\n");
            for (int k = cycle.Count - 1; k >= 0; k--)
            {
                sb.Append(cycle[k]);
                if (k != 0)
                {
                    sb.Append(" ->\n");
                }
            }

            return sb.ToString();
        }

        EvalException Circular(List<string> cycle) =>
            new(ErrorKind.CircularDependency, $"MSB4251: There is a circular dependency involving the following projects: {Format(cycle)}");

        List<string>? Visit(int node)
        {
            state[node] = 1;
            foreach (int r in refs[node])
            {
                if (state[r] == 1)
                {
                    if (r == node)
                    {
                        throw Circular([projects[node].Eval.Path, projects[node].Eval.Path]);
                    }

                    return [projects[r].Eval.Path];
                }

                if (state[r] == 0 && Visit(r) is { } cycle)
                {
                    if (Ci.Eq(cycle[0], projects[node].Eval.Path))
                    {
                        cycle.Add(projects[r].Eval.Path);
                        cycle.Add(projects[node].Eval.Path);
                        throw Circular(cycle);
                    }

                    cycle.Add(projects[r].Eval.Path);
                    return cycle;
                }
            }

            state[node] = 2;
            return null;
        }

        foreach (int e in entryPoints)
        {
            if (state[e] == 0)
            {
                Visit(e);
            }
        }
    }

    // ------------------------------------------------------------------------------------------------- target lists

    private readonly record struct TargetSpec(string Target, bool SkipIfNonexistent);

    private static (List<TargetSpec> Outer, List<TargetSpec> Inner) TargetsToPropagate(EvaluatedProject project, List<string> entryTargets)
    {
        var outer = new List<TargetSpec>();
        var inner = new List<TargetSpec>();
        IReadOnlyList<Item> prts = project.ItemsOf(ProjectReferenceTargets);
        foreach (string entry in entryTargets)
        {
            foreach (Item prt in prts)
            {
                if (Ci.Eq(prt.EvaluatedInclude, entry))
                {
                    bool skip = MsBuildStringIsTrue(prt.MetadataValue("SkipNonexistentTargets"));
                    List<TargetSpec> dest = MsBuildStringIsTrue(prt.MetadataValue("OuterBuild")) ? outer : inner;
                    foreach (string t in SplitSemicolon(prt.MetadataValue("Targets")))
                    {
                        dest.Add(new TargetSpec(t, skip));
                    }
                }
            }
        }

        return (outer, inner);
    }

    private static List<string> ExpandDefaultTargets(List<string> targets, List<string> defaultTargets, EdgeItem edge)
    {
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var output = new List<string>();
        void Add(string t)
        {
            if (seen.Add(t))
            {
                output.Add(t);
            }
        }

        foreach (string t in targets)
        {
            if (Ci.Eq(t, DefaultTargetsMarker))
            {
                defaultTargets.ForEach(Add);
            }
            else if (Ci.Eq(t, PrtOrDefaultMarker))
            {
                if (edge.Targets.Length == 0)
                {
                    defaultTargets.ForEach(Add);
                }
                else
                {
                    foreach (string d in SplitSemicolon(edge.Targets))
                    {
                        Add(d);
                    }
                }
            }
            else
            {
                Add(t);
            }
        }

        return output;
    }

    private static List<List<string>> GetTargetLists(ProjectGraph graph, List<string> entryTargets)
    {
        if (entryTargets.Exists(string.IsNullOrWhiteSpace))
        {
            throw new EvalException(ErrorKind.InvalidRequest, "Target names cannot be null or empty");
        }

        int n = graph.Nodes.Count;
        var lists = new List<List<string>>(n);
        for (int i = 0; i < n; i++)
        {
            lists.Add([]);
        }

        var encountered = new HashSet<string>(StringComparer.Ordinal);
        var queue = new Queue<(int Node, List<string> Targets)>();
        void Enqueue(int node, List<string> targets)
        {
            var key = new System.Text.StringBuilder().Append(node);
            foreach (string t in targets)
            {
                key.Append('\u0001').Append(t.ToLowerInvariant());
            }

            if (encountered.Add(key.ToString()))
            {
                queue.Enqueue((node, targets));
            }
        }

        if (entryTargets.Count == 0)
        {
            foreach (int e in graph.EntryPoints)
            {
                Enqueue(e, [.. graph.Nodes[e].Eval.DefaultTargets]);
            }
        }
        else
        {
            foreach (string t in entryTargets)
            {
                foreach (int e in graph.EntryPoints)
                {
                    Enqueue(e, Ci.Eq(t, "Build") ? [.. graph.Nodes[e].Eval.DefaultTargets] : [t]);
                }
            }
        }

        while (queue.TryDequeue(out (int Node, List<string> Targets) work))
        {
            (int node, List<string> requested) = work;
            lists[node].AddRange(requested);
            GraphNode gnode = graph.Nodes[node];
            if (gnode.References.Count == 0)
            {
                continue;
            }

            (List<TargetSpec> outer, List<TargetSpec> inner) = TargetsToPropagate(gnode.Eval, requested);
            foreach (int r in gnode.References)
            {
                GraphNode rnode = graph.Nodes[r];
                var applicable = new List<string>();
                void Consider(List<TargetSpec> specs)
                {
                    foreach (TargetSpec s in specs)
                    {
                        if (!s.SkipIfNonexistent || rnode.Eval.HasTarget(s.Target))
                        {
                            applicable.Add(s.Target);
                        }
                    }
                }

                Consider(outer);
                if (rnode.ProjectType != ProjectType.OuterBuild)
                {
                    Consider(inner);
                }

                if (applicable.Count == 0)
                {
                    continue;
                }

                Enqueue(r, ExpandDefaultTargets(applicable, rnode.Eval.DefaultTargets, graph.Edges[(node, r)]));
            }
        }

        foreach (List<string> l in lists)
        {
            var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            l.RemoveAll(t => !seen.Add(t));
        }

        return lists;
    }
}
