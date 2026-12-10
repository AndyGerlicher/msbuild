using System.Collections.Concurrent;
using System.Diagnostics;
using System.Text.Json;

namespace StaticGraph;

internal sealed record SdkReference(string Name, string? Version, string? MinVersion)
{
    /// <summary>Parses <c>Name</c>, <c>Name/Version</c> or <c>Name/min=Version</c>.</summary>
    public static SdkReference Parse(string s)
    {
        s = s.Trim();
        int slash = s.IndexOf('/');
        if (slash < 0)
        {
            return new SdkReference(s, null, null);
        }

        string name = s[..slash].Trim();
        string v = s[(slash + 1)..].Trim();
        return v.StartsWith("min=", StringComparison.Ordinal) ? new SdkReference(name, null, v[4..]) : new SdkReference(name, v, null);
    }

    public static List<SdkReference> ParseList(string s)
    {
        var list = new List<SdkReference>();
        foreach (string part in s.Split(';', StringSplitOptions.TrimEntries | StringSplitOptions.RemoveEmptyEntries))
        {
            list.Add(Parse(part));
        }

        return list;
    }
}

/// <summary>
/// MSBuild project SDK resolution, covering the resolvers that matter for static graph: the default resolver
/// (<c>&lt;MSBuildSDKsPath&gt;/&lt;Name&gt;/Sdk</c>), already-restored NuGet SDKs (version from the reference or global.json
/// <c>msbuild-sdks</c>), and the .NET SDK workload locators (no imports).
/// </summary>
internal sealed class SdkResolver
{
    private static readonly string[] s_workloadLocators =
        ["Microsoft.NET.SDK.WorkloadAutoImportPropsLocator", "Microsoft.NET.SDK.WorkloadManifestTargetsLocator"];

    public readonly List<string> SdksPaths;
    public readonly string? NuGetPackages;
    private readonly ConcurrentDictionary<string, Dictionary<string, string>?> _globalJson = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, string?> _globalJsonPaths = new(StringComparer.OrdinalIgnoreCase);
    private readonly ConcurrentDictionary<string, Lazy<string[]>> _cache = new(StringComparer.Ordinal);
    public int Resolutions;
    public long ResolveTicks;

    public SdkResolver(List<string> sdksPaths, string? nugetPackages)
    {
        SdksPaths = sdksPaths;
        NuGetPackages = nugetPackages ?? Environment.GetEnvironmentVariable("NUGET_PACKAGES");
        if (NuGetPackages is null)
        {
            string? home = Environment.GetEnvironmentVariable(OperatingSystem.IsWindows() ? "USERPROFILE" : "HOME");
            if (home is not null)
            {
                NuGetPackages = Paths.Combine(Paths.Combine(home, ".nuget"), "packages");
            }
        }
    }

    /// <summary>Directories containing the SDK's Sdk.props/Sdk.targets (none: resolved, but no imports).</summary>
    public string[] Resolve(SdkReference sdk, string projectDir)
    {
        // Resolution depends on the reference and the nearest global.json, not on the individual project directory.
        string key = $"{sdk.Name.ToLowerInvariant()}|{sdk.Version}|{NearestGlobalJson(projectDir)}";
        Lazy<string[]> lazy = _cache.GetOrAdd(key, _ => new Lazy<string[]>(() =>
        {
            long t = Stopwatch.GetTimestamp();
            try
            {
                return ResolveUncached(sdk, projectDir);
            }
            finally
            {
                Interlocked.Add(ref ResolveTicks, Stopwatch.GetTimestamp() - t);
                Interlocked.Increment(ref Resolutions);
            }
        }));
        return lazy.Value;
    }

    private string? NearestGlobalJson(string dir)
    {
        string key = dir.TrimEnd('/', '\\');
        if (_globalJsonPaths.TryGetValue(key, out string? v))
        {
            return v;
        }

        string candidate = Paths.Combine(key, "global.json");
        string? result;
        if (Paths.FileExists(candidate))
        {
            result = candidate.ToLowerInvariant();
        }
        else
        {
            string? parent = Paths.DirectoryName(key);
            result = parent is not null && parent.Length < key.Length && parent.Length > 0 ? NearestGlobalJson(parent) : null;
        }

        _globalJsonPaths[key] = result;
        return result;
    }

    private string[] ResolveUncached(SdkReference sdk, string projectDir)
    {
        foreach (string p in SdksPaths)
        {
            string dir = Paths.Combine(Paths.Combine(p, sdk.Name), "Sdk");
            if (Paths.DirExists(dir))
            {
                return [dir];
            }
        }

        string? version = sdk.Version ?? GlobalJsonVersion(projectDir, sdk.Name);
        if (version is not null && NuGetPackages is not null)
        {
            string dir = Paths.Combine(Paths.Combine(Paths.Combine(NuGetPackages, sdk.Name.ToLowerInvariant()), version.ToLowerInvariant()), "Sdk");
            if (Paths.DirExists(dir))
            {
                return [dir];
            }

            throw EvalException.Unsupported(
                $"SDK '{sdk.Name}/{version}' is not restored in '{NuGetPackages}'; the native evaluator does not restore NuGet SDKs");
        }

        foreach (string w in s_workloadLocators)
        {
            if (Ci.Eq(w, sdk.Name))
            {
                return [];
            }
        }

        throw EvalException.Invalid($"Could not resolve SDK \"{sdk.Name}\".");
    }

    private string? GlobalJsonVersion(string projectDir, string name)
    {
        Dictionary<string, string>? sdks = GlobalJsonSdks(projectDir);
        return sdks is not null && sdks.TryGetValue(name, out string? v) ? v : null;
    }

    private Dictionary<string, string>? GlobalJsonSdks(string start)
    {
        if (_globalJson.TryGetValue(start, out Dictionary<string, string>? cached))
        {
            return cached;
        }

        string dir = start;
        string? found = null;
        while (true)
        {
            string candidate = Paths.Combine(dir, "global.json");
            if (Paths.FileExists(candidate))
            {
                found = candidate;
                break;
            }

            string trimmed = dir.TrimEnd('/', '\\');
            string? parent = Paths.DirectoryName(trimmed);
            if (parent is null || parent.Length >= trimmed.Length || parent.Length == 0)
            {
                break;
            }

            dir = parent;
        }

        Dictionary<string, string>? result = null;
        if (found is not null)
        {
            try
            {
                using JsonDocument doc = JsonDocument.Parse(File.ReadAllBytes(found), new JsonDocumentOptions { CommentHandling = JsonCommentHandling.Skip, AllowTrailingCommas = true });
                if (doc.RootElement.ValueKind == JsonValueKind.Object && doc.RootElement.TryGetProperty("msbuild-sdks", out JsonElement sdks) && sdks.ValueKind == JsonValueKind.Object)
                {
                    result = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
                    foreach (JsonProperty p in sdks.EnumerateObject())
                    {
                        if (p.Value.ValueKind == JsonValueKind.String)
                        {
                            result.TryAdd(p.Name, p.Value.GetString()!);
                        }
                    }
                }
            }
            catch (Exception e) when (e is IOException or JsonException or UnauthorizedAccessException)
            {
            }
        }

        _globalJson[start] = result;
        return result;
    }
}
