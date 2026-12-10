using System.Collections.Concurrent;
using System.Globalization;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.RegularExpressions;

namespace StaticGraph;

/// <summary>Process-wide inputs to property functions, plus per-graph-construction caches.</summary>
internal sealed class FnEnv(string toolsPath, string extensionsPath, string sdksPath)
{
    public readonly string ToolsPath = toolsPath;
    public readonly string ExtensionsPath = extensionsPath;
    public readonly string SdksPath = sdksPath;

    /// <summary>Functions that were approximated rather than faithfully implemented (reported as warnings).</summary>
    public readonly ConcurrentDictionary<string, byte> Approximations = new(StringComparer.Ordinal);

    /// <summary>Parsed conditions, shared by all evaluations (imports repeat the same conditions thousands of times).</summary>
    public readonly ConcurrentDictionary<string, Condition.Node> Conditions = new(StringComparer.Ordinal);

    public FnEnv() : this(string.Empty, string.Empty, string.Empty)
    {
    }

    public void Approximate(string f) => Approximations.TryAdd(f, 0);
}

internal enum ValKind : byte
{
    Str,
    Bool,
    Int,
    Dbl,
    Char,
    Arr,
    Ver,
    Match,
    Date,

    /// <summary>Already-final (unescaped) text that must not be re-escaped, e.g. <c>[MSBuild]::Unescape</c>.</summary>
    Raw,
    Null,
}

internal sealed class Val
{
    public readonly ValKind Kind;
    public readonly string? S;
    public readonly long I;
    public readonly double D;
    public readonly string[]? Arr;
    public readonly long[]? Ver;
    public readonly DateTime Date;
    public readonly bool MatchSuccess;

    private Val(ValKind kind, string? s = null, long i = 0, double d = 0, string[]? arr = null, long[]? ver = null, DateTime date = default, bool success = false)
    {
        Kind = kind;
        S = s;
        I = i;
        D = d;
        Arr = arr;
        Ver = ver;
        Date = date;
        MatchSuccess = success;
    }

    public static readonly Val True = new(ValKind.Bool, i: 1);
    public static readonly Val False = new(ValKind.Bool, i: 0);
    public static readonly Val Null = new(ValKind.Null);

    public static Val Str(string s) => new(ValKind.Str, s);

    public static Val RawStr(string s) => new(ValKind.Raw, s);

    public static Val Bool(bool b) => b ? True : False;

    public static Val Int(long i) => new(ValKind.Int, i: i);

    public static Val Dbl(double d) => new(ValKind.Dbl, d: d);

    public static Val Char(char c) => new(ValKind.Char, i: c);

    public static Val Array(string[] a) => new(ValKind.Arr, arr: a);

    public static Val Version(long[] v) => new(ValKind.Ver, ver: v);

    public static Val MatchResult(bool success, string value, string[] groups) => new(ValKind.Match, value, arr: groups, success: success);

    public static Val DateTimeVal(DateTime d) => new(ValKind.Date, date: d);

    public bool IsTrue => Kind == ValKind.Bool && I != 0;

    public string ToPlainString() => Kind switch
    {
        ValKind.Str or ValKind.Raw or ValKind.Match => S!,
        ValKind.Bool => I != 0 ? "True" : "False",
        ValKind.Int => I.ToString(CultureInfo.InvariantCulture),
        ValKind.Dbl => FormatDouble(D),
        ValKind.Char => ((char)I).ToString(),
        ValKind.Arr => string.Join(';', Arr!),
        ValKind.Ver => string.Join('.', Ver!),
        ValKind.Date => Date.ToString("M/d/yyyy h:mm:ss tt", CultureInfo.InvariantCulture),
        _ => string.Empty,
    };

    /// <summary>Escaped string form for insertion into an expression result (function results are escaped by MSBuild).</summary>
    public string ToEscapedString() => Kind switch
    {
        ValKind.Arr => string.Join(';', System.Array.ConvertAll(Arr!, Escaping.Escape)),
        ValKind.Raw => S!,
        _ => Escaping.Escape(ToPlainString()),
    };

    private static string FormatDouble(double d)
    {
        if (double.IsNaN(d))
        {
            return "NaN";
        }

        if (double.IsInfinity(d))
        {
            return d > 0 ? "∞" : "-∞";
        }

        if (d == Math.Truncate(d) && Math.Abs(d) < 1e15)
        {
            return ((long)d).ToString(CultureInfo.InvariantCulture);
        }

        return d.ToString("R", CultureInfo.InvariantCulture);
    }
}

internal readonly struct CallCtx(FnEnv env, string projectDir, string thisFileDir)
{
    public readonly FnEnv Env = env;
    public readonly string ProjectDir = projectDir;
    public readonly string ThisFileDir = thisFileDir;
}

/// <summary>
/// Property functions: <c>[MSBuild]::...</c> intrinsics, the allow-listed BCL statics, and string/version instance
/// methods. Anything not implemented throws <see cref="ErrorKind.Unsupported"/> so callers can fall back to MSBuild.
/// </summary>
internal static class Functions
{
    private static string Arg(string[]? args, int i, string f) =>
        args is not null && i < args.Length ? args[i] : throw EvalException.Invalid($"Missing argument {i} for {f}");

