using System.Collections.Concurrent;
using System.IO.Enumeration;
using System.Runtime.InteropServices;

namespace StaticGraph;

/// <summary>
/// Path helpers emulating <c>Path.GetFullPath</c>/<c>FileUtilities.NormalizePath</c> closely enough for graph
/// identity, plus the shared (per graph construction) file-system caches.
/// </summary>
internal static partial class Paths
{
    public static readonly bool IsWindows = OperatingSystem.IsWindows();
    public static readonly char Sep = Path.DirectorySeparatorChar;

    public static bool IsSep(char c) => c is '/' or '\\';

    public static string FixSeparators(string p) => IsWindows ? p.Replace('/', '\\') : p.Replace('\\', '/');

    public static bool IsRooted(ReadOnlySpan<char> p)
    {
        if (IsWindows)
        {
            return (p.Length >= 2 && p[1] == ':' && char.IsAsciiLetter(p[0])) || (p.Length > 0 && IsSep(p[0]));
        }

        return p.Length > 0 && IsSep(p[0]);
    }

    private static bool IsFullyQualified(string p)
    {
        if (IsWindows)
        {
            return (p.Length >= 3 && p[1] == ':' && IsSep(p[2])) || (p.Length >= 2 && IsSep(p[0]) && IsSep(p[1]));
        }

        return p.StartsWith('/');
    }

    /// <summary><c>Path.Combine</c> semantics: a rooted <paramref name="rel"/> wins.</summary>
    public static string Combine(string @base, string rel)
    {
        if (rel.Length == 0)
        {
            return @base;
        }

        if (@base.Length == 0 || IsRooted(rel))
        {
            return rel;
        }

        bool needSep = !IsSep(@base[^1]) && !(IsWindows && @base.Length == 2 && @base[1] == ':');
        return needSep ? string.Concat(@base, Sep == '\\' ? "\\" : "/", rel) : string.Concat(@base, rel);
    }

    /// <summary><c>Path.GetFullPath(Path.Combine(baseDir, path))</c>: separators normalized, dots collapsed, trailing separator kept.</summary>
    public static string FullPath(string baseDir, string path)
    {
        string combined;
        if (IsFullyQualified(path))
        {
            combined = path;
        }
        else if (IsWindows && IsRooted(path) && !(path.Length > 1 && path[1] == ':'))
        {
            // Drive-relative root (\foo): take the drive from the base.
            combined = string.Concat(baseDir.AsSpan(0, Math.Min(2, baseDir.Length)), path);
        }
        else
        {
            combined = Combine(baseDir, path);
        }

        return Normalize(combined);
    }

    /// <summary>True when <paramref name="p"/> is already in the form <see cref="Normalize"/> produces.</summary>
    private static bool IsNormalized(string p)
    {
        int start;
        if (IsWindows)
        {
            if (p.Length < 3 || p[1] != ':' || p[2] != '\\' || !char.IsAsciiLetter(p[0]))
            {
                return false;
            }

            start = 3;
        }
        else
        {
            if (p.Length < 1 || p[0] != '/')
            {
                return false;
            }

            start = 1;
        }

        char other = IsWindows ? '/' : '\\';
        int segStart = start;
        for (int i = start; i <= p.Length; i++)
        {
            if (i == p.Length || p[i] == Sep)
            {
                int len = i - segStart;
                if (len == 0)
                {
                    // Empty segment only allowed as a trailing separator of a non-root path.
                    if (!(i == p.Length && i > start))
                    {
                        return i == p.Length && i == start;
                    }
                }
                else if (p[segStart] == '.' && (len == 1 || (len == 2 && p[segStart + 1] == '.')))
                {
                    return false;
                }

                segStart = i + 1;
            }
            else if (p[i] == other)
            {
                return false;
            }
        }

        return true;
    }

