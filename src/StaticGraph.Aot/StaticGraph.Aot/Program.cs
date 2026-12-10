using System.Diagnostics;
using System.Globalization;
using StaticGraph;

// msbuild-graph-aot [options] <project>...   (same flags as the Rust `msbuild-graph` CLI)
//   -p:Name=Value  -t:A;B  --tools <dir>  --mode full  --props A,B  --items T,U  --parallelism N  --repeat N
//   --json  --dot  --request <file>  --out <file> (write JSON to a file instead of stdout)

CultureInfo.DefaultThreadCurrentCulture = CultureInfo.InvariantCulture;
var req = new GraphRequest();
string? rawRequest = null;
int repeat = 1;
bool json = false, dot = false;
string? tools = null, outFile = null;
List<string>? items = null;
int? parallelism = null;

for (int i = 0; i < args.Length; i++)
{
    string a = args[i];
    string Next() => ++i < args.Length ? args[i] : Usage();
    string lower = a.ToLowerInvariant();
    if (StripPrefix(a, "-p:", "-property:", "/p:") is { } props)
    {
        foreach (string pair in props.Split(';'))
        {
            int eq = pair.IndexOf('=');
            if (eq > 0)
            {
                req.GlobalProperties[pair[..eq].Trim()] = pair[(eq + 1)..];
            }
        }
    }
    else if (StripPrefix(a, "-t:", "-target:") is { } targets)
    {
        req.EntryTargets = [.. targets.Split(';', StringSplitOptions.RemoveEmptyEntries)];
    }
    else
    {
        switch (lower)
        {
            case "--tools": tools = Next(); break;
            case "--mode": req.GraphMode = Next(); break;
            case "--props": req.PropertiesToReturn = [.. Next().Split(',')]; break;
            case "--items": items = [.. Next().Split(',')]; break;
            case "--parallelism": parallelism = int.Parse(Next(), CultureInfo.InvariantCulture); break;
            case "--repeat": repeat = int.Parse(Next(), CultureInfo.InvariantCulture); break;
            case "--json": json = true; break;
            case "--dot": dot = true; break;
            case "--out": outFile = Next(); json = true; break;
            case "--request": rawRequest = File.ReadAllText(Next()); break;
            case "-h" or "--help" or "-?": Usage(); break;
            default:
                if (a.StartsWith('-'))
                {
                    Usage();
                }

                req.EntryPoints.Add(new EntryPointRequest { ProjectPath = a });
                break;
        }
    }
}

if (rawRequest is not null)
{
    req = GraphRequest.FromJson(rawRequest);
}

if (items is not null)
{
    req.ItemTypesToReturn = items;
}

if (parallelism is not null)
{
    req.MaxDegreeOfParallelism = parallelism;
}

req.Toolset.ToolsPath ??= tools ?? FindTools();
if (req.EntryPoints.Count == 0)
{
    Usage();
}

var timings = new List<double>();
GraphResponse? r = null;
for (int k = 0; k < repeat; k++)
{
    long t = Stopwatch.GetTimestamp();
    r = Api.Run(req);
    timings.Add(Stopwatch.GetElapsedTime(t).TotalMilliseconds);
    if (r.Error is not null)
    {
        if (json)
        {
            WriteJson(r);
        }
        else
        {
            Console.Error.WriteLine($"error: {r.Error}");
        }

        return 1;
    }
}

if (json)
{
    WriteJson(r!);
}
else if (dot)
{
    Console.WriteLine("digraph g {");
    foreach (NodeOut n in r!.Nodes)
    {
        string gp = string.Join("\\n", n.GlobalProperties.Select(kv => $"{kv.Key}={kv.Value}"));
        Console.WriteLine($"  n{n.Id} [label=\"{Path.GetFileName(n.ProjectPath)}\\n{gp}\"]");
    }

    foreach (EdgeOut e in r.Edges)
    {
        Console.WriteLine($"  n{e.From} -> n{e.To}");
    }

    Console.WriteLine("}");
}
else
{
    GraphStats s = r!.Stats;
    var byType = new SortedDictionary<string, int>(StringComparer.Ordinal);
    foreach (NodeOut n in r.Nodes)
    {
        byType[n.ProjectType.ToString()] = byType.GetValueOrDefault(n.ProjectType.ToString()) + 1;
    }

    Console.WriteLine($"nodes: {r.Nodes.Count}  edges: {r.Edges.Count}  entry points: {r.EntryPointNodes.Count}  roots: {r.RootNodes.Count}");
    Console.WriteLine($"node types: {{{string.Join(", ", byType.Select(kv => $"\"{kv.Key}\": {kv.Value}"))}}}");
    Console.WriteLine($"evaluations: {s.Evaluations}  files parsed: {s.FilesParsed}  imports: {s.Imports}");
    if (r.Approximations.Count > 0)
    {
        Console.WriteLine($"approximated: {string.Join(", ", r.Approximations)}");
    }

    Console.WriteLine(
        $"cumulative ms: xml parse {s.XmlParseMs:F0}, pass1 {s.Pass1Ms:F0}, pass2 {s.Pass2Ms:F0}, items {s.ItemsMs:F0}, sdk resolve {s.SdkResolveMs:F0} ({s.SdkResolutions} resolutions), fs probes {s.FsProbes}");
}

if (repeat > 1 || !json || outFile is not null)
{
    Console.Error.WriteLine($"time: first {timings[0]:F1} ms, min {timings.Min():F1} ms, avg {timings.Average():F1} ms over {timings.Count} run(s)");
}

return 0;

void WriteJson(GraphResponse resp)
{
    if (outFile is not null)
    {
        using FileStream fs = File.Create(outFile);
        resp.WriteJson(fs, indented: true);
        return;
    }

    using Stream stdout = Console.OpenStandardOutput();
    resp.WriteJson(stdout, indented: true);
    stdout.WriteByte((byte)'\n');
}

static string? StripPrefix(string a, params ReadOnlySpan<string> prefixes)
{
    foreach (string p in prefixes)
    {
        if (a.StartsWith(p, StringComparison.OrdinalIgnoreCase))
        {
            return a[p.Length..];
        }
    }

    return null;
}

static string? FindTools()
{
    if (Environment.GetEnvironmentVariable("MSBUILD_TOOLS_PATH") is { } t)
    {
        return t;
    }

    string exe = OperatingSystem.IsWindows() ? "dotnet.exe" : "dotnet";
    foreach (string dir in (Environment.GetEnvironmentVariable("PATH") ?? string.Empty).Split(Path.PathSeparator, StringSplitOptions.RemoveEmptyEntries))
    {
        if (!File.Exists(Path.Combine(dir, exe)))
        {
            continue;
        }

        string sdk = Path.Combine(dir, "sdk");
        if (!Directory.Exists(sdk))
        {
            return null;
        }

        (long[] V, string Path)? best = null;
        foreach (string d in Directory.EnumerateDirectories(sdk))
        {
            if (Functions.ParseSimpleVersion(Path.GetFileName(d)) is { } v && File.Exists(Path.Combine(d, "MSBuild.dll"))
                && (best is null || Functions.CompareVersions(v, best.Value.V) > 0))
            {
                best = (v, d);
            }
        }

        return best?.Path;
    }

    return null;
}

static string Usage()
{
    Console.Error.WriteLine("usage: msbuild-graph-aot [-p:Name=Value] [-t:Targets] [--tools dir] [--mode full] [--props A,B] [--items T] [--parallelism N] [--repeat N] [--json|--dot] [--out file] [--request file] <project>...");
    Environment.Exit(2);
    return string.Empty;
}