    private static string? OptArg(string[]? args, int i) => args is not null && i < args.Length ? args[i] : null;

    private static int NArgs(string[]? args) => args?.Length ?? 0;

    public static long? ParseInt(string? s) =>
        s is not null && long.TryParse(s.AsSpan().Trim(), NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out long v) ? v : null;

    private static long ArgInt(string[]? args, int i, string f)
    {
        string s = Arg(args, i, f);
        return ParseInt(s) ?? throw EvalException.Invalid($"Argument \"{s}\" of {f} is not an integer");
    }

    private readonly record struct Num(bool IsInt, long I, double D)
    {
        public double F => IsInt ? I : D;
    }

    private static Num ArgNum(string[]? args, int i, string f)
    {
        string s = Arg(args, i, f);
        if (ParseInt(s) is long l)
        {
            return new Num(true, l, 0);
        }

        return double.TryParse(s.AsSpan().Trim(), NumberStyles.Float, CultureInfo.InvariantCulture, out double d)
            ? new Num(false, 0, d)
            : throw EvalException.Invalid($"Argument \"{s}\" of {f} is not a number");
    }

    private static Val Arith(string[]? args, string f, Func<long, long, long> op, Func<double, double, double> opd)
    {
        Num a = ArgNum(args, 0, f), b = ArgNum(args, 1, f);
        if (a.IsInt && b.IsInt)
        {
            try
            {
                return Val.Int(op(a.I, b.I));
            }
            catch (Exception e) when (e is OverflowException or DivideByZeroException)
            {
                throw EvalException.Invalid($"Arithmetic error in {f}");
            }
        }

        return Val.Dbl(opd(a.F, b.F));
    }

    private static bool IgnoreCaseArg(string[]? args, int i) => OptArg(args, i)?.Contains("ignorecase", StringComparison.OrdinalIgnoreCase) == true;

    /// <summary>Lenient version parsing used by <c>[MSBuild]::Version*</c>: optional leading v, stops at the first non-version character.</summary>
    public static long[]? ParseSimpleVersion(string s)
    {
        ReadOnlySpan<char> t = s.AsSpan().Trim();
        if (t.Length > 0 && t[0] is 'v' or 'V')
        {
            t = t[1..];
        }

        int end = t.IndexOfAnyExcept("0123456789.");
        if (end >= 0)
        {
            t = t[..end];
        }

        if (t.IsEmpty)
        {
            return null;
        }

        var v = new long[4];
        int i = 0;
        foreach (Range r in t.Split('.'))
        {
            if (i >= 4 || t[r].IsEmpty || !long.TryParse(t[r], NumberStyles.None, CultureInfo.InvariantCulture, out v[i]))
            {
                return null;
            }

            i++;
        }

        return v;
    }

    /// <summary>Strict <c>System.Version.Parse</c>.</summary>
    public static long[]? ParseSystemVersion(string s)
    {
        string[] parts = s.Trim().Split('.');
        if (parts.Length is < 2 or > 4)
        {
            return null;
        }

        var v = new long[parts.Length];
        for (int i = 0; i < parts.Length; i++)
        {
            if (!long.TryParse(parts[i].AsSpan().Trim(), NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out v[i]) || v[i] < 0)
            {
                return null;
            }
        }

        return v;
    }

    public static int CompareVersions(long[] a, long[] b)
    {
        int n = Math.Min(a.Length, b.Length);
        for (int i = 0; i < n; i++)
        {
            int c = a[i].CompareTo(b[i]);
            if (c != 0)
            {
                return c;
            }
        }

        return a.Length.CompareTo(b.Length);
    }

    private static int VersionCmp(string[]? args, string f)
    {
        string a = Arg(args, 0, f), b = Arg(args, 1, f);
        long[] va = ParseSimpleVersion(a) ?? throw EvalException.Invalid($"Version string \"{a}\" was not in a correct format");
        long[] vb = ParseSimpleVersion(b) ?? throw EvalException.Invalid($"Version string \"{b}\" was not in a correct format");
        return CompareVersions(va, vb);
    }

    private static bool OsPlatformMatches(string name) => name.Trim().ToLowerInvariant() switch
    {
        "windows" => OperatingSystem.IsWindows(),
        "linux" => OperatingSystem.IsLinux(),
        "osx" or "macos" => OperatingSystem.IsMacOS(),
        "freebsd" => OperatingSystem.IsFreeBSD(),
        _ => false,
    };

    private static string ArchName() => RuntimeInformation.ProcessArchitecture switch
    {
        Architecture.X64 => "X64",
        Architecture.Arm64 => "Arm64",
        Architecture.X86 => "X86",
        _ => "Arm",
    };

    private static string Rid() =>
        $"{(OperatingSystem.IsWindows() ? "win" : OperatingSystem.IsMacOS() ? "osx" : "linux")}-{ArchName().ToLowerInvariant()}";

