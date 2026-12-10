namespace StaticGraph;

internal interface IItemLookup
{
    /// <summary>Current items of <paramref name="itemType"/> as of the point of evaluation.</summary>
    IReadOnlyList<Item> ItemsOf(string itemType);
}

/// <summary>File containing the element being evaluated (drives <c>MSBuildThisFile*</c>).</summary>
internal sealed class FileCtx
{
    public readonly string Path;
    public readonly string Dir;
    private string? _escapedDirectory;

    public FileCtx(string path)
    {
        Path = path;
        Dir = Paths.DirectoryName(path) ?? string.Empty;
    }

    public string EscapedThisFileDirectory => _escapedDirectory ??= Escaping.Escape(Paths.EnsureTrailingSlash(Dir));
}

/// <summary>One element of an item expression result.</summary>
internal readonly record struct ItemValue(string Value, Item? Source);

/// <summary>
/// Expansion of MSBuild expressions: <c>$(prop)</c>, <c>$(prop.Method())</c>, <c>$([Type]::Method())</c>,
/// <c>@(items...)</c>, and <c>%(metadata)</c>. Values are kept in MSBuild's escaped form, like the managed Expander.
/// </summary>
internal readonly struct Expander(IPropLookup props, FileCtx file, string projectDir, IItemLookup? items, string? itemType, Item? item, FnEnv env)
{
    public readonly IPropLookup Props = props;
    public readonly FileCtx File = file;
    public readonly string ProjectDir = projectDir;
    public readonly IItemLookup? Items = items;
    public readonly string? ItemType = itemType;
    public readonly Item? Item = item;
    public readonly FnEnv Env = env;

    public Expander(IPropLookup props, FileCtx file, string projectDir, IItemLookup? items, FnEnv env)
        : this(props, file, projectDir, items, null, null, env)
    {
    }

    public Expander WithItem(string itemType, Item item) => new(Props, File, ProjectDir, Items, itemType, item, Env);

    private static bool IsNameStart(char c) => char.IsAsciiLetter(c) || c == '_';

    private static bool IsNameChar(char c) => char.IsAsciiLetterOrDigit(c) || c is '_' or '-';

    /// <summary>Whether <paramref name="s"/> references item metadata outside item lists (<c>%()</c> inside <c>@()</c> belongs to a transform).</summary>
    public static bool HasBareMetadata(string s)
    {
        int i = 0;
        while (i + 1 < s.Length)
        {
            if (s[i + 1] == '(')
            {
                if (s[i] == '%')
                {
                    return true;
                }

                if (s[i] == '@')
                {
                    int close = FindCloseParen(s, i + 1);
                    if (close < 0)
                    {
                        return false;
                    }

                    i = close + 1;
                    continue;
                }
            }

            i++;
        }

        return false;
    }

    /// <summary>Given <c>s[open] == '('</c>, returns the index of the matching ')' honoring quotes, or -1.</summary>
    public static int FindCloseParen(ReadOnlySpan<char> s, int open)
    {
        int depth = 0;
        char quote = '\0';
        for (int i = open; i < s.Length; i++)
        {
            char c = s[i];
            if (quote != '\0')
            {
                if (c == quote)
                {
                    quote = '\0';
                }
            }
            else
            {
                switch (c)
                {
                    case '\'' or '"' or '`':
                        quote = c;
                        break;
                    case '(':
                        depth++;
                        break;
                    case ')':
                        if (--depth == 0)
                        {
                            return i;
                        }

                        break;
                }
            }
        }

        return -1;
    }

    /// <summary>Splits on top-level <paramref name="sep"/> honoring quotes and parentheses.</summary>
    public static List<string> SplitTopLevel(string s, char sep)
    {
        var output = new List<string>();
        int depth = 0, start = 0;
        char quote = '\0';
        for (int i = 0; i < s.Length; i++)
        {
            char c = s[i];
            if (quote != '\0')
            {
                if (c == quote)
                {
                    quote = '\0';
                }

                continue;
            }

            switch (c)
            {
                case '\'' or '"' or '`':
                    quote = c;
                    break;
                case '(':
                    depth++;
                    break;
                case ')':
                    depth--;
                    break;
                default:
                    if (c == sep && depth == 0)
                    {
                        output.Add(s[start..i]);
                        start = i + 1;
                    }

                    break;
            }
        }

        output.Add(s[start..]);
        return output;
    }

    private static string? StripQuotes(string s) =>
        s.Length >= 2 && s[0] is '\'' or '"' or '`' && s[^1] == s[0] ? s[1..^1] : null;

    private CallCtx FnCtx => new(Env, ProjectDir, File.Dir);

    /// <summary>Full expansion as done for property values, metadata values and conditions: metadata, properties, items.</summary>
    public string ExpandAll(string s)
    {
        s = ExpandMetadata(s);
        s = ExpandProps(s);
        if (Items is not null && s.Contains("@(", StringComparison.Ordinal))
        {
            return ExpandItemsToString(s);
        }

        return s;
    }

    /// <summary>Expands <c>%(...)</c> against the current item (outside of <c>@(...)</c> transforms). No item: unchanged.</summary>
    public string ExpandMetadata(string s)
    {
        if (Item is null || !s.Contains("%(", StringComparison.Ordinal))
        {
            return s;
        }

        var sb = new ValueStringBuilder(stackalloc char[256]);
        int i = 0, last = 0;
        while (i < s.Length)
        {
            if (s[i] == '@' && i + 1 < s.Length && s[i + 1] == '(')
            {
                // Skip item vectors; their transforms are expanded per item.
                int close = FindCloseParen(s, i + 1);
                if (close >= 0)
                {
                    i = close + 1;
                    continue;
                }
            }

            if (s[i] == '%' && i + 1 < s.Length && s[i + 1] == '(')
            {
                int close = s.IndexOf(')', i + 2);
                if (close >= 0)
                {
                    ReadOnlySpan<char> body = s.AsSpan(i + 2, close - i - 2).Trim();
                    int dot = body.IndexOf('.');
                    ReadOnlySpan<char> qual = dot >= 0 ? body[..dot] : [];
                    ReadOnlySpan<char> name = dot >= 0 ? body[(dot + 1)..] : body;
                    if (!name.IsEmpty && name.IndexOfAnyExcept(s_nameChars) < 0)
                    {
                        sb.Append(s.AsSpan(last, i - last));
                        if (dot < 0 || Ci.Eq(qual, ItemType))
                        {
                            if (Item.GetMetadata(name.ToString()) is { } v)
                            {
                                sb.Append(v);
                            }
                        }

                        i = close + 1;
                        last = i;
                        continue;
                    }
                }
            }

            i++;
        }

        sb.Append(s.AsSpan(last));
        return sb.ToString();
    }

    private static readonly System.Buffers.SearchValues<char> s_nameChars =
        System.Buffers.SearchValues.Create("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-");

    /// <summary>Expands all <c>$(...)</c> occurrences. Result is escaped.</summary>
    public string ExpandProps(string s)
    {
        int first = s.IndexOf("$(", StringComparison.Ordinal);
        if (first < 0)
        {
            return s;
        }

        var sb = new ValueStringBuilder(stackalloc char[512]);
        try
        {
            sb.Append(s.AsSpan(0, first));
            int i = first;
            while (i < s.Length)
            {
                int next = s.IndexOf("$(", i, StringComparison.Ordinal);
                if (next < 0)
                {
                    sb.Append(s.AsSpan(i));
                    break;
                }

                sb.Append(s.AsSpan(i, next - i));
                // Like MSBuild, a malformed "$(" (no closing parenthesis) and the rest of the expression stay literal.
                int close = FindCloseParen(s, next + 1);
                if (close < 0)
                {
                    sb.Append(s.AsSpan(next));
                    break;
                }

                EvalPropertyBody(s.Substring(next + 2, close - next - 2), ref sb);
                i = close + 1;
            }

            return sb.AsSpan().ToString();
        }
        finally
        {
            sb.Dispose();
        }
    }

    private string? ThisFileProp(ReadOnlySpan<char> name)
    {
        if (name.Length < 15 || !name[..15].Equals("MSBuildThisFile", StringComparison.OrdinalIgnoreCase))
        {
            return null;
        }

        ReadOnlySpan<char> suffix = name[15..];
        string path = File.Path;
        if (suffix.IsEmpty)
        {
            return Escaping.Escape(Paths.FileName(path).ToString());
        }

        if (suffix.Equals("Directory", StringComparison.OrdinalIgnoreCase))
        {
            return File.EscapedThisFileDirectory;
        }

        string v;
        if (suffix.Equals("DirectoryNoRoot", StringComparison.OrdinalIgnoreCase))
        {
            string d = Paths.EnsureTrailingSlash(File.Dir);
            v = d[Paths.PathRoot(d).Length..];
        }
        else if (suffix.Equals("Extension", StringComparison.OrdinalIgnoreCase))
        {
            v = Paths.Extension(path).ToString();
        }
        else if (suffix.Equals("FullPath", StringComparison.OrdinalIgnoreCase))
        {
            v = path;
        }
        else if (suffix.Equals("Name", StringComparison.OrdinalIgnoreCase))
        {
            v = Paths.FileNameWithoutExtension(path).ToString();
        }
        else
        {
            return null;
        }

        return Escaping.Escape(v);
    }

    private string LookupProp(string name) => ThisFileProp(name) ?? Props.GetProp(name) ?? string.Empty;

    /// <summary>Evaluates the inside of <c>$(...)</c> and appends the escaped result.</summary>
    private void EvalPropertyBody(string body, ref ValueStringBuilder output)
    {
        string trimmed = body.Trim();
        if (trimmed.Length == 0)
        {
            return;
        }

        if (trimmed[0] == '[')
        {
            int close = trimmed.IndexOf(']');
            if (close < 0)
            {
                throw EvalException.Invalid($"Invalid static function \"{body}\"");
            }

            string typeName = trimmed[1..close].Trim();
            string after = trimmed[(close + 1)..].TrimStart();
            if (!after.StartsWith("::", StringComparison.Ordinal))
            {
                throw EvalException.Invalid($"Invalid static function \"{body}\"");
            }

            (string name, string[]? args, string rest) = ParseMember(after[2..], body);
            Val val = Functions.CallStatic(FnCtx, typeName, name, args);
            val = ApplyChain(val, rest, body);
            output.Append(val.ToEscapedString());
            return;
        }

        if (trimmed.Length > 9 && trimmed.StartsWith("Registry:", StringComparison.OrdinalIgnoreCase))
        {
            // Registry access isn't supported and is rarely relevant to graph shape.
            return;
        }

        if (!IsNameStart(trimmed[0]))
        {
            throw EvalException.Invalid($"Invalid property expression \"$({body})\"");
        }

        int n = 1;
        while (n < trimmed.Length && IsNameChar(trimmed[n]))
        {
            n++;
        }

        if (n == trimmed.Length)
        {
            output.Append(LookupProp(trimmed));
            return;
        }

        string propName = trimmed[..n];
        string restOfBody = trimmed[n..].TrimStart();
        if (restOfBody.Length == 0)
        {
            output.Append(LookupProp(propName));
            return;
        }

        if (restOfBody[0] != '.')
        {
            throw EvalException.Invalid($"Invalid property expression \"$({body})\"");
        }

        Val receiver = Val.Str(Escaping.Unescape(LookupProp(propName)));
        output.Append(ApplyChain(receiver, restOfBody, body).ToEscapedString());
    }

    /// <summary>Parses <c>Name</c> or <c>Name(args)</c> at the start of <paramref name="s"/>.</summary>
    private (string Name, string[]? Args, string Remainder) ParseMember(string s, string whole)
    {
        s = s.TrimStart();
        int n = 0;
        while (n < s.Length && (char.IsAsciiLetterOrDigit(s[n]) || s[n] == '_'))
        {
            n++;
        }

        if (n == 0)
        {
            throw EvalException.Invalid($"Invalid function expression \"{whole}\"");
        }

        string name = s[..n];
        int off = n;
        while (off < s.Length && char.IsWhiteSpace(s[off]))
        {
            off++;
        }

        if (off < s.Length && s[off] == '(')
        {
            int close = FindCloseParen(s, off);
            if (close < 0)
            {
                throw EvalException.Invalid($"Invalid function expression \"{whole}\"");
            }

            return (name, ParseArgs(s[(off + 1)..close]), s[(close + 1)..]);
        }

        return (name, null, s[off..]);
    }

    private string[] ParseArgs(string inner)
    {
        if (string.IsNullOrWhiteSpace(inner))
        {
            return [];
        }

        List<string> raw = SplitTopLevel(inner, ',');
        var args = new string[raw.Count];
        for (int i = 0; i < raw.Count; i++)
        {
            string r = raw[i].Trim();
            string content = StripQuotes(r) ?? r;
            string expanded = ExpandProps(content);
            if (Items is not null && expanded.Contains("@(", StringComparison.Ordinal))
            {
                expanded = ExpandItemsToString(expanded);
            }

            args[i] = Escaping.Unescape(expanded);
        }

        return args;
    }

    private Val ApplyChain(Val val, string rest, string whole)
    {
        while (true)
        {
            rest = rest.TrimStart();
            if (rest.Length == 0)
            {
                return val;
            }

            if (rest[0] == '.')
            {
                (string name, string[]? args, string r2) = ParseMember(rest[1..], whole);
                val = Functions.CallInstance(FnCtx, val, name, args);
                rest = r2;
            }
            else if (rest[0] == '[')
            {
                int close = rest.IndexOf(']');
                if (close < 0)
                {
                    throw EvalException.Invalid($"Invalid indexer in \"{whole}\"");
                }

                string idxStr = Escaping.Unescape(ExpandProps(rest[1..close].Trim()));
                if (!int.TryParse(idxStr.AsSpan().Trim(), out int idx) || idx < 0)
                {
                    throw EvalException.Invalid($"Invalid index \"{idxStr}\" in \"{whole}\"");
                }

                val = val.Kind switch
                {
                    ValKind.Arr => idx < val.Arr!.Length ? Val.Str(val.Arr[idx]) : throw EvalException.Invalid($"Index out of range in \"{whole}\""),
                    ValKind.Str or ValKind.Raw => idx < val.S!.Length ? Val.Char(val.S[idx]) : throw EvalException.Invalid($"Index out of range in \"{whole}\""),
                    _ => throw EvalException.Unsupported($"Indexer on this value type is not supported: \"{whole}\""),
                };
                rest = rest[(close + 1)..];
            }
            else
            {
                throw EvalException.Invalid($"Invalid function expression \"{whole}\"");
            }
        }
    }

    // ---------------------------------------------------------------------------------------------------- items

    public string ExpandItemsToString(string s)
    {
        var sb = new ValueStringBuilder(stackalloc char[256]);
        try
        {
            int i = 0, last = 0;
            while (i < s.Length)
            {
                if (s[i] == '@' && i + 1 < s.Length && s[i + 1] == '(')
                {
                    int close = FindCloseParen(s, i + 1);
                    if (close >= 0)
                    {
                        sb.Append(s.AsSpan(last, i - last));
                        (List<ItemValue> values, string? sep) = EvalItemExpression(s.Substring(i + 2, close - i - 2));
                        sep ??= ";";
                        for (int k = 0; k < values.Count; k++)
                        {
                            if (k > 0)
                            {
                                sb.Append(sep);
                            }

                            sb.Append(values[k].Value);
                        }

                        i = close + 1;
                        last = i;
                        continue;
                    }
                }

                i++;
            }

            sb.Append(s.AsSpan(last));
            return sb.AsSpan().ToString();
        }
        finally
        {
            sb.Dispose();
        }
    }

    /// <summary>Evaluates the body of <c>@(...)</c>: <c>Type(-&gt;transform)*(, 'separator')?</c>.</summary>
    public (List<ItemValue> Values, string? Separator) EvalItemExpression(string body)
    {
        IItemLookup src = Items ?? throw EvalException.Unsupported("Item expression in a context without items");
        body = body.Trim();
        int n = 0;
        // Item type names may contain '-', but "->" starts a transform.
        while (n < body.Length && IsNameChar(body[n]) && !(body[n] == '-' && n + 1 < body.Length && body[n + 1] == '>'))
        {
            n++;
        }

        if (n == 0)
        {
            throw EvalException.Invalid($"Invalid item expression \"@({body})\"");
        }

        string itemType = body[..n];
        IReadOnlyList<Item> items = src.ItemsOf(itemType);
        var values = new List<ItemValue>(items.Count);
        foreach (Item it in items)
        {
            values.Add(new ItemValue(it.Include, it));
        }

        string rest = body[n..].TrimStart();
        string? separator = null;
        while (rest.Length > 0)
        {
            if (rest.StartsWith("->", StringComparison.Ordinal))
            {
                string r = rest[2..].TrimStart();
                if (r.Length > 0 && r[0] is '\'' or '"' or '`')
                {
                    int end = r.IndexOf(r[0], 1);
                    if (end < 0)
                    {
                        throw EvalException.Invalid($"Invalid transform in \"@({body})\"");
                    }

                    values = ApplyStringTransform(itemType, values, r[1..end]);
                    rest = r[(end + 1)..].TrimStart();
                }
                else
                {
                    (string name, string[]? args, string r2) = ParseMember(r, body);
                    values = ApplyItemFunction(itemType, values, name, args ?? []);
                    rest = r2.TrimStart();
                }
            }
            else if (rest[0] == ',')
            {
                string sep = StripQuotes(rest[1..].Trim()) ?? throw EvalException.Invalid($"Invalid separator in \"@({body})\"");
                separator = ExpandProps(sep);
                rest = string.Empty;
            }
            else
            {
                throw EvalException.Invalid($"Invalid item expression \"@({body})\"");
            }
        }

        return (values, separator);
    }

    private List<ItemValue> ApplyStringTransform(string itemType, List<ItemValue> values, string transform)
    {
        var output = new List<ItemValue>(values.Count);
        foreach (ItemValue v in values)
        {
            string newValue;
            if (v.Source is not null)
            {
                Expander e = WithItem(itemType, v.Source);
                newValue = e.ExpandProps(e.ExpandMetadata(transform));
            }
            else
            {
                newValue = transform;
            }

            // Empty transform results are dropped by MSBuild.
            if (newValue.Length > 0)
            {
                output.Add(new ItemValue(newValue, v.Source));
            }
        }

        return output;
    }

    private static string Md(ItemValue v, string m) => v.Source?.GetMetadata(m) is { } x ? Escaping.Unescape(x) : string.Empty;

    private List<ItemValue> ApplyItemFunction(string itemType, List<ItemValue> values, string name, string[] args)
    {
        string a0 = args.Length > 0 ? args[0] : string.Empty;
        string a1 = args.Length > 1 ? args[1] : string.Empty;
        switch (name.ToLowerInvariant())
        {
            case "count":
                return [new ItemValue(values.Count.ToString(System.Globalization.CultureInfo.InvariantCulture), null)];
            case "distinct" or "distinctwithcase":
                {
                    var seen = new HashSet<string>(Ci.Eq(name, "distinct") ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal);
                    return values.FindAll(v => seen.Add(v.Value));
                }

            case "reverse":
                values.Reverse();
                return values;
            case "clearmetadata":
                return values.ConvertAll(v => v with { Source = v.Source?.Cleared() });
            case "hasmetadata":
                return values.FindAll(v => Md(v, a0).Length > 0);
            case "withmetadatavalue":
                return values.FindAll(v => Ci.Eq(Md(v, a0), a1));
            case "withoutmetadatavalue":
                return values.FindAll(v => !Ci.Eq(Md(v, a0), a1));
            case "anyhavemetadatavalue":
                return [new ItemValue(values.Exists(v => Ci.Eq(Md(v, a0), a1)) ? "true" : "false", null)];
            case "metadata":
                {
                    var output = new List<ItemValue>();
                    foreach (ItemValue v in values)
                    {
                        string s = v.Source?.GetMetadata(a0) ?? string.Empty;
                        if (s.Length > 0)
                        {
                            output.Add(new ItemValue(s, v.Source));
                        }
                    }

                    return output;
                }

            case "directoryname":
                {
                    string projectDir = ProjectDir;
                    return values.ConvertAll(v =>
                        new ItemValue(Escaping.Escape(Paths.DirectoryName(Paths.FullPath(projectDir, Escaping.Unescape(v.Value))) ?? string.Empty), v.Source));
                }

            case "getpathsofalldirectoriesabove":
                {
                    // Each item's directory and all of its ancestors, de-duplicated; results carry no metadata.
                    var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
                    var output = new List<ItemValue>();
                    foreach (ItemValue v in values)
                    {
                        string full = Paths.FullPath(ProjectDir, Paths.FixSeparators(Escaping.Unescape(v.Value)));
                        string? dir = Paths.DirectoryName(full);
                        while (dir is not null)
                        {
                            if (!seen.Add(dir))
                            {
                                break;
                            }

                            output.Add(new ItemValue(Escaping.Escape(dir), null));
                            string trimmed = dir.TrimEnd('/', '\\');
                            string? parent = Paths.DirectoryName(trimmed);
                            dir = parent is not null && parent.Length < dir.Length ? parent : null;
                        }
                    }

                    return output;
                }

            case "combine":
                return values.ConvertAll(v => new ItemValue(Escaping.Escape(Paths.Combine(Escaping.Unescape(v.Value), a0)), v.Source));
            case "exists":
                {
                    string projectDir = ProjectDir;
                    return values.FindAll(v =>
                    {
                        string full = Paths.FullPath(projectDir, Escaping.Unescape(v.Value));
                        return Paths.FileExists(full) || Paths.DirExists(full);
                    });
                }

            default:
                {
                    // Intrinsic item functions fall back to string instance methods on each item's identity.
                    var output = new List<ItemValue>(values.Count);
                    foreach (ItemValue v in values)
                    {
                        Val r;
                        try
                        {
                            r = Functions.CallInstance(FnCtx, Val.Str(Escaping.Unescape(v.Value)), name, args);
                        }
                        catch (EvalException e)
                        {
                            throw EvalException.Unsupported($"Item function \"{name}\" on @({itemType}): {e.Message}");
                        }

                        string s = r.ToEscapedString();
                        if (s.Length > 0)
                        {
                            output.Add(new ItemValue(s, v.Source));
                        }
                    }

                    return output;
                }
        }
    }
}
