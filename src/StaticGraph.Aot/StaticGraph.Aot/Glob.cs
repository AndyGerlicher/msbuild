using System.Collections.Concurrent;
using System.Diagnostics;
using System.Text;
using System.Text.RegularExpressions;

namespace StaticGraph;

internal readonly record struct GlobMatch(string Include, string RecursiveDir);

/// <summary>MSBuild wildcard expansion for item includes (<c>*</c>, <c>?</c>, <c>**</c>) and Exclude/Remove/Update matching.</summary>
internal static class Glob
{
    public static int DirsListed;
    public static long Ticks;

    private static ConcurrentDictionary<string, GlobMatch[]> s_cache = new(StringComparer.Ordinal);
    private static ConcurrentDictionary<string, GlobMatch[]> s_excludedCache = new(StringComparer.Ordinal);
    private static readonly ConcurrentDictionary<string, Regex?> s_regexCache = new(StringComparer.Ordinal);

    public static void ClearCache()
    {
        s_cache = new(StringComparer.Ordinal);
        s_excludedCache = new(StringComparer.Ordinal);
        SpecMatcher.ClearCache();
    }

    private static bool HasWild(ReadOnlySpan<char> s) => s.ContainsAny('*', '?');

    /// <summary>Matches a single path segment against a pattern containing <c>*</c>/<c>?</c> (case-insensitive).</summary>
    public static bool SegmentMatches(ReadOnlySpan<char> p, ReadOnlySpan<char> n)
    {
        int pi = 0, ni = 0, star = -1, mark = 0;
        while (ni < n.Length)
        {
            if (pi < p.Length && (p[pi] == '?' || char.ToLowerInvariant(p[pi]) == char.ToLowerInvariant(n[ni])))
            {
                pi++;
                ni++;
            }
            else if (pi < p.Length && p[pi] == '*')
            {
                star = pi++;
                mark = ni;
            }
            else if (star >= 0)
            {
                pi = star + 1;
                ni = ++mark;
            }
            else
            {
                return false;
            }
        }

        while (pi < p.Length && p[pi] == '*')
        {
            pi++;
        }

        return pi == p.Length;
    }

    public static GlobMatch[] Expand(string projectDir, string pattern) => ExpandPruned(projectDir, pattern, []);

    /// <summary>
    /// Expands an (unescaped) wildcard include relative to <paramref name="projectDir"/>, never descending into
    /// directories matched by <paramref name="prune"/>. Shared across evaluations like MSBuild's EvaluationContext cache.
    /// </summary>
    public static GlobMatch[] ExpandPruned(string projectDir, string pattern, IReadOnlyList<SpecMatcher> prune)
    {
        var key = new StringBuilder(projectDir.Length + pattern.Length + 16).Append(projectDir.ToLowerInvariant()).Append('|').Append(pattern);
        foreach (SpecMatcher m in prune)
        {
            key.Append('|').Append(m.Text);
        }

        string k = key.ToString();
        if (s_cache.TryGetValue(k, out GlobMatch[]? cached))
        {
            return cached;
        }

        GlobMatch[] result = ExpandUncached(projectDir, pattern, prune);
        s_cache[k] = result;
        return result;
    }

    /// <summary>Glob matches with <paramref name="excludes"/> applied, cached by directory, pattern and <paramref name="excludeKey"/>.</summary>
    public static GlobMatch[] ExpandExcluding(string projectDir, string pattern, IReadOnlyList<SpecMatcher> prune, SpecSet excludes, string excludeKey)
    {
        string key = string.Concat(projectDir.ToLowerInvariant(), "|", pattern, "|", excludeKey);
        if (s_excludedCache.TryGetValue(key, out GlobMatch[]? cached))
        {
            return cached;
        }

        GlobMatch[] matches = ExpandPruned(projectDir, pattern, prune);
        if (!excludes.IsEmpty)
        {
            matches = Array.FindAll(matches, g => !excludes.Matches(Paths.FullPath(projectDir, g.Include)));
        }

        s_excludedCache[key] = matches;
        return matches;
    }

    private static GlobMatch[] ExpandUncached(string projectDir, string pattern, IReadOnlyList<SpecMatcher> prune)
    {
        long start = Stopwatch.GetTimestamp();
        pattern = Paths.FixSeparators(pattern);
        string[] segs = pattern.Split(Paths.Sep);
        int firstWild = Array.FindIndex(segs, s => HasWild(s));
        if (firstWild < 0)
        {
            return [];
        }

        string fixedWritten = firstWild == 0 ? string.Empty : string.Join(Paths.Sep, segs, 0, firstWild) + Paths.Sep;
        string baseAbs = fixedWritten.Length == 0 ? projectDir : Paths.FullPath(projectDir, fixedWritten);
        var rest = new List<string>(segs.AsSpan(firstWild).ToArray());
        if (rest[^1] == "**")
        {
            rest.Add("*");
        }

        var output = new List<GlobMatch>();
        new Walker(fixedWritten, [.. rest], prune, output).Walk(baseAbs, string.Empty, 0);
        Interlocked.Add(ref Ticks, Stopwatch.GetTimestamp() - start);
        return [.. output];
    }

    private static readonly Func<string, Paths.DirListing> s_list = dir =>
    {
        Interlocked.Increment(ref DirsListed);
        return Paths.ListDirectory(dir);
    };