    /// <summary>MSBuild's legacy <c>StableStringHash</c> (CommunicationsUtilities.GetHashCode) over UTF-16 code units.</summary>
    public static int StableStringHash(string s)
    {
        // Reads past the end hit the string's null terminator (and we pad to complete the last int).
        var chars = new ushort[s.Length + 3];
        for (int k = 0; k < s.Length; k++)
        {
            chars[k] = s[k];
        }

        unchecked
        {
            int hash1 = (5381 << 16) + 5381;
            int hash2 = hash1;
            long len = s.Length;
            int idx = 0;
            int Read(int i) => (int)(chars[i] | ((uint)chars[i + 1] << 16));
            while (len > 0)
            {
                hash1 = ((hash1 << 5) + hash1 + (hash1 >> 27)) ^ Read(idx);
                if (len <= 2)
                {
                    break;
                }

                hash2 = ((hash2 << 5) + hash2 + (hash2 >> 27)) ^ Read(idx + 2);
                idx += 4;
                len -= 4;
            }

            return hash1 + (hash2 * 1566083941);
        }
    }

    private static string GetDirectoryNameOfFileAbove(string start, string file)
    {
        string dir = Paths.Normalize(start);
        while (true)
        {
            if (Paths.FileExists(Paths.Combine(dir, file)))
            {
                return dir.TrimEnd('/', '\\');
            }

            string trimmed = dir.TrimEnd('/', '\\');
            string? parent = Paths.DirectoryName(trimmed);
            if (parent is not null && parent.Length < trimmed.Length && parent.Length > 0)
            {
                dir = parent;
            }
            else
            {
                return string.Empty;
            }
        }
    }

    private static string SpecialFolder(string name)
    {
        int dot = name.LastIndexOf('.');
        string n = (dot >= 0 ? name[(dot + 1)..] : name).ToLowerInvariant();
        static string Env(string k) => Environment.GetEnvironmentVariable(k) ?? string.Empty;
        return n switch
        {
            "userprofile" => OperatingSystem.IsWindows() ? Env("USERPROFILE") : Env("HOME"),
            "programfiles" => Env("ProgramFiles"),
            "programfilesx86" => Env("ProgramFiles(x86)"),
            "commonprogramfiles" => Env("CommonProgramFiles"),
            "commonprogramfilesx86" => Env("CommonProgramFiles(x86)"),
            "applicationdata" => Env("APPDATA"),
            "localapplicationdata" => Env("LOCALAPPDATA"),
            "commonapplicationdata" => Env("ProgramData"),
            "windows" => Env("windir"),
            "system" => Env("windir") + "\\System32",
            _ => string.Empty,
        };
    }

    /// <summary>Normalizes <c>System.IO.Path</c> / <c>System.IO.Path, mscorlib</c> etc. to a lowercase type name.</summary>
    private static string NormalizeType(string t)
    {
        int comma = t.IndexOf(',');
        string l = (comma >= 0 ? t[..comma] : t).Trim().ToLowerInvariant();
        if (l is "msbuild" or "microsoft.build.evaluation.intrinsicfunctions")
        {
            return "msbuild";
        }

        return l.StartsWith("system.", StringComparison.Ordinal) ? l[7..] : l;
    }

    private static string Resolve(in CallCtx ctx, string p) => Paths.FullPath(ctx.ProjectDir, Paths.FixSeparators(p));

    private static Regex CreateRegex(string pattern, string f)
    {
        try
        {
            return new Regex(pattern, RegexOptions.CultureInvariant);
        }
        catch (ArgumentException e)
        {
            throw EvalException.Invalid($"{f}: invalid regular expression: {e.Message}");
        }
    }

