namespace StaticGraph;

internal enum PropKind : byte
{
    /// <summary>Environment, toolset, or project-defined: may be (re)defined by the project.</summary>
    Normal,

    /// <summary>Global properties: project assignments are ignored (unless TreatAsLocalProperty).</summary>
    Global,

    /// <summary>Reserved properties: project assignments are an error.</summary>
    Reserved,
}

internal interface IPropLookup
{
    /// <summary>Escaped value of a property, or null if undefined.</summary>
    string? GetProp(string name);
}

internal sealed class Prop(string name, string value, PropKind kind)
{
    public readonly string Name = name;
    public string Value = value;
    public PropKind Kind = kind;
}

internal sealed class PropTable(int capacity) : IPropLookup
{
    private readonly Dictionary<string, Prop> _map = new(capacity, StringComparer.OrdinalIgnoreCase);

    public Prop? Get(string name) => _map.GetValueOrDefault(name);

    public void Set(string name, string value, PropKind kind)
    {
        if (_map.TryGetValue(name, out Prop? p))
        {
            p.Value = value;
            p.Kind = kind;
        }
        else
        {
            _map[name] = new Prop(name, value, kind);
        }
    }

    public int Count => _map.Count;

    public string? GetProp(string name) => _map.TryGetValue(name, out Prop? p) ? p.Value : null;
}

/// <summary>
/// Global properties ordered by lowercase name; with the project path they identify a graph node. Compared like
/// MSBuild's PropertyDictionary (names case-insensitive, values ordinal). Values are stored escaped.
/// </summary>
internal sealed class GlobalProps : IEquatable<GlobalProps>
{
    private readonly List<KeyValuePair<string, string>> _entries;
    private int _hash;

    public GlobalProps() => _entries = [];

    private GlobalProps(List<KeyValuePair<string, string>> entries) => _entries = entries;

    public GlobalProps Clone() => new([.. _entries]);

    private int Find(string name)
    {
        int lo = 0, hi = _entries.Count - 1;
        while (lo <= hi)
        {
            int mid = (lo + hi) >>> 1;
            int c = Ci.Compare(_entries[mid].Key, name);
            if (c == 0)
            {
                return mid;
            }

            if (c < 0)
            {
                lo = mid + 1;
            }
            else
            {
                hi = mid - 1;
            }
        }

        return ~lo;
    }

    public string? Get(string name)
    {
        int i = Find(name);
        return i >= 0 ? _entries[i].Value : null;
    }

    public bool Contains(string name) => Find(name) >= 0;

    public void Set(string name, string value)
    {
        _hash = 0;
        int i = Find(name);
        if (i >= 0)
        {
            _entries[i] = new(_entries[i].Key, value);
        }
        else
        {
            _entries.Insert(~i, new(name, value));
        }
    }

    public void Remove(string name)
    {
        int i = Find(name);
        if (i >= 0)
        {
            _hash = 0;
            _entries.RemoveAt(i);
        }
    }

    public int Count => _entries.Count;

    public IReadOnlyList<KeyValuePair<string, string>> Entries => _entries;

    public bool Equals(GlobalProps? other)
    {
        if (other is null || other._entries.Count != _entries.Count)
        {
            return false;
        }

        for (int i = 0; i < _entries.Count; i++)
        {
            if (!Ci.Eq(_entries[i].Key, other._entries[i].Key) || !string.Equals(_entries[i].Value, other._entries[i].Value, StringComparison.Ordinal))
            {
                return false;
            }
        }

        return true;
    }

    public override bool Equals(object? obj) => Equals(obj as GlobalProps);

    public override int GetHashCode()
    {
        if (_hash == 0)
        {
            var h = new HashCode();
            foreach (KeyValuePair<string, string> e in _entries)
            {
                h.Add(e.Key, StringComparer.OrdinalIgnoreCase);
                h.Add(e.Value, StringComparer.Ordinal);
            }

            _hash = h.ToHashCode() | 1;
        }

        return _hash;
    }

    /// <summary>Ordering used for deterministic node ids: (lowercase name, value) pairs, lexicographically.</summary>
    public static int CompareForOrder(GlobalProps a, GlobalProps b)
    {
        int n = Math.Min(a._entries.Count, b._entries.Count);
        for (int i = 0; i < n; i++)
        {
            int c = Ci.Compare(a._entries[i].Key, b._entries[i].Key);
            if (c == 0)
            {
                c = string.CompareOrdinal(a._entries[i].Value, b._entries[i].Value);
            }

            if (c != 0)
            {
                return c;
            }
        }

        return a._entries.Count - b._entries.Count;
    }
}
