using System.Collections.Concurrent;
using System.Diagnostics;

namespace StaticGraph;

internal sealed class Stats
{
    public int Evaluations;
    public int FilesParsed;
    public int Imports;

    // Cumulative (across threads) Stopwatch ticks per phase.
    public long ParseTicks;
    public long Pass1Ticks;
    public long Pass2Ticks;
    public long ItemsTicks;

    public static void AddElapsed(ref long counter, long since) => Interlocked.Add(ref counter, Stopwatch.GetTimestamp() - since);
}

/// <summary>State shared across all evaluations of one graph construction (thread-safe).</summary>
internal sealed class Shared(SdkResolver sdk, FnEnv fnEnv, List<KeyValuePair<string, string>> baseNormal, List<KeyValuePair<string, string>> baseReserved)
{
    public readonly SdkResolver Sdk = sdk;
    public readonly FnEnv FnEnv = fnEnv;

    /// <summary>Environment-derived and toolset properties (overridable), escaped values.</summary>
    public readonly List<KeyValuePair<string, string>> BaseNormal = baseNormal;

    /// <summary>Engine-reserved properties (not overridable), escaped values.</summary>
    public readonly List<KeyValuePair<string, string>> BaseReserved = baseReserved;
    public readonly Stats Stats = new();
    private readonly ConcurrentDictionary<string, Lazy<ProjectFile>> _xmlCache = new(StringComparer.OrdinalIgnoreCase);

    public ProjectFile LoadXml(string path) =>
        _xmlCache.GetOrAdd(path, p => new Lazy<ProjectFile>(() =>
        {
            long t = Stopwatch.GetTimestamp();
            try
            {
                return Xml.ParseFile(p);
            }
            finally
            {
                Stats.AddElapsed(ref Stats.ParseTicks, t);
                Interlocked.Increment(ref Stats.FilesParsed);
            }
        })).Value;
}

/// <summary>The result of an evaluation, reduced to what graph construction (and the caller) asked for.</summary>
internal sealed class EvaluatedProject(string path, GlobalProps globalProps, Dictionary<string, string> properties, Dictionary<string, IReadOnlyList<Item>> items, HashSet<string> targets, List<string> defaultTargets)
{
    public readonly string Path = path;
    public readonly GlobalProps GlobalProps = globalProps;

    /// <summary>Unescaped values of the extracted properties.</summary>
    public readonly Dictionary<string, string> Properties = properties;
    public readonly Dictionary<string, IReadOnlyList<Item>> Items = items;
    public readonly HashSet<string> Targets = targets;
    public readonly List<string> DefaultTargets = defaultTargets;

    public string Prop(string name) => Properties.GetValueOrDefault(name) ?? string.Empty;

    public IReadOnlyList<Item> ItemsOf(string itemType) => Items.TryGetValue(itemType, out IReadOnlyList<Item>? v) ? v : [];

    public bool HasTarget(string name) => Targets.Contains(name);
}

/// <summary>What to extract from an evaluation.</summary>
internal sealed record ExtractSpec(IReadOnlyList<string> Properties, IReadOnlyList<string> ItemTypes);

internal sealed class ItemOp(FileCtx file, Element group, int groupStart, Element el)
{
    public readonly FileCtx File = file;
    public readonly Element Group = group;
    public readonly int GroupStart = groupStart;
    public readonly Element El = el;
}

/// <summary>
/// Project evaluation, following MSBuild's pass structure:
///   pass 0: environment, toolset, global and reserved properties;
///   pass 1: properties, imports (including SDK imports), Choose; records item definitions, items, targets;
///   pass 2: item definitions;
///   pass 3: items -- evaluated lazily per item type, only for the types the caller needs (plus their dependencies).
/// </summary>
internal sealed class Evaluator
{
    private static readonly string[] s_perProjectReserved =
    [
        "MSBuildProjectDirectory", "MSBuildProjectDirectoryNoRoot", "MSBuildProjectFile", "MSBuildProjectExtension",
        "MSBuildProjectFullPath", "MSBuildProjectName", "MSBuildProjectDefaultTargets", "MSBuildThisFile",
        "MSBuildThisFileDirectory", "MSBuildThisFileDirectoryNoRoot", "MSBuildThisFileExtension", "MSBuildThisFileFullPath",
        "MSBuildThisFileName",
    ];