    public static Val CallStatic(in CallCtx ctx, string typeName, string method, string[]? args)
    {
        string ty = NormalizeType(typeName);
        string m = method.ToLowerInvariant();
        string f = $"[{typeName}]::{method}";

        switch (ty)
        {
            case "msbuild":
                return CallMsBuild(ctx, m, args, f, typeName, method);
            case "string":
                switch (m)
                {
                    case "isnullorempty": return Val.Bool(Arg(args, 0, f).Length == 0);
                    case "isnullorwhitespace": return Val.Bool(string.IsNullOrWhiteSpace(Arg(args, 0, f)));
                    case "copy": return Val.Str(Arg(args, 0, f));
                    case "concat": return Val.Str(string.Concat(args ?? []));
                    case "join": return Val.Str(string.Join(Arg(args, 0, f), args!.AsSpan(1)));
                    case "equals": return Val.Bool(Arg(args, 0, f) == Arg(args, 1, f));
                    case "empty": return Val.Str(string.Empty);
                    case "format":
                        {
                            string s = Arg(args, 0, f);
                            for (int i = 1; i < args!.Length; i++)
                            {
                                s = s.Replace($"{{{i - 1}}}", args[i], StringComparison.Ordinal);
                            }

                            return s.Contains('{') ? throw Unsupported(f) : Val.Str(s);
                        }
                }

                break;
            case "io.path":
                switch (m)
                {
                    case "combine":
                    case "join":
                        {
                            string combined = string.Empty;
                            foreach (string p in args ?? [])
                            {
                                if (m == "join" && combined.Length > 0)
                                {
                                    combined = Paths.IsSep(combined[^1]) || (p.Length > 0 && Paths.IsSep(p[0])) ? combined + p : combined + Paths.Sep + p;
                                }
                                else
                                {
                                    combined = Paths.Combine(combined, p);
                                }
                            }

                            return Val.Str(combined);
                        }

                    case "getfullpath": return Val.Str(Resolve(ctx, Arg(args, 0, f)));
                    case "getdirectoryname":
                        {
                            string p = Arg(args, 0, f);
                            return p.Length == 0 ? Val.Null : Val.Str(Paths.DirectoryName(Paths.FixSeparators(p)) ?? string.Empty);
                        }

                    case "getfilename": return Val.Str(Paths.FileName(Arg(args, 0, f)).ToString());
                    case "getfilenamewithoutextension": return Val.Str(Paths.FileNameWithoutExtension(Arg(args, 0, f)).ToString());
                    case "getextension": return Val.Str(Paths.Extension(Arg(args, 0, f)).ToString());
                    case "hasextension": return Val.Bool(!Paths.Extension(Arg(args, 0, f)).IsEmpty);
                    case "ispathrooted": return Val.Bool(Paths.IsRooted(Arg(args, 0, f)));
                    case "ispathfullyqualified":
                        {
                            string p = Arg(args, 0, f);
                            return Val.Bool(Paths.IsRooted(p) && (!Paths.IsWindows || (p.Length > 1 && p[1] == ':') || p.StartsWith("\\\\", StringComparison.Ordinal)));
                        }

                    case "changeextension":
                        {
                            string p = Arg(args, 0, f), ext = Arg(args, 1, f);
                            int cur = Paths.Extension(p).Length;
                            string b = p[..^cur];
                            return Val.Str(b + (ext.Length == 0 || ext[0] == '.' ? ext : "." + ext));
                        }

                    case "getpathroot": return Val.Str(Paths.PathRoot(Arg(args, 0, f)).ToString());
                    case "gettemppath": return Val.Str(Paths.EnsureTrailingSlash(Path.GetTempPath()));
                    case "directoryseparatorchar": return Val.Char(Paths.Sep);
                    case "altdirectoryseparatorchar": return Val.Char('/');
                    case "pathseparator": return Val.Char(Paths.IsWindows ? ';' : ':');
                    case "getrelativepath":
                        return Val.Str(Paths.MakeRelative(Resolve(ctx, Arg(args, 0, f)), Resolve(ctx, Arg(args, 1, f))).TrimEnd('/', '\\'));
                    case "trimendingdirectoryseparator":
                        {
                            string p = Arg(args, 0, f);
                            return Val.Str(p.Length > Paths.PathRoot(p).Length ? p.TrimEnd('/', '\\') : p);
                        }
                }

                break;
            case "io.file":
                switch (m)
                {
                    case "exists":
                        {
                            string p = Arg(args, 0, f);
                            return Val.Bool(p.Length > 0 && Paths.FileExists(Resolve(ctx, p)));
                        }

                    case "readalltext":
                        try
                        {
                            return Val.Str(File.ReadAllText(Resolve(ctx, Arg(args, 0, f))));
                        }
                        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
                        {
                            throw EvalException.Invalid($"{f}: {e.Message}");
                        }
                }

                break;
            case "io.directory" when m == "exists":
                {
                    string p = Arg(args, 0, f);
                    return Val.Bool(p.Length > 0 && Paths.DirExists(Resolve(ctx, p)));
                }

            case "environment":
                switch (m)
                {
                    case "getenvironmentvariable":
                        return Environment.GetEnvironmentVariable(Arg(args, 0, f)) is { } v ? Val.Str(v) : Val.Null;
                    case "newline": return Val.Str(Environment.NewLine);
                    case "processorcount": return Val.Int(Environment.ProcessorCount);
                    case "is64bitoperatingsystem" or "is64bitprocess": return Val.Bool(Environment.Is64BitProcess);
                    case "machinename": return Val.Str(Environment.MachineName);
                    case "username": return Val.Str(Environment.UserName);
                    case "currentdirectory": return Val.Str(Environment.CurrentDirectory);
                    case "getfolderpath": return Val.Str(SpecialFolder(Arg(args, 0, f)));
                }

                break;
            case "version" when m == "parse":
                return Val.Version(ParseSystemVersion(Arg(args, 0, f)) ?? throw EvalException.Invalid($"{f}: invalid version"));
            case "text.regularexpressions.regex":
                switch (m)
                {
                    case "ismatch": return Val.Bool(CreateRegex(Arg(args, 1, f), f).IsMatch(Arg(args, 0, f)));
                    case "replace": return Val.Str(CreateRegex(Arg(args, 1, f), f).Replace(Arg(args, 0, f), Arg(args, 2, f)));
                    case "match":
                        {
                            Match mt = CreateRegex(Arg(args, 1, f), f).Match(Arg(args, 0, f));
                            if (!mt.Success)
                            {
                                return Val.MatchResult(false, string.Empty, [string.Empty]);
                            }

                            var groups = new string[mt.Groups.Count];
                            for (int i = 0; i < groups.Length; i++)
                            {
                                groups[i] = mt.Groups[i].Value;
                            }

                            return Val.MatchResult(true, mt.Value, groups);
                        }
                }

                break;
            case "runtime.interopservices.runtimeinformation":
                switch (m)
                {
                    case "processarchitecture" or "osarchitecture": return Val.Str(ArchName());
                    case "runtimeidentifier": return Val.Str(Rid());
                    case "osdescription": return Val.Str(RuntimeInformation.OSDescription);
                    case "isosplatform":
                        {
                            string a = Arg(args, 0, f);
                            return Val.Bool(OsPlatformMatches(a[(a.LastIndexOf('.') + 1)..]));
                        }
                }

                break;
            case "operatingsystem":
                switch (m)
                {
                    case "iswindows": return Val.Bool(OperatingSystem.IsWindows());
                    case "islinux": return Val.Bool(OperatingSystem.IsLinux());
                    case "ismacos": return Val.Bool(OperatingSystem.IsMacOS());
                    case "isfreebsd": return Val.Bool(OperatingSystem.IsFreeBSD());
                    case "isosplatform": return Val.Bool(OsPlatformMatches(Arg(args, 0, f)));
                }

                break;
            case "math":
                switch (m)
                {
                    case "max" or "min":
                        {
                            Num a = ArgNum(args, 0, f), b = ArgNum(args, 1, f);
                            if (a.IsInt && b.IsInt)
                            {
                                return Val.Int(m == "max" ? Math.Max(a.I, b.I) : Math.Min(a.I, b.I));
                            }

                            return Val.Dbl(m == "max" ? Math.Max(a.F, b.F) : Math.Min(a.F, b.F));
                        }

                    case "abs":
                        {
                            Num a = ArgNum(args, 0, f);
                            return a.IsInt ? Val.Int(Math.Abs(a.I)) : Val.Dbl(Math.Abs(a.D));
                        }

                    case "floor": return Val.Dbl(Math.Floor(ArgNum(args, 0, f).F));
                    case "ceiling": return Val.Dbl(Math.Ceiling(ArgNum(args, 0, f).F));
                }

                break;
            case "int32" or "int64" when m == "parse": return Val.Int(ArgInt(args, 0, f));
            case "int32" when m == "maxvalue": return Val.Int(int.MaxValue);
            case "int32" when m == "minvalue": return Val.Int(int.MinValue);
            case "double" when m == "parse": return Val.Dbl(ArgNum(args, 0, f).F);
            case "convert":
                switch (m)
                {
                    case "toint32" or "toint64": return Val.Int(ArgInt(args, 0, f));
                    case "tostring": return Val.Str(Arg(args, 0, f));
                    case "tochar":
                        {
                            string s = Arg(args, 0, f);
                            return s.Length > 0 ? Val.Char(s[0]) : throw EvalException.Invalid($"{f}: empty string");
                        }
                }

                break;
            case "datetimeoffset" when m == "fromunixtimeseconds":
                return Val.DateTimeVal(DateTimeOffset.FromUnixTimeSeconds(ArgInt(args, 0, f)).UtcDateTime);
            case "guid" when m == "newguid": return Val.Str(Guid.NewGuid().ToString());
            case "datetime":
                switch (m)
                {
                    case "now": return Val.DateTimeVal(DateTime.Now);
                    case "utcnow": return Val.DateTimeVal(DateTime.UtcNow);
                    case "today": return Val.DateTimeVal(DateTime.Today);
                }

                break;
            case "stringcomparison": return Val.Str(method);
            case "char" when m == "isdigit":
                {
                    string s = Arg(args, 0, f);
                    int i = (int)(ParseInt(OptArg(args, 1)) ?? 0);
                    return Val.Bool(i >= 0 && i < s.Length && char.IsAsciiDigit(s[i]));
                }

            // Windows SDK / reference assembly discovery: approximated as "not found". These feed SDK location
            // properties, not project references, so they don't affect graph shape in practice.
            case "microsoft.build.utilities.toollocationhelper":
                switch (m)
                {
                    case "getplatformsdklocation" or "getplatformsdkdisplayname" or "getpathtostandardlibraries"
                        or "getpathtoreferenceassemblies" or "getlatestsdktargetplatformversion" or "getplatformsdkpropsfilelocation"
                        or "getfoldersindirectory" or "getpathtodotnetframeworksdk" or "getpathtodotnetframework":
                        ctx.Env.Approximate($"[{typeName}]::{method}");
                        return Val.Str(string.Empty);
                }

                break;
        }

        throw Unsupported(f);
    }

