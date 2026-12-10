using System.Buffers;

namespace StaticGraph;

/// <summary>MSBuild escaping (<c>%XX</c>), matching <c>EscapingUtilities</c>.</summary>
internal static class Escaping
{
    private static readonly SearchValues<char> s_special = SearchValues.Create("%*?@$();'");
    private static readonly SearchValues<char> s_wildcards = SearchValues.Create("*?");

    private static int HexVal(char c) => c switch
    {
        >= '0' and <= '9' => c - '0',
        >= 'a' and <= 'f' => c - 'a' + 10,
        >= 'A' and <= 'F' => c - 'A' + 10,
        _ => -1,
    };

    /// <summary>Unescapes every <c>%XX</c> sequence, like <c>EscapingUtilities.UnescapeAll</c>. Returns the input when unchanged.</summary>
    public static string Unescape(string s)
    {
        int first = s.IndexOf('%');
        if (first < 0)
        {
            return s;
        }

        var sb = new ValueStringBuilder(stackalloc char[256]);
        sb.Append(s.AsSpan(0, first));
        bool changed = false;
        int i = first;
        while (i < s.Length)
        {
            char c = s[i];
            if (c == '%' && i + 2 < s.Length)
            {
                int h = HexVal(s[i + 1]), l = HexVal(s[i + 2]);
                if (h >= 0 && l >= 0)
                {
                    sb.Append((char)(h * 16 + l));
                    i += 3;
                    changed = true;
                    continue;
                }
            }

            sb.Append(c);
            i++;
        }

        if (!changed)
        {
            sb.Dispose();
            return s;
        }

        return sb.ToString();
    }

    /// <summary>Escapes MSBuild special characters as lowercase <c>%xx</c>, like <c>EscapingUtilities.Escape</c>.</summary>
    public static string Escape(string s)
    {
        int first = s.AsSpan().IndexOfAny(s_special);
        if (first < 0)
        {
            return s;
        }

        var sb = new ValueStringBuilder(stackalloc char[256]);
        sb.Append(s.AsSpan(0, first));
        for (int i = first; i < s.Length; i++)
        {
            char c = s[i];
            if (s_special.Contains(c))
            {
                sb.Append('%');
                sb.Append("0123456789abcdef"[c >> 4]);
                sb.Append("0123456789abcdef"[c & 0xf]);
            }
            else
            {
                sb.Append(c);
            }
        }

        return sb.ToString();
    }

    public static bool HasWildcards(ReadOnlySpan<char> escaped) => escaped.ContainsAny(s_wildcards);
}