    private static readonly HashSet<string> s_perProjectReservedSet = new(s_perProjectReserved, StringComparer.OrdinalIgnoreCase);

    public static bool IsPerProjectReserved(string name) => s_perProjectReservedSet.Contains(name);

    /// <summary>MSBuild property names must be valid XML element names; environment variables that aren't are skipped.</summary>
    public static bool IsValidPropertyName(string name)
    {
        if (name.Length == 0 || !(char.IsAsciiLetter(name[0]) || name[0] == '_'))
        {
            return false;
        }

        foreach (char c in name)
        {
            if (!(char.IsAsciiLetterOrDigit(c) || c is '_' or '-' or '.'))
            {
                return false;
            }
        }

        return true;
    }

    private readonly Shared _shared;
    private readonly string _projectDir;
    private readonly PropTable _props = new(1024);
    private readonly HashSet<string> _treatAsLocal = new(StringComparer.OrdinalIgnoreCase);
    private readonly HashSet<string> _imported = new(StringComparer.OrdinalIgnoreCase);
    private readonly List<ItemOp> _itemOps = [];
    private readonly List<(FileCtx File, Element Group)> _itemDefGroups = [];
    private readonly HashSet<string> _targets = new(StringComparer.OrdinalIgnoreCase);
    private string? _firstTarget;
    private (string Raw, FileCtx File)? _defaultTargetsRaw;
    private readonly List<(string Raw, FileCtx File)> _initialTargetsRaw = [];

    private Evaluator(Shared shared, string projectDir)
    {
        _shared = shared;
        _projectDir = projectDir;
    }

    public static EvaluatedProject Evaluate(Shared shared, string projectPath, GlobalProps globalProps, ExtractSpec extract)
    {
        Interlocked.Increment(ref shared.Stats.Evaluations);
        projectPath = Paths.FullPath(Environment.CurrentDirectory, projectPath);
        try
        {
            return EvaluateCore(shared, projectPath, globalProps, extract);
        }
        catch (EvalException e) when (e.AttachFile(projectPath))
        {
            throw;
        }
    }

    private static EvaluatedProject EvaluateCore(Shared shared, string projectPath, GlobalProps globalProps, ExtractSpec extract)
    {
        ProjectFile pf = shared.LoadXml(projectPath);
        string projectDir = pf.Dir;
        var ev = new Evaluator(shared, projectDir);

        // ---- pass 0
        foreach (KeyValuePair<string, string> kv in shared.BaseNormal)
        {
            ev._props.Set(kv.Key, kv.Value, PropKind.Normal);
        }

        foreach (KeyValuePair<string, string> kv in globalProps.Entries)
        {
            ev._props.Set(kv.Key, kv.Value, PropKind.Global);
        }

        foreach (KeyValuePair<string, string> kv in shared.BaseReserved)
        {
            ev._props.Set(kv.Key, kv.Value, PropKind.Reserved);
        }

        int rootLen = Paths.PathRoot(projectDir).Length;
        ev.SetReserved("MSBuildProjectDirectory", projectDir);
        ev.SetReserved("MSBuildProjectDirectoryNoRoot", projectDir[Math.Min(rootLen, projectDir.Length)..].TrimStart('/', '\\'));
        ev.SetReserved("MSBuildProjectFile", Paths.FileName(projectPath).ToString());
        ev.SetReserved("MSBuildProjectExtension", Paths.Extension(projectPath).ToString());
        ev.SetReserved("MSBuildProjectFullPath", projectPath);
        ev.SetReserved("MSBuildProjectName", Paths.FileNameWithoutExtension(projectPath).ToString());
        ev.SetReserved("MSBuildProjectDefaultTargets", pf.Root.Attr("DefaultTargets") ?? string.Empty);

        if (pf.Root.Attr("TreatAsLocalProperty") is { } tal)
        {
            foreach (string n in tal.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries))
            {
                ev._treatAsLocal.Add(n);
            }
        }