    private static EvalException Unsupported(string f) =>
        EvalException.Unsupported($"Property function {f} is not supported by the native graph evaluator");

    private static Val CallMsBuild(in CallCtx ctx, string m, string[]? args, string f, string typeName, string method)
    {
        switch (m)
        {
            case "add": return Arith(args, f, static (a, b) => checked(a + b), static (a, b) => a + b);
            case "subtract": return Arith(args, f, static (a, b) => checked(a - b), static (a, b) => a - b);
            case "multiply": return Arith(args, f, static (a, b) => checked(a * b), static (a, b) => a * b);
            case "divide": return Arith(args, f, static (a, b) => a / b, static (a, b) => a / b);
            case "modulo": return Arith(args, f, static (a, b) => a % b, static (a, b) => a % b);
            case "bitwiseor": return Val.Int(ArgInt(args, 0, f) | ArgInt(args, 1, f));
            case "bitwiseand": return Val.Int(ArgInt(args, 0, f) & ArgInt(args, 1, f));
            case "bitwisexor": return Val.Int(ArgInt(args, 0, f) ^ ArgInt(args, 1, f));
            case "bitwisenot": return Val.Int(~ArgInt(args, 0, f));
            case "escape": return Val.Str(Escaping.Escape(Arg(args, 0, f)));

            // MSBuild special-cases Unescape: its result is inserted without re-escaping.
            case "unescape": return Val.RawStr(Escaping.Unescape(Arg(args, 0, f)));
            case "valueordefault":
                {
                    string a = Arg(args, 0, f);
                    return Val.Str(a.Length == 0 ? OptArg(args, 1) ?? string.Empty : a);
                }

            case "ensuretrailingslash": return Val.Str(Paths.EnsureTrailingSlash(Paths.FixSeparators(Arg(args, 0, f))));
            case "normalizepath" or "normalizedirectory":
                {
                    string combined = string.Empty;
                    foreach (string p in args ?? [])
                    {
                        combined = Paths.Combine(combined, Paths.FixSeparators(p));
                    }

                    string full = Resolve(ctx, combined);
                    return Val.Str(m == "normalizedirectory" ? Paths.EnsureTrailingSlash(full) : full);
                }

            case "makerelative": return Val.Str(Paths.MakeRelative(Arg(args, 0, f), Arg(args, 1, f)));
            case "getdirectorynameoffileabove":
                return Val.Str(GetDirectoryNameOfFileAbove(Resolve(ctx, Arg(args, 0, f)), Arg(args, 1, f)));
            case "getpathoffileabove":
                {
                    string file = Arg(args, 0, f);
                    string? startArg = OptArg(args, 1);
                    string start = string.IsNullOrEmpty(startArg) ? ctx.ThisFileDir : Resolve(ctx, startArg);
                    string dir = GetDirectoryNameOfFileAbove(start, file);
                    return Val.Str(dir.Length == 0 ? dir : Paths.Combine(dir, file));
                }

            case "isosplatform": return Val.Bool(OsPlatformMatches(Arg(args, 0, f)));
            case "isosunixlike": return Val.Bool(!OperatingSystem.IsWindows());
            case "isrunningfromvisualstudio": return Val.False;
            case "getvsinstallroot": return Val.Str(string.Empty);
            case "getmsbuildextensionspath": return Val.Str(ctx.Env.ExtensionsPath);
            case "getmsbuildsdkspath": return Val.Str(ctx.Env.SdksPath);
            case "gettoolsdirectory32" or "gettoolsdirectory64" or "getcurrenttoolsdirectory": return Val.Str(ctx.Env.ToolsPath);
            case "getprogramfiles32": return Val.Str(Environment.GetEnvironmentVariable("ProgramFiles(x86)") ?? string.Empty);
            case "versionequals": return Val.Bool(VersionCmp(args, f) == 0);
            case "versionnotequals": return Val.Bool(VersionCmp(args, f) != 0);
            case "versiongreaterthan": return Val.Bool(VersionCmp(args, f) > 0);
            case "versiongreaterthanorequals": return Val.Bool(VersionCmp(args, f) >= 0);
            case "versionlessthan": return Val.Bool(VersionCmp(args, f) < 0);
            case "versionlessthanorequals": return Val.Bool(VersionCmp(args, f) <= 0);
            case "gettargetframeworkidentifier": return Val.Str(Framework.Parse(Arg(args, 0, f))?.Identifier ?? "Unsupported");
            case "gettargetframeworkversion":
                {
                    int parts = (int)(ParseInt(OptArg(args, 1)) ?? 2);
                    Framework? fw = Framework.Parse(Arg(args, 0, f));
                    return Val.Str(fw is null ? "0.0" : Framework.FormatVersion(fw.Version, parts));
                }

            case "gettargetplatformidentifier": return Val.Str(Framework.Parse(Arg(args, 0, f))?.Platform ?? string.Empty);
            case "gettargetplatformversion":
                {
                    int parts = (int)(ParseInt(OptArg(args, 1)) ?? 2);
                    Framework? fw = Framework.Parse(Arg(args, 0, f));
                    return Val.Str(Framework.FormatVersion(fw?.PlatformVersion ?? new uint[4], parts));
                }

            case "istargetframeworkcompatible":
                {
                    Framework? a = Framework.Parse(Arg(args, 0, f)), b = Framework.Parse(Arg(args, 1, f));
                    return Val.Bool(a is not null && b is not null && Framework.IsCompatible(a, b));
                }

            case "stablestringhash":
                if (NArgs(args) > 1 && !Arg(args, 1, f).Equals("legacy", StringComparison.OrdinalIgnoreCase))
                {
                    throw Unsupported(f);
                }

                return Val.Int(StableStringHash(Arg(args, 0, f)));
            case "arefeaturesenabled":
                {
                    long[] wave = ParseSimpleVersion(Arg(args, 0, f)) ?? new long[4];
                    string? env = Environment.GetEnvironmentVariable("MSBUILDDISABLEFEATURESFROMVERSION");
                    long[]? disabledFrom = env is null ? null : ParseSimpleVersion(env);
                    return Val.Bool(disabledFrom is null || CompareVersions(wave, disabledFrom) < 0);
                }

            case "converttobase64": return Val.Str(Convert.ToBase64String(Encoding.UTF8.GetBytes(Arg(args, 0, f))));
            case "convertfrombase64":
                try
                {
                    return Val.Str(Encoding.UTF8.GetString(Convert.FromBase64String(Arg(args, 0, f))));
                }
                catch (FormatException)
                {
                    throw EvalException.Invalid("Invalid base64");
                }

            case "substringbyasciichars":
                {
                    string s = Arg(args, 0, f);
                    int start = (int)Math.Max(0, ArgInt(args, 1, f));
                    int len = (int)Math.Max(0, ArgInt(args, 2, f));
                    if (start > s.Length)
                    {
                        return Val.Str(string.Empty);
                    }

                    int end = (int)Math.Min((long)start + len, s.Length);
                    return Val.Str(string.Create(end - start, (s, start), static (span, st) =>
                    {
                        for (int i = 0; i < span.Length; i++)
                        {
                            char c = st.s[st.start + i];
                            span[i] = c is >= ' ' and <= '~' && "<>:\"/\\|?*".IndexOf(c) < 0 ? c : '_';
                        }
                    }));
                }

            case "getregistryvalue" or "getregistryvaluefromview": return Val.Null;
            case "doestaskhostexist": return Val.True;
            case "isrunningfromvisualstudiodevenv": return Val.False;
        }

        throw Unsupported(f);
    }