    /// <summary>Collapses <c>.</c>, <c>..</c>, and duplicate separators; uses the platform separator.</summary>
    public static string Normalize(string p)
    {
        if (IsNormalized(p))
        {
            return p;
        }

        p = FixSeparators(p);
        string prefix;
        ReadOnlySpan<char> rest;
        if (IsWindows)
        {
            if (p.Length >= 2 && p[0] == '\\' && p[1] == '\\')
            {
                ReadOnlySpan<char> after = p.AsSpan(2);
                int s1 = after.IndexOf('\\');
                ReadOnlySpan<char> server = s1 < 0 ? after : after[..s1];
                ReadOnlySpan<char> afterServer = s1 < 0 ? [] : after[(s1 + 1)..];
                int s2 = afterServer.IndexOf('\\');
                ReadOnlySpan<char> share = s2 < 0 ? afterServer : afterServer[..s2];
                prefix = $"\\\\{server}\\{share}";
                int consumed = Math.Min(2 + server.Length + 1 + share.Length, p.Length);
                rest = p.AsSpan(consumed);
            }
            else if (p.Length >= 2 && p[1] == ':')
            {
                prefix = string.Concat(p.AsSpan(0, 2), "\\");
                rest = p.AsSpan(2).TrimStart('\\');
            }
            else
            {
                prefix = string.Empty;
                rest = p;
            }
        }
        else if (p.StartsWith('/'))
        {
            prefix = "/";
            rest = p.AsSpan(1);
        }
        else
        {
            prefix = string.Empty;
            rest = p;
        }

        bool trailing = rest.Length > 0 && rest[^1] == Sep;
        Span<Range> stack = rest.Length <= 512 ? stackalloc Range[rest.Length / 2 + 2] : new Range[rest.Length / 2 + 2];
        int depth = 0;
        foreach (Range r in rest.Split(Sep))
        {
            ReadOnlySpan<char> seg = rest[r];
            if (seg.IsEmpty || seg is ".")
            {
                continue;
            }

            if (seg is "..")
            {
                if (depth > 0)
                {
                    depth--;
                }

                continue;
            }

            stack[depth++] = r;
        }

        var sb = new ValueStringBuilder(stackalloc char[Math.Min(p.Length + 2, 512)]);
        sb.Append(prefix);
        if (IsWindows && prefix.StartsWith("\\\\", StringComparison.Ordinal) && depth > 0)
        {
            sb.Append(Sep);
        }

        for (int i = 0; i < depth; i++)
        {
            if (i > 0)
            {
                sb.Append(Sep);
            }

            sb.Append(rest[stack[i]]);
        }

        if (trailing && depth > 0)
        {
            sb.Append(Sep);
        }

        return sb.ToString();
    }

    /// <summary>Directory part, or null if there is no separator.</summary>
    public static string? DirectoryName(string p)
    {
        int idx = p.AsSpan().LastIndexOfAny('/', '\\');
        if (idx < 0)
        {
            return null;
        }

        if (idx == 0)
        {
            return p[..1];
        }

        if (IsWindows && idx == 2 && p[1] == ':')
        {
            return p[..3];
        }

        return p[..idx];
    }

    public static ReadOnlySpan<char> FileName(ReadOnlySpan<char> p)
    {
        int i = IsWindows ? p.LastIndexOfAny('/', '\\', ':') : p.LastIndexOfAny('/', '\\');
        return i < 0 ? p : p[(i + 1)..];
    }

    public static ReadOnlySpan<char> Extension(ReadOnlySpan<char> p)
    {
        ReadOnlySpan<char> name = FileName(p);
        int i = name.LastIndexOf('.');
        return i >= 0 && i + 1 < name.Length ? name[i..] : [];
    }

    public static ReadOnlySpan<char> FileNameWithoutExtension(ReadOnlySpan<char> p)
    {
        ReadOnlySpan<char> name = FileName(p);
        int i = name.LastIndexOf('.');
        return i >= 0 ? name[..i] : name;
    }

    public static string EnsureTrailingSlash(string p) => p.Length == 0 || IsSep(p[^1]) ? p : p + Sep;

    /// <summary>Root of a path, e.g. <c>C:\</c> or <c>/</c> (empty if relative).</summary>
    public static ReadOnlySpan<char> PathRoot(ReadOnlySpan<char> p)
    {
        if (IsWindows)
        {
            if (p.Length >= 3 && p[1] == ':' && IsSep(p[2]))
            {
                return p[..3];
            }

            if (p.Length >= 2 && p[1] == ':')
            {
                return p[..2];
            }
        }

        return p.Length > 0 && IsSep(p[0]) ? p[..1] : [];
    }