        // ---- pass 1
        long t1 = Stopwatch.GetTimestamp();
        ev._imported.Add(projectPath);
        var file = new FileCtx(projectPath);
        ev.EvalProjectFile(pf, file);
        Stats.AddElapsed(ref shared.Stats.Pass1Ticks, t1);

        // ---- pass 2
        long t2 = Stopwatch.GetTimestamp();
        Dictionary<string, MetadataList> defs = ev.EvalItemDefinitions();
        Stats.AddElapsed(ref shared.Stats.Pass2Ticks, t2);

        // ---- extract properties (graph-required + requested + dynamically named inner build properties)
        var properties = new Dictionary<string, string>(extract.Properties.Count + 2, StringComparer.OrdinalIgnoreCase);
        void Extract(string n) => properties[n] = ev._props.Get(n) is { } p ? Escaping.Unescape(p.Value) : string.Empty;
        foreach (string n in extract.Properties)
        {
            Extract(n);
        }

        foreach (string indirect in (ReadOnlySpan<string>)["InnerBuildProperty", "InnerBuildPropertyValues"])
        {
            if (ev._props.Get(indirect) is { } p)
            {
                string n = Escaping.Unescape(p.Value).Trim();
                if (n.Length > 0)
                {
                    Extract(n);
                }
            }
        }

        // ---- default targets
        List<string> defaultTargets;
        if (ev._defaultTargetsRaw is { } dt)
        {
            defaultTargets = ev.ExpandTargets(dt.Raw, dt.File);
        }
        else
        {
            defaultTargets = ev._firstTarget is null ? [] : [ev._firstTarget];
        }

        // ---- pass 3 (lazy)
        long t3 = Stopwatch.GetTimestamp();
        var opsByType = new Dictionary<string, List<int>>(StringComparer.OrdinalIgnoreCase);
        for (int i = 0; i < ev._itemOps.Count; i++)
        {
            string name = ev._itemOps[i].El.Name;
            if (!opsByType.TryGetValue(name, out List<int>? list))
            {
                opsByType[name] = list = [];
            }

            list.Add(i);
        }

        var state = new EvalState(ev._props, projectDir, file, ev._itemOps, defs, opsByType, shared.FnEnv);
        var items = new Dictionary<string, IReadOnlyList<Item>>(StringComparer.OrdinalIgnoreCase);
        foreach (string t in extract.ItemTypes)
        {
            items[t] = state.Items(t);
        }