    public static Val CallInstance(in CallCtx ctx, Val recv, string method, string[]? args)
    {
        string m = method.ToLowerInvariant();
        string f = "." + method;

        switch (recv.Kind)
        {
            case ValKind.Str or ValKind.Raw:
                try
                {
                    return StringMethod(recv.S!, m, args, f);
                }
                catch (EvalException e) when (e.Kind == ErrorKind.Unsupported)
                {
                    throw EvalException.Unsupported($"Property function String{f} is not supported by the native graph evaluator");
                }

            case ValKind.Ver:
                {
                    long[] v = recv.Ver!;
                    switch (m)
                    {
                        case "major": return Val.Int(v[0]);
                        case "minor": return Val.Int(v.Length > 1 ? v[1] : -1);
                        case "build": return Val.Int(v.Length > 2 ? v[2] : -1);
                        case "revision": return Val.Int(v.Length > 3 ? v[3] : -1);
                        case "tostring":
                            {
                                int n = (int)(ParseInt(OptArg(args, 0)) ?? v.Length);
                                if (n > v.Length)
                                {
                                    throw EvalException.Invalid("Version.ToString: field count too large");
                                }

                                return Val.Str(string.Join('.', v.AsSpan(0, n).ToArray()));
                            }

                        case "compareto":
                            return Val.Int(Math.Sign(CompareVersions(v, ParseSystemVersion(Arg(args, 0, f)) ?? [])));
                    }

                    break;
                }

            case ValKind.Match:
                switch (m)
                {
                    case "groups": return Val.Array(recv.Arr!);
                    case "success": return Val.Bool(recv.MatchSuccess);
                    case "value" or "tostring": return Val.Str(recv.S!);
                }

                break;
            case ValKind.Date:
                switch (m)
                {
                    case "tostring":
                        return Val.Str(recv.Date.ToString(OptArg(args, 0) ?? "M/d/yyyy h:mm:ss tt", CultureInfo.InvariantCulture));
                    case "year": return Val.Int(recv.Date.Year);
                    case "month": return Val.Int(recv.Date.Month);
                    case "day": return Val.Int(recv.Date.Day);
                    case "ticks": return Val.Int(recv.Date.Ticks);
                    case "utcdatetime" or "datetime" or "touniversaltime": return recv;
                }

                break;
            case ValKind.Arr:
                switch (m)
                {
                    case "length" or "count": return Val.Int(recv.Arr!.Length);
                    case "getvalue" or "get_item" or "item":
                        {
                            long i = ArgInt(args, 0, f);
                            return Val.Str(i >= 0 && i < recv.Arr!.Length ? recv.Arr[i] : string.Empty);
                        }
                }

                break;
            default:
                {
                    // Numbers, booleans, chars: support ToString/Equals/CompareTo through their string form.
                    string s = recv.ToPlainString();
                    return m switch
                    {
                        "tostring" => Val.Str(s),
                        "equals" => Val.Bool(Ci.Eq(s, Arg(args, 0, f))),
                        _ => StringMethod(s, m, args, f),
                    };
                }
        }

        string what = recv.Kind switch
        {
            ValKind.Ver => "Version",
            ValKind.Match => "Match",
            ValKind.Date => "DateTime",
            _ => "Array",
        };
        throw EvalException.Unsupported($"Property function {what}{f} is not supported by the native graph evaluator");
    }