    /// <summary><c>FileUtilities.MakeRelative</c>.</summary>
    public static string MakeRelative(string @base, string path)
    {
        string b = EnsureTrailingSlash(Normalize(@base));
        string target = Normalize(path);
        string[] bsegs = b.Split(['/', '\\'], StringSplitOptions.RemoveEmptyEntries);
        string[] tsegs = target.Split(['/', '\\'], StringSplitOptions.RemoveEmptyEntries);
        int common = 0;
        while (common < bsegs.Length && common < tsegs.Length && Ci.Eq(bsegs[common], tsegs[common]))
        {
            common++;
        }

        if (common == 0)
        {
            return target;
        }

        var parts = new List<string>();
        for (int i = common; i < bsegs.Length; i++)
        {
            parts.Add("..");
        }

        parts.AddRange(tsegs.AsSpan(common));
        string s = string.Join(Sep, parts);
        if (path.Length > 0 && IsSep(path[^1]) && s.Length > 0)
        {
            s += Sep;
        }

        return s;
    }

    // ------------------------------------------------------------------------------------------ file system caches

    public const byte KindNone = 0;
    public const byte KindFile = 1;
    public const byte KindDir = 2;

    private static ConcurrentDictionary<string, byte> s_kinds = NewKinds();
    private static ConcurrentDictionary<string, DirListing> s_listings = new(Ci.Comparer);
    public static int Probes;

    private static ConcurrentDictionary<string, byte> NewKinds() =>
        new(IsWindows ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal);

    /// <summary>Clears the caches shared by all evaluations of one graph construction.</summary>
    public static void ClearFsCache()
    {
        s_kinds = NewKinds();
        s_listings = new(Ci.Comparer);
        Glob.ClearCache();
    }

    public sealed record DirListing(string[] Files, string[] Dirs);

    public static DirListing CachedListing(string dir, Func<string, DirListing> list)
    {
        string key = dir.TrimEnd('/', '\\');
        if (s_listings.TryGetValue(key, out DirListing? l))
        {
            return l;
        }

        return s_listings.GetOrAdd(key, list(dir));
    }

    private static byte PathKind(string p)
    {
        if (s_kinds.TryGetValue(p, out byte k))
        {
            return k;
        }

        Interlocked.Increment(ref Probes);
        k = ProbeKind(p);
        s_kinds[p] = k;
        return k;
    }

    private static byte ProbeKind(string p)
    {
        if (p.Length == 0)
        {
            return KindNone;
        }

        if (IsWindows && p.Length < 250)
        {
            uint attrs = GetFileAttributesW(p);
            if (attrs == uint.MaxValue)
            {
                return KindNone;
            }

            return (attrs & 0x10) != 0 ? KindDir : KindFile;
        }

        return File.Exists(p) ? KindFile : Directory.Exists(p) ? KindDir : KindNone;
    }

    [LibraryImport("kernel32.dll", StringMarshalling = StringMarshalling.Utf16)]
    private static partial uint GetFileAttributesW(string path);

    public static bool FileExists(string p) => PathKind(p) == KindFile;

    public static bool DirExists(string p) => PathKind(p) == KindDir;

    /// <summary>Lists a directory: (files, directories), each sorted by lowercase name.</summary>
    public static DirListing ListDirectory(string dir)
    {
        var files = new List<string>();
        var dirs = new List<string>();
        try
        {
            var options = new EnumerationOptions { AttributesToSkip = 0, IgnoreInaccessible = true, RecurseSubdirectories = false };
            var e = new FileSystemEnumerable<(string Name, bool IsDir)>(
                dir.Length == 0 ? "." : dir,
                static (ref FileSystemEntry entry) => (entry.FileName.ToString(), entry.IsDirectory),
                options);
            foreach ((string name, bool isDir) in e)
            {
                (isDir ? dirs : files).Add(name);
            }
        }
        catch (IOException)
        {
        }
        catch (UnauthorizedAccessException)
        {
        }

        string[] f = [.. files];
        string[] d = [.. dirs];
        Array.Sort(f, Ci.Comparison);
        Array.Sort(d, Ci.Comparison);
        return new DirListing(f, d);
    }
}