        Stats.AddElapsed(ref shared.Stats.ItemsTicks, t3);
        return new EvaluatedProject(projectPath, globalProps, properties, items, ev._targets, defaultTargets);
    }

    private void SetReserved(string name, string value) => _props.Set(name, Escaping.Escape(value), PropKind.Reserved);

    private List<string> ExpandTargets(string raw, FileCtx f)
    {
        string s = Escaping.Unescape(Expander(f).ExpandProps(raw));
        return [.. s.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries)];
    }

    private Expander Expander(FileCtx file) => new(_props, file, _projectDir, null, _shared.FnEnv);

    private bool Condition(Element el, FileCtx file, string dir)
    {
        string c = el.Condition;
        if (c.Length == 0)
        {
            return true;
        }

        try
        {
            return StaticGraph.Condition.Evaluate(Expander(file), dir, c);
        }
        catch (EvalException e) when (e.AttachFile(file.Path))
        {
            throw;
        }
    }

    private void EvalProjectFile(ProjectFile pf, FileCtx file)
    {
        Element root = pf.Root;
        if (_defaultTargetsRaw is null && root.Attr("DefaultTargets") is { } dt && !string.IsNullOrWhiteSpace(dt))
        {
            _defaultTargetsRaw = (dt, file);
        }

        if (root.Attr("InitialTargets") is { } it && !string.IsNullOrWhiteSpace(it))
        {
            _initialTargetsRaw.Add((it, file));
        }

        List<SdkReference> sdks = root.Attr("Sdk") is { } sdkAttr ? SdkReference.ParseList(sdkAttr) : [];
        foreach (Element c in root.Children)
        {
            if (c.Name == "Sdk")
            {
                sdks.Add(new SdkReference(c.Attr("Name") ?? string.Empty, c.Attr("Version"), c.Attr("MinimumVersion")));
            }
        }

        foreach (SdkReference sdk in sdks)
        {
            ImportFromSdk(sdk, "Sdk.props", file);
        }

        foreach (Element child in root.Children)
        {
            EvalElement(child, file);
        }

        foreach (SdkReference sdk in sdks)
        {
            ImportFromSdk(sdk, "Sdk.targets", file);
        }
    }

    private void EvalElement(Element el, FileCtx file)
    {
        switch (el.Name)
        {
            case "PropertyGroup":
                if (Condition(el, file, file.Dir))
                {
                    foreach (Element p in el.Children)
                    {
                        EvalProperty(p, file);
                    }
                }

                break;
            case "ItemGroup":
                {
                    int start = _itemOps.Count;
                    foreach (Element item in el.Children)
                    {
                        _itemOps.Add(new ItemOp(file, el, start, item));
                    }

                    break;
                }

            case "ItemDefinitionGroup":
                _itemDefGroups.Add((file, el));
                break;
            case "Import":
                EvalImport(el, file);
                break;
            case "ImportGroup":
                if (Condition(el, file, file.Dir))
                {
                    foreach (Element i in el.Children)
                    {
                        if (i.Name != "Import")
                        {
                            throw EvalException.Invalid($"<{i.Name}> is not allowed in <ImportGroup>").WithFile(file.Path);
                        }

                        EvalImport(i, file);
                    }
                }

                break;
            case "Choose":
                EvalChoose(el, file);
                break;
            case "Target":
                if (el.Attr("Name") is { } n)
                {
                    n = n.Trim();
                    _firstTarget ??= n;
                    _targets.Add(n);
                }

                break;
            case "UsingTask" or "ProjectExtensions" or "Sdk":
                break;
            default:
                throw EvalException.Invalid($"The element <{el.Name}> is unrecognized, or not supported in this context.").WithFile(file.Path);
        }
    }

    private void EvalChoose(Element choose, FileCtx file)
    {
        foreach (Element branch in choose.Children)
        {
            bool take = branch.Name switch
            {
                "When" => Condition(branch, file, _projectDir),
                "Otherwise" => true,
                _ => throw EvalException.Invalid($"<{branch.Name}> is not allowed in <Choose>").WithFile(file.Path),
            };
            if (take)
            {
                foreach (Element c in branch.Children)
                {
                    if (c.Name is "PropertyGroup" or "ItemGroup" or "Choose")
                    {
                        EvalElement(c, file);
                    }
                    else
                    {
                        throw EvalException.Invalid($"<{c.Name}> is not allowed in <When>/<Otherwise>").WithFile(file.Path);
                    }
                }

                return;
            }
        }
    }

    private void EvalProperty(Element el, FileCtx file)
    {
        if (!Condition(el, file, _projectDir))
        {
            return;
        }

        string value;
        try
        {
            value = Expander(file).ExpandAll(el.Value);
        }
        catch (EvalException e) when (e.AttachFile(file.Path))
        {
            throw;
        }

        string name = el.Name;
        if (IsPerProjectReserved(name))
        {
            throw EvalException.Invalid($"The \"{name}\" property is reserved, and cannot be modified.").WithFile(file.Path);
        }

        switch (_props.Get(name)?.Kind)
        {
            case PropKind.Global when !_treatAsLocal.Contains(name):
                return;
            case PropKind.Reserved:
                throw EvalException.Invalid($"The \"{name}\" property is reserved, and cannot be modified.").WithFile(file.Path);
            default:
                _props.Set(name, value, PropKind.Normal);
                return;
        }
    }

    private void ImportFromSdk(SdkReference sdk, string fileName, FileCtx from)
    {
        string[] dirs;
        try
        {
            dirs = _shared.Sdk.Resolve(sdk, _projectDir);
        }
        catch (EvalException e) when (e.AttachFile(from.Path))
        {
            throw;
        }

        foreach (string d in dirs)
        {
            string path = Paths.Combine(d, fileName);
            if (!Paths.FileExists(path))
            {
                if (dirs.Length > 1)
                {
                    continue;
                }

                throw EvalException.Invalid($"The imported project \"{path}\" was not found.").WithFile(from.Path);
            }

            ImportFile(path);
        }
    }

    private void EvalImport(Element el, FileCtx file)
    {
        if (!Condition(el, file, file.Dir))
        {
            return;
        }

        string project = el.Attr("Project") ?? throw EvalException.Invalid("<Import> is missing the Project attribute").WithFile(file.Path);
        string expanded;
        try
        {
            expanded = Expander(file).ExpandProps(project);
        }
        catch (EvalException e) when (e.AttachFile(file.Path))
        {
            throw;
        }

        if (string.IsNullOrWhiteSpace(expanded))
        {
            throw EvalException.Invalid($"The value \"{project}\" of the Project attribute in <Import> evaluates to empty.").WithFile(file.Path);
        }

        string[] baseDirs;
        if (el.Attr("Sdk") is { } sdkAttr)
        {
            SdkReference sdk = SdkReference.Parse(sdkAttr);
            sdk = sdk with { Version = sdk.Version ?? el.Attr("Version"), MinVersion = sdk.MinVersion ?? el.Attr("MinimumVersion") };
            try
            {
                baseDirs = _shared.Sdk.Resolve(sdk, _projectDir);
            }
            catch (EvalException e) when (e.AttachFile(file.Path))
            {
                throw;
            }
        }
        else
        {
            baseDirs = [file.Dir];
        }

        bool skipMissing = baseDirs.Length > 1;
        foreach (string baseDir in baseDirs)
        {
            foreach (string part in expanded.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries))
            {
                string unescaped = Escaping.Unescape(part);
                if (Escaping.HasWildcards(part))
                {
                    GlobMatch[] globbed = Glob.Expand(baseDir, unescaped);
                    var matches = new string[globbed.Length];
                    for (int i = 0; i < globbed.Length; i++)
                    {
                        matches[i] = Paths.FullPath(baseDir, globbed[i].Include);
                    }

                    Array.Sort(matches, Ci.Comparison);
                    foreach (string m in matches)
                    {
                        ImportFile(m);
                    }

                    continue;
                }

                string path = Paths.FullPath(baseDir, Paths.FixSeparators(unescaped));
                if (!Paths.FileExists(path))
                {
                    if (skipMissing)
                    {
                        continue;
                    }

                    throw EvalException.Invalid(
                        $"The imported project \"{path}\" was not found. Confirm that the expression in the Import declaration \"{project}\" is correct, and that the file exists on disk.")
                        .WithFile(file.Path);
                }

                ImportFile(path);
            }
        }
    }

    private void ImportFile(string path)
    {
        // Duplicate and circular imports are skipped (MSBuild warns MSB4011/MSB4210).
        if (!_imported.Add(path))
        {
            return;
        }

        Interlocked.Increment(ref _shared.Stats.Imports);
        ProjectFile pf = _shared.LoadXml(path);
        EvalProjectFile(pf, new FileCtx(pf.Path));
    }

    private Dictionary<string, MetadataList> EvalItemDefinitions()
    {
        var defs = new Dictionary<string, MetadataList>(StringComparer.OrdinalIgnoreCase);
        foreach ((FileCtx file, Element group) in _itemDefGroups)
        {
            if (!Condition(group, file, _projectDir))
            {
                continue;
            }

            foreach (Element itemEl in group.Children)
            {
                if (!Condition(itemEl, file, _projectDir))
                {
                    continue;
                }

                string ty = itemEl.Name;
                if (!defs.TryGetValue(ty, out MetadataList? current))
                {
                    defs[ty] = current = [];
                }

                foreach ((string name, string value, string cond) in EvalState.MetadataOf(itemEl))
                {
                    var tmp = new Item(string.Empty, file.Path, _projectDir, null) { Metadata = new MetadataList(current) };
                    Expander e = Expander(file).WithItem(ty, tmp);
                    if (cond.Length > 0 && !StaticGraph.Condition.Evaluate(e, _projectDir, cond))
                    {
                        continue;
                    }

                    current.SetValue(name, e.ExpandAll(value));
                }
            }
        }

        return defs;
    }
}

