using System.Runtime.CompilerServices;

namespace StaticGraph;

/// <summary>Case-insensitive helpers for MSBuild names and paths (OrdinalIgnoreCase semantics).</summary>
internal static class Ci
{
    public static readonly StringComparer Comparer = StringComparer.OrdinalIgnoreCase;

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    public static bool Eq(string? a, string? b) => string.Equals(a, b, StringComparison.OrdinalIgnoreCase);

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    public static bool Eq(ReadOnlySpan<char> a, ReadOnlySpan<char> b) => a.Equals(b, StringComparison.OrdinalIgnoreCase);

    public static string Lower(string s) => s.ToLowerInvariant();

    /// <summary>Ordinal comparison of the lowercase forms (deterministic ordering shared with the Rust parser).</summary>
    public static int Compare(string a, string b)
    {
        int n = Math.Min(a.Length, b.Length);
        for (int i = 0; i < n; i++)
        {
            char x = a[i], y = b[i];
            if (x != y)
            {
                x = char.ToLowerInvariant(x);
                y = char.ToLowerInvariant(y);
                if (x != y)
                {
                    return x - y;
                }
            }
        }

        return a.Length - b.Length;
    }

    public static readonly Comparison<string> Comparison = Compare;
}