    private readonly struct Walker(string fixedPart, string[] segs, IReadOnlyList<SpecMatcher> prune, List<GlobMatch> output)
    {
        private bool Pruned(string dirAbs)
        {
            foreach (SpecMatcher m in prune)
            {
                if (m.Matches(dirAbs))
                {
                    return true;
                }
            }

            return false;
        }

        public void Walk(string dirAbs, string rel, int i)
        {
            Paths.DirListing listing = Paths.CachedListing(dirAbs, s_list);
            WalkListed(dirAbs, rel, i, listing.Files, listing.Dirs);
        }

        private void WalkListed(string dirAbs, string rel, int i, string[] files, string[] dirs)
        {
            string seg = segs[i];
            if (i == segs.Length - 1)
            {
                foreach (string f in files)
                {
                    if (SegmentMatches(seg, f))
                    {
                        output.Add(new GlobMatch(string.Concat(fixedPart, rel, f), rel));
                    }
                }

                return;
            }

            if (seg == "**")
            {
                // Zero directories, then recurse keeping "**".
                WalkListed(dirAbs, rel, i + 1, files, dirs);
                foreach (string d in dirs)
                {
                    string sub = Paths.Combine(dirAbs, d);
                    if (!Pruned(sub))
                    {
                        Walk(sub, string.Concat(rel, d, Paths.Sep == '\\' ? "\\" : "/"), i);
                    }
                }

                return;
            }

            foreach (string d in dirs)
            {
                if (SegmentMatches(seg, d))
                {
                    string sub = Paths.Combine(dirAbs, d);
                    if (!Pruned(sub))
                    {
                        Walk(sub, string.Concat(rel, d, Paths.Sep == '\\' ? "\\" : "/"), i + 1);
                    }
                }
            }
        }
    }

    internal static Regex? GetRegex(string pattern) =>
        s_regexCache.GetOrAdd(pattern, static p =>
        {
            try
            {
                return new Regex(p, RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
            }
            catch (ArgumentException)
            {
                return null;
            }
        });
}

/// <summary>Exclude/Remove/Update specs: literal paths are hashed, wildcard patterns tested in order.</summary>
internal sealed class SpecSet
{
    private HashSet<string>? _literals;
    private List<SpecMatcher>? _patterns;

    public void Add(SpecMatcher m)
    {
        if (m.Regex is null)
        {
            (_literals ??= new HashSet<string>(StringComparer.OrdinalIgnoreCase)).Add(m.Text);
        }
        else
        {
            (_patterns ??= []).Add(m);
        }
    }

    public bool IsEmpty => _literals is null && _patterns is null;

    public bool Matches(string fullPath)
    {
        if (_literals is not null && _literals.Contains(fullPath))
        {
            return true;
        }

        if (_patterns is not null)
        {
            foreach (SpecMatcher p in _patterns)
            {
                if (p.Regex!.IsMatch(fullPath))
                {
                    return true;
                }
            }
        }

        return false;
    }
}

/// <summary>Matcher for one Exclude/Remove/Update spec: a literal full path (compared ignoring case) or a regex.</summary>
internal sealed class SpecMatcher
{
    /// <summary>Literal: the normalized full path. Pattern: the regex source.</summary>
    public readonly string Text;
    public readonly Regex? Regex;

    private SpecMatcher(string text, Regex? regex)
    {
        Text = text;
        Regex = regex;
    }

    /// <summary>For a <c>prefix/**</c> spec, a matcher for directories whose entire contents the spec excludes.</summary>
    public static SpecMatcher? DirPrefix(string projectDir, string spec)
    {
        string fixedSpec = Paths.FixSeparators(spec);
        if (!fixedSpec.EndsWith("**", StringComparison.Ordinal))
        {
            return null;
        }

        string prefix = fixedSpec[..^2];
        if (prefix.Length == 0 || prefix[^1] != Paths.Sep)
        {
            return null;
        }

        prefix = prefix.TrimEnd(Paths.Sep);
        return prefix.Length == 0 ? null : Create(projectDir, prefix);
    }

    private static ConcurrentDictionary<(string Dir, string Spec), SpecMatcher> s_matcherCache = new();

    public static void ClearCache() => s_matcherCache = new();

    public static SpecMatcher Create(string projectDir, string spec) =>
        s_matcherCache.TryGetValue((projectDir, spec), out SpecMatcher? m) ? m : s_matcherCache.GetOrAdd((projectDir, spec), CreateUncached(projectDir, spec));

    private static SpecMatcher CreateUncached(string projectDir, string spec)
    {
        string fixedSpec = Paths.FixSeparators(spec);
        string full = Paths.FullPath(projectDir, fixedSpec);
        if (!fixedSpec.AsSpan().ContainsAny('*', '?'))
        {
            return new SpecMatcher(full, null);
        }

        var re = new StringBuilder("^", full.Length * 2);
        for (int i = 0; i < full.Length; i++)
        {
            char c = full[i];
            if (c == '*' && i + 1 < full.Length && full[i + 1] == '*')
            {
                // `**` optionally followed by a separator matches any number of directories.
                i += 2;
                if (i < full.Length && Paths.IsSep(full[i]))
                {
                    re.Append(@"(?:[^\\/]*[\\/])*");
                }
                else
                {
                    re.Append(".*");
                    i--;
                }

                continue;
            }

            switch (c)
            {
                case '*': re.Append(@"[^\\/]*"); break;
                case '?': re.Append(@"[^\\/]"); break;
                case '\\' or '/': re.Append(@"[\\/]"); break;
                default: re.Append(Regex.Escape(c.ToString())); break;
            }
        }

        re.Append('$');
        string source = re.ToString();
        Regex? compiled = Glob.GetRegex(source);
        return compiled is null ? new SpecMatcher(full, null) : new SpecMatcher(source, compiled);
    }

    public bool Matches(string fullPath) => Regex is null ? Ci.Eq(Text, fullPath) : Regex.IsMatch(fullPath);
}