    private static char[] CharSet(string[]? args)
    {
        if (args is null)
        {
            return [];
        }

        var sb = new StringBuilder();
        foreach (string a in args)
        {
            sb.Append(a);
        }

        return sb.ToString().ToCharArray();
    }

    private static int CheckIndex(string s, long i) =>
        i >= 0 && i <= s.Length ? (int)i : throw EvalException.Invalid($"Index {i} was out of range for \"{s}\"");

    private static Val StringMethod(string s, string m, string[]? args, string f)
    {
        int n = NArgs(args);
        switch (m)
        {
            case "length": return Val.Int(s.Length);
            case "tostring": return Val.Str(s);
            case "tolower" or "tolowerinvariant": return Val.Str(s.ToLowerInvariant());
            case "toupper" or "toupperinvariant": return Val.Str(s.ToUpperInvariant());
            case "trim" or "trimstart" or "trimend":
                {
                    char[] set = CharSet(args);
                    return Val.Str(m switch
                    {
                        "trim" => set.Length == 0 ? s.Trim() : s.Trim(set),
                        "trimstart" => set.Length == 0 ? s.TrimStart() : s.TrimStart(set),
                        _ => set.Length == 0 ? s.TrimEnd() : s.TrimEnd(set),
                    });
                }

            case "contains" or "startswith" or "endswith" or "equals":
                {
                    string x = Arg(args, 0, f);
                    StringComparison cmp = IgnoreCaseArg(args, 1) ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal;
                    return Val.Bool(m switch
                    {
                        "contains" => s.Contains(x, cmp),
                        "startswith" => s.StartsWith(x, cmp),
                        "endswith" => s.EndsWith(x, cmp),
                        _ => s.Equals(x, cmp),
                    });
                }

            case "compareto": return Val.Int(Math.Sign(string.CompareOrdinal(s, Arg(args, 0, f))));
            case "indexof" or "lastindexof":
                {
                    string x = Arg(args, 0, f);
                    bool ic = n >= 2 && IgnoreCaseArg(args, n - 1);
                    StringComparison cmp = ic ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal;
                    if (m == "indexof")
                    {
                        int from = n >= 2 && !ic && ParseInt(OptArg(args, 1)) is long st ? CheckIndex(s, st) : 0;
                        return Val.Int(s.IndexOf(x, from, cmp));
                    }

                    return Val.Int(s.LastIndexOf(x, cmp));
                }

            case "indexofany": return Val.Int(s.IndexOfAny(Arg(args, 0, f).ToCharArray()));
            case "substring":
                {
                    int start = CheckIndex(s, ArgInt(args, 0, f));
                    if (n >= 2)
                    {
                        long len = ArgInt(args, 1, f);
                        if (len < 0 || start + len > s.Length)
                        {
                            throw EvalException.Invalid($"Index {len} was out of range for \"{s}\"");
                        }

                        return Val.Str(s.Substring(start, (int)len));
                    }

                    return Val.Str(s[start..]);
                }

            case "remove":
                {
                    int start = CheckIndex(s, ArgInt(args, 0, f));
                    if (n >= 2)
                    {
                        long len = ArgInt(args, 1, f);
                        if (len < 0 || start + len > s.Length)
                        {
                            throw EvalException.Invalid($"Index {len} was out of range for \"{s}\"");
                        }

                        return Val.Str(s.Remove(start, (int)len));
                    }

                    return Val.Str(s[..start]);
                }

            case "insert": return Val.Str(s.Insert(CheckIndex(s, ArgInt(args, 0, f)), Arg(args, 1, f)));
            case "replace":
                {
                    string a = Arg(args, 0, f);
                    return a.Length == 0 ? throw EvalException.Invalid("String cannot be of zero length") : Val.Str(s.Replace(a, Arg(args, 1, f), StringComparison.Ordinal));
                }

            case "split":
                {
                    char[] set = n == 0 ? [' '] : args![0].ToCharArray();
                    bool removeEmpty = n >= 2 && Arg(args, n - 1, f).Contains("removeemptyentries", StringComparison.OrdinalIgnoreCase);
                    return Val.Array(s.Split(set, removeEmpty ? StringSplitOptions.RemoveEmptyEntries : StringSplitOptions.None));
                }

            case "padleft" or "padright":
                {
                    int w = (int)ArgInt(args, 0, f);
                    string? c = OptArg(args, 1);
                    char pad = string.IsNullOrEmpty(c) ? ' ' : c[0];
                    return Val.Str(m == "padleft" ? s.PadLeft(w, pad) : s.PadRight(w, pad));
                }

            case "get_chars" or "chars":
                {
                    long i = ArgInt(args, 0, f);
                    return i >= 0 && i < s.Length ? Val.Char(s[(int)i]) : throw EvalException.Invalid("Index out of range");
                }

            // `Value` on a string: regex Group objects are represented as their string value.
            case "normalize" or "value": return Val.Str(s);
            case "toint32" or "toint64": return Val.Int(ParseInt(s) ?? throw EvalException.Invalid("Not an integer"));
        }

        throw EvalException.Unsupported($"String{f}");
    }
}
