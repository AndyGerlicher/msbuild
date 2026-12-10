namespace StaticGraph;

/// <summary>An item's metadata list: (name, escaped value) pairs; later entries win.</summary>
internal sealed class MetadataList : List<KeyValuePair<string, string>>
{
    public MetadataList()
    {
    }

    public MetadataList(IEnumerable<KeyValuePair<string, string>> items) : base(items)
    {
    }

    public string? Find(string name)
    {
        for (int i = Count - 1; i >= 0; i--)
        {
            if (Ci.Eq(this[i].Key, name))
            {
                return this[i].Value;
            }
        }

        return null;
    }

    public void SetValue(string name, string value)
    {
        for (int i = 0; i < Count; i++)
        {
            if (Ci.Eq(this[i].Key, name))
            {
                this[i] = new(this[i].Key, value);
                return;
            }
        }

        Add(new(name, value));
    }
}

/// <summary>
/// Evaluated item. Items are never mutated once they are part of an evaluated list (Update replaces them with
/// modified copies), so lists can share item instances.
/// </summary>
internal sealed class Item
{
    /// <summary>Escaped evaluated include.</summary>
    public readonly string Include;
    public MetadataList? Metadata;

    /// <summary>Item definition metadata for this item type (escaped values); shared, never mutated.</summary>
    public readonly MetadataList? Defaults;
    public readonly string DefiningFile;
    public readonly string ProjectDir;
    public string? RecursiveDir;
    private string? _fullPath;

    public Item(string include, string definingFile, string projectDir, MetadataList? defaults)
    {
        Include = include;
        DefiningFile = definingFile;
        ProjectDir = projectDir;
        Defaults = defaults;
    }

    private Item(Item other, MetadataList? metadata, MetadataList? defaults)
    {
        Include = other.Include;
        DefiningFile = other.DefiningFile;
        ProjectDir = other.ProjectDir;
        RecursiveDir = other.RecursiveDir;
        _fullPath = other._fullPath;
        Metadata = metadata;
        Defaults = defaults;
    }

    public Item Copy() => new(this, Metadata is null ? null : new MetadataList(Metadata), Defaults);

    public Item Cleared() => new(this, null, null);

    public void SetMetadata(string name, string value) => (Metadata ??= []).SetValue(name, value);

    /// <summary>Custom metadata defined directly or via item definitions.</summary>
    public string? GetCustom(string name) => Metadata?.Find(name) ?? Defaults?.Find(name);

    public bool HasMetadata(string name) => GetCustom(name) is not null;

    /// <summary>Escaped metadata value (null if undefined).</summary>
    public string? GetMetadata(string name) => GetCustom(name) ?? WellKnown(name);

    /// <summary>Unescaped metadata value, "" if undefined (like <c>GetMetadataValue</c>).</summary>
    public string MetadataValue(string name) => GetMetadata(name) is { } v ? Escaping.Unescape(v) : string.Empty;

    public string EvaluatedInclude => Escaping.Unescape(Include);

    /// <summary>Full path; computed once (benign race).</summary>
    public string FullPath => _fullPath ??= Paths.FullPath(ProjectDir, Paths.FixSeparators(Escaping.Unescape(Include)));

    private string? WellKnown(string name)
    {
        // Well-known metadata names are 7-24 chars; skip the switch for anything else (most custom metadata).
        if (name.Length is < 7 or > 24)
        {
            return null;
        }

        Span<char> lowered = stackalloc char[name.Length];
        name.AsSpan().ToLowerInvariant(lowered);
        string v;
        switch (lowered)
        {
            case "identity":
                return Include;
            case "fullpath":
                v = FullPath;
                break;
            case "rootdir":
                v = Paths.PathRoot(FullPath).ToString();
                break;
            case "filename":
                v = Paths.FileNameWithoutExtension(EvaluatedInclude).ToString();
                break;
            case "extension":
                v = Paths.Extension(EvaluatedInclude).ToString();
                break;
            case "relativedir":
                {
                    string fixedInclude = Paths.FixSeparators(EvaluatedInclude);
                    int i = fixedInclude.AsSpan().LastIndexOfAny('/', '\\');
                    v = i >= 0 ? fixedInclude[..(i + 1)] : string.Empty;
                    break;
                }

            case "directory":
                {
                    string dir = Paths.DirectoryName(FullPath) ?? string.Empty;
                    int root = Paths.PathRoot(dir).Length;
                    v = Paths.EnsureTrailingSlash(dir[Math.Min(root, dir.Length)..]);
                    break;
                }

            case "recursivedir":
                v = RecursiveDir ?? string.Empty;
                break;
            case "definingprojectfullpath":
                v = DefiningFile;
                break;
            case "definingprojectdirectory":
                v = Paths.EnsureTrailingSlash(Paths.DirectoryName(DefiningFile) ?? string.Empty);
                break;
            case "definingprojectname":
                v = Paths.FileNameWithoutExtension(DefiningFile).ToString();
                break;
            case "definingprojectextension":
                v = Paths.Extension(DefiningFile).ToString();
                break;
            default:
                return null;
        }

        return Escaping.Escape(v);
    }
}