/// <summary>Owned evaluation state after passes 0-2: sufficient to evaluate any item type lazily and expand expressions.</summary>
internal sealed class EvalState(PropTable props, string projectDir, FileCtx projectFile, List<ItemOp> itemOps, Dictionary<string, MetadataList> defs, Dictionary<string, List<int>> opsByType, FnEnv env)
{
    private static readonly HashSet<string> s_itemReservedAttrs =
        ["Include", "Exclude", "Remove", "Update", "Condition", "Label", "KeepMetadata", "RemoveMetadata", "KeepDuplicates", "MatchOnMetadata", "MatchOnMetadataOptions"];

    public readonly PropTable Props = props;
    public readonly string ProjectDir = projectDir;
    public readonly FileCtx ProjectFile = projectFile;
    public readonly List<ItemOp> ItemOps = itemOps;
    public readonly Dictionary<string, MetadataList> Defs = defs;
    public readonly Dictionary<string, List<int>> OpsByType = opsByType;
    public readonly FnEnv Env = env;

    /// <summary>
    /// Item lists by (type, number of that type's operations applied). An item operation only sees other items as of
    /// its own position, so prefixes are deterministic and shared by all queries and nested references.
    /// </summary>
    public readonly Dictionary<(string Type, int Count), List<Item>> ItemsCache = new(TypeCountComparer.Instance);

    public IReadOnlyList<Item> Items(string itemType) => new ItemPass(this).ItemsUntil(itemType, int.MaxValue);

    /// <summary>(name, value, condition) for metadata expressed as attributes and child elements, in order.</summary>
    public static List<(string Name, string Value, string Condition)> MetadataOf(Element el)
    {
        var v = new List<(string, string, string)>(el.Attrs.Length + el.Children.Length);
        foreach (KeyValuePair<string, string> a in el.Attrs)
        {
            if (!s_itemReservedAttrs.Contains(a.Key))
            {
                v.Add((a.Key, a.Value, string.Empty));
            }
        }

        foreach (Element c in el.Children)
        {
            v.Add((c.Name, c.Value, c.Condition));
        }

        return v;
    }

    private sealed class TypeCountComparer : IEqualityComparer<(string Type, int Count)>
    {
        public static readonly TypeCountComparer Instance = new();

        public bool Equals((string Type, int Count) x, (string Type, int Count) y) => x.Count == y.Count && Ci.Eq(x.Type, y.Type);

        public int GetHashCode((string Type, int Count) obj) => HashCode.Combine(StringComparer.OrdinalIgnoreCase.GetHashCode(obj.Type), obj.Count);
    }
}
