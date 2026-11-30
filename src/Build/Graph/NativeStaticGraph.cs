// Licensed to the .NET Foundation under one or more agreements.
// The .NET Foundation licenses this file to you under the MIT license.

using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using Microsoft.Build.Construction;
using Microsoft.Build.Evaluation;
using Microsoft.Build.Framework;
#if NET
using System.Runtime.CompilerServices;
#endif

namespace Microsoft.Build.Graph;

/// <summary>
/// Prototype bridge to the native (Rust) static graph parser in src/StaticGraph.Native.
/// </summary>
/// <remarks>
/// Deliberately written against public MSBuild APIs only (ProjectCollection, Project, ProjectRootElement), so that
/// hosts that load a shipped MSBuild (e.g. QuickBuild) can use the same code. The native library is located via the
/// MSBUILDNATIVEGRAPHPATH environment variable (full path to the library) or next to this assembly.
/// </remarks>
internal sealed class NativeStaticGraph
{
    internal const string LibraryPathEnvironmentVariable = "MSBUILDNATIVEGRAPHPATH";

    private NativeStaticGraph(
        IReadOnlyList<Node> nodes,
        IReadOnlyList<Edge> edges,
        IReadOnlyList<int> entryPointNodes,
        IReadOnlyList<int> rootNodes,
        IReadOnlyList<string> approximations,
        NativeError? error,
        double elapsedMilliseconds,
        int evaluations)
    {
        Nodes = nodes;
        Edges = edges;
        EntryPointNodes = entryPointNodes;
        RootNodes = rootNodes;
        Approximations = approximations;
        Error = error;
        ElapsedMilliseconds = elapsedMilliseconds;
        Evaluations = evaluations;
    }

    public IReadOnlyList<Node> Nodes { get; }

    public IReadOnlyList<Edge> Edges { get; }

    public IReadOnlyList<int> EntryPointNodes { get; }

    public IReadOnlyList<int> RootNodes { get; }

    /// <summary>Constructs the native evaluator approximated (results may differ from MSBuild if they matter).</summary>
    public IReadOnlyList<string> Approximations { get; }

    /// <summary>Non-null if graph construction failed. Kind "Unsupported" means: fall back to the managed graph.</summary>
    public NativeError? Error { get; }

    public double ElapsedMilliseconds { get; }

    public int Evaluations { get; }

    internal sealed record NativeError(string Kind, string Message, string? File)
    {
        public bool IsUnsupported => Kind.Equals("Unsupported", StringComparison.Ordinal);

        public override string ToString() => File is null ? $"{Kind}: {Message}" : $"{Kind}: {Message} ({File})";
    }

    internal sealed record Node(
        int Id,
        string ProjectPath,
        IReadOnlyDictionary<string, string> GlobalProperties,
        string ProjectType,
        IReadOnlyList<string> DefaultTargets,
        IReadOnlyList<int> References,
        IReadOnlyList<string>? Targets);

    internal sealed record Edge(int From, int To, string ItemType, string Targets);

    /// <summary>
    /// True if the native library can be loaded in this process.
    /// </summary>
    public static bool IsAvailable(out string? reason)
    {
#if NET
        return Interop.TryInitialize(out reason);
#else
        reason = "The native static graph prototype is only wired up for .NET (Core) MSBuild.";
        return false;
#endif
    }

    /// <summary>
    /// Builds the graph natively for the same inputs a managed <see cref="ProjectGraph"/> would use.
    /// </summary>
    /// <param name="entryPoints">Graph entry points.</param>
    /// <param name="projectCollection">Collection whose toolset, environment and global properties are emulated.</param>
    /// <param name="entryTargets">Targets for target-list computation; null or empty means default targets.</param>
    /// <param name="mode">Graph mode.</param>
    /// <param name="degreeOfParallelism">Native evaluation parallelism.</param>
    public static NativeStaticGraph Build(
        IEnumerable<ProjectGraphEntryPoint> entryPoints,
        ProjectCollection projectCollection,
        ICollection<string>? entryTargets = null,
        ProjectGraphMode mode = ProjectGraphMode.Default,
        int degreeOfParallelism = 0)
    {
#if NET
        if (!Interop.TryInitialize(out string? reason))
        {
            throw new InvalidOperationException(reason);
        }

        byte[] request = CreateRequest(entryPoints, projectCollection, entryTargets, mode, degreeOfParallelism);
        using var resolver = new HostSdkResolver(projectCollection);
        string response = Interop.Build(request, resolver);
        return Parse(response);
#else
        throw new PlatformNotSupportedException("The native static graph prototype is only wired up for .NET (Core) MSBuild.");
#endif
    }

    /// <summary>
    /// Serializes a native GraphRequest. The toolset, reserved and environment properties are captured from an
    /// empty in-memory project evaluated in <paramref name="projectCollection"/>, so the native evaluator sees
    /// exactly what the managed evaluator would.
    /// </summary>
    internal static byte[] CreateRequest(
        IEnumerable<ProjectGraphEntryPoint> entryPoints,
        ProjectCollection projectCollection,
        ICollection<string>? entryTargets,
        ProjectGraphMode mode,
        int degreeOfParallelism)
    {
        var toolset = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var reserved = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        var environment = new SortedDictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        CaptureBaseProperties(projectCollection, toolset, reserved, environment);

        using var stream = new MemoryStream();
        using (var w = new Utf8JsonWriter(stream))
        {
            w.WriteStartObject();

            w.WriteStartArray("entryPoints");
            foreach (ProjectGraphEntryPoint entryPoint in entryPoints)
            {
                w.WriteStartObject();
                w.WriteString("projectPath", entryPoint.ProjectFile);
                w.WriteStartObject("globalProperties");

                // Like ProjectGraph's default ProjectInstance factory, only the entry point's global properties apply
                // (the ProjectCollection's global properties are not layered in when explicit ones are passed).
                if (entryPoint.GlobalProperties is not null)
                {
                    foreach (KeyValuePair<string, string> p in entryPoint.GlobalProperties)
                    {
                        w.WriteString(p.Key, p.Value);
                    }
                }

                w.WriteEndObject();
                w.WriteEndObject();
            }

            w.WriteEndArray();

            if (entryTargets is { Count: > 0 })
            {
                w.WriteStartArray("entryTargets");
                foreach (string t in entryTargets)
                {
                    w.WriteStringValue(t);
                }

                w.WriteEndArray();
            }

            w.WriteString("graphMode", mode == ProjectGraphMode.Full ? "Full" : "Partial");
            if (degreeOfParallelism > 0)
            {
                w.WriteNumber("maxDegreeOfParallelism", degreeOfParallelism);
            }

            w.WriteStartObject("toolset");
            WriteMap(w, "properties", toolset);
            WriteMap(w, "reservedProperties", reserved);
            WriteMap(w, "environment", environment);
            if (toolset.TryGetValue("MSBuildSDKsPath", out string? sdksPath))
            {
                w.WriteString("sdksPath", ProjectCollection.Unescape(sdksPath));
            }

            if (reserved.TryGetValue("MSBuildToolsPath", out string? toolsPath))
            {
                w.WriteString("toolsPath", ProjectCollection.Unescape(toolsPath));
            }

            if (toolset.TryGetValue("MSBuildExtensionsPath", out string? extensionsPath))
            {
                w.WriteString("extensionsPath", ProjectCollection.Unescape(extensionsPath));
            }

            w.WriteEndObject();

            w.WriteEndObject();
        }

        // NUL-terminate for the C ABI.
        stream.WriteByte(0);
        return stream.ToArray();

        static void WriteMap(Utf8JsonWriter w, string name, IDictionary<string, string> map)
        {
            w.WriteStartObject(name);
            foreach (KeyValuePair<string, string> p in map)
            {
                w.WriteString(p.Key, p.Value);
            }

            w.WriteEndObject();
        }
    }

    private static void CaptureBaseProperties(
        ProjectCollection projectCollection,
        IDictionary<string, string> toolset,
        IDictionary<string, string> reserved,
        IDictionary<string, string> environment)
    {
        ProjectRootElement root = ProjectRootElement.Create(projectCollection);
        root.FullPath = Path.Combine(Path.GetTempPath(), $"__native_graph_seed_{Guid.NewGuid():N}.proj");
        var project = new Project(root, globalProperties: null, toolsVersion: null, projectCollection);
        try
        {
            foreach (ProjectProperty property in project.Properties)
            {
                string name = property.Name;
                if (property.IsGlobalProperty
                    || name.StartsWith("MSBuildProject", StringComparison.OrdinalIgnoreCase)
                    || name.StartsWith("MSBuildThisFile", StringComparison.OrdinalIgnoreCase))
                {
                    continue;
                }

                string escaped = ProjectCollection.Escape(property.EvaluatedValue);
                if (property.IsEnvironmentProperty)
                {
                    environment[name] = escaped;
                }
                else if (property.IsReservedProperty)
                {
                    reserved[name] = escaped;
                }
                else
                {
                    toolset[name] = escaped;
                }
            }
        }
        finally
        {
            projectCollection.UnloadProject(project);
        }
    }

    internal static NativeStaticGraph Parse(string json)
    {
        using JsonDocument doc = JsonDocument.Parse(json);
        JsonElement root = doc.RootElement;

        NativeError? error = null;
        if (root.TryGetProperty("error", out JsonElement e) && e.ValueKind == JsonValueKind.Object)
        {
            error = new NativeError(
                e.GetProperty("kind").GetString() ?? "Internal",
                e.GetProperty("message").GetString() ?? string.Empty,
                e.TryGetProperty("file", out JsonElement f) ? f.GetString() : null);
        }

        var nodes = new List<Node>();
        foreach (JsonElement n in root.GetProperty("nodes").EnumerateArray())
        {
            var globals = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
            foreach (JsonProperty p in n.GetProperty("globalProperties").EnumerateObject())
            {
                globals[p.Name] = p.Value.GetString() ?? string.Empty;
            }

            nodes.Add(new Node(
                n.GetProperty("id").GetInt32(),
                n.GetProperty("projectPath").GetString() ?? string.Empty,
                globals,
                n.GetProperty("projectType").GetString() ?? string.Empty,
                Strings(n.GetProperty("defaultTargets")),
                n.GetProperty("references").EnumerateArray().Select(r => r.GetInt32()).ToArray(),
                n.TryGetProperty("targets", out JsonElement t) ? Strings(t) : null));
        }

        var edges = new List<Edge>();
        foreach (JsonElement ed in root.GetProperty("edges").EnumerateArray())
        {
            edges.Add(new Edge(
                ed.GetProperty("from").GetInt32(),
                ed.GetProperty("to").GetInt32(),
                ed.GetProperty("itemType").GetString() ?? string.Empty,
                ed.TryGetProperty("targets", out JsonElement tt) ? tt.GetString() ?? string.Empty : string.Empty));
        }

        JsonElement stats = root.GetProperty("stats");
        return new NativeStaticGraph(
            nodes,
            edges,
            root.GetProperty("entryPointNodes").EnumerateArray().Select(x => x.GetInt32()).ToArray(),
            root.GetProperty("rootNodes").EnumerateArray().Select(x => x.GetInt32()).ToArray(),
            root.TryGetProperty("approximations", out JsonElement a) ? Strings(a) : [],
            error,
            stats.GetProperty("elapsedMs").GetDouble(),
            stats.GetProperty("evaluations").GetInt32());

        static string[] Strings(JsonElement array) => array.EnumerateArray().Select(s => s.GetString() ?? string.Empty).ToArray();
    }

    /// <summary>
    /// Resolves SDKs for the native evaluator using MSBuild's own SDK resolvers: a tiny in-memory project importing
    /// the SDK is evaluated and the directories of its direct SDK imports are returned.
    /// </summary>
    private sealed class HostSdkResolver : IDisposable
    {
        private const string ProbeImport = "__native_graph_sdk_probe__.props";

        private readonly ProjectCollection _projectCollection;
        private readonly ConcurrentDictionary<string, Lazy<IntPtr>> _results = new(StringComparer.OrdinalIgnoreCase);
        private readonly ConcurrentDictionary<string, string?> _globalJsonByDirectory = new(StringComparer.OrdinalIgnoreCase);
        private readonly ConcurrentDictionary<string, ConcurrentQueue<string>> _probeImports = new(StringComparer.OrdinalIgnoreCase);

        public HostSdkResolver(ProjectCollection projectCollection)
        {
            // A private collection with the same toolset sources: probe evaluations must not hit the host's loggers. Its own
            // logger records where MSBuild resolved the (missing) probe import, which yields the SDK directories without
            // evaluating the SDK's props.
            _projectCollection = new ProjectCollection(projectCollection.ToolsetLocations);
            _projectCollection.RegisterLogger(new ProbeLogger(_probeImports));
        }

        /// <summary>Returns a NUL-terminated UTF-8 string owned by this instance, or zero if unresolved.</summary>
        public IntPtr Resolve(string name, string version, string projectDirectory)
        {
            // SDK resolution depends on the nearest global.json (for both the .NET SDK and NuGet SDK resolvers).
            string key = $"{name}|{version}|{FindGlobalJson(projectDirectory)}";
            // Lazy: concurrent requests for the same SDK share one (expensive) probe evaluation.
            return _results.GetOrAdd(key, _ => new Lazy<IntPtr>(() => ToNative(ResolveUncached(name, version, projectDirectory)))).Value;
        }

        private string? FindGlobalJson(string directory)
        {
            if (string.IsNullOrEmpty(directory))
            {
                return null;
            }

            return _globalJsonByDirectory.GetOrAdd(directory, d =>
            {
                string candidate = Path.Combine(d, "global.json");
                return File.Exists(candidate) ? candidate : FindGlobalJson(Path.GetDirectoryName(d) ?? string.Empty);
            });
        }

        private string? ResolveUncached(string name, string version, string projectDirectory)
        {
            try
            {
                ProjectRootElement root = ProjectRootElement.Create(_projectCollection);
                root.FullPath = Path.Combine(projectDirectory, $"__native_graph_sdk_probe_{Guid.NewGuid():N}.proj");
                ProjectImportElement import = root.AddImport(ProbeImport);
                import.Sdk = name;
                if (!string.IsNullOrEmpty(version))
                {
                    import.Version = version;
                }

                var imports = new ConcurrentQueue<string>();
                _probeImports[root.FullPath] = imports;
                var project = new Project(root, globalProperties: null, toolsVersion: null, _projectCollection, ProjectLoadSettings.IgnoreMissingImports);
                try
                {
                    var directories = new List<string>();
                    foreach (string importPath in imports)
                    {
                        string? dir = Path.GetDirectoryName(importPath);
                        if (dir is not null && !directories.Contains(dir, StringComparer.OrdinalIgnoreCase))
                        {
                            directories.Add(dir);
                        }
                    }

                    return string.Join(";", directories);
                }
                finally
                {
                    _probeImports.TryRemove(root.FullPath, out _);
                    _projectCollection.UnloadProject(project);
                }
            }
            catch (Exception)
            {
                // Let the native resolvers try (and report a precise error if they can't resolve it either).
                return null;
            }
        }

        /// <summary>Records SDK-resolved paths of skipped probe imports, per probe project.</summary>
        private sealed class ProbeLogger(ConcurrentDictionary<string, ConcurrentQueue<string>> probeImports) : ILogger
        {
            public LoggerVerbosity Verbosity { get; set; } = LoggerVerbosity.Diagnostic;

            public string? Parameters { get; set; }

            public void Initialize(IEventSource eventSource) => eventSource.MessageRaised += (_, e) =>
            {
                if (e is ProjectImportedEventArgs { ImportIgnored: true, ImportedProjectFile: { } file } imported &&
                    string.Equals(imported.UnexpandedProject, ProbeImport, StringComparison.Ordinal) &&
                    imported.ProjectFile is { } probe &&
                    probeImports.TryGetValue(probe, out ConcurrentQueue<string>? imports))
                {
                    imports.Enqueue(file);
                }
            };

            public void Shutdown()
            {
            }
        }

        private static IntPtr ToNative(string? value)
        {
            if (value is null)
            {
                return IntPtr.Zero;
            }

            byte[] bytes = Encoding.UTF8.GetBytes(value + "\0");
            IntPtr p = Marshal.AllocHGlobal(bytes.Length);
            Marshal.Copy(bytes, 0, p, bytes.Length);
            return p;
        }

        public void Dispose()
        {
            _projectCollection.Dispose();
            foreach (Lazy<IntPtr> p in _results.Values)
            {
                if (p.IsValueCreated && p.Value != IntPtr.Zero)
                {
                    Marshal.FreeHGlobal(p.Value);
                }
            }

            _results.Clear();
        }
    }

#if NET
    private static unsafe class Interop
    {
        private const uint SupportedAbiVersion = 1;
        private static readonly object s_lock = new();
        private static bool s_initialized;
        private static string? s_failure;
        private static delegate* unmanaged[Cdecl]<byte*, delegate* unmanaged[Cdecl]<IntPtr, byte*, byte*, byte*, IntPtr>, IntPtr, byte*> s_build;
        private static delegate* unmanaged[Cdecl]<byte*, void> s_free;

        public static bool TryInitialize(out string? reason)
        {
            lock (s_lock)
            {
                if (!s_initialized)
                {
                    s_initialized = true;
                    s_failure = Load();
                }
            }

            reason = s_failure;
            return s_failure is null;
        }

        private static string? Load()
        {
            string fileName = OperatingSystem.IsWindows() ? "msbuild_static_graph.dll"
                : OperatingSystem.IsMacOS() ? "libmsbuild_static_graph.dylib"
                : "libmsbuild_static_graph.so";
            string path = Environment.GetEnvironmentVariable(LibraryPathEnvironmentVariable) is { Length: > 0 } overridePath
                ? overridePath
                : Path.Combine(AppContext.BaseDirectory, fileName);

            if (!NativeLibrary.TryLoad(path, out IntPtr handle))
            {
                return $"Native static graph library not found at '{path}'. Set {LibraryPathEnvironmentVariable} to its full path.";
            }

            var abiVersion = (delegate* unmanaged[Cdecl]<uint>)NativeLibrary.GetExport(handle, "msbuild_graph_abi_version");
            if (abiVersion() != SupportedAbiVersion)
            {
                return $"Native static graph library '{path}' has ABI version {abiVersion()}, expected {SupportedAbiVersion}.";
            }

            s_build = (delegate* unmanaged[Cdecl]<byte*, delegate* unmanaged[Cdecl]<IntPtr, byte*, byte*, byte*, IntPtr>, IntPtr, byte*>)NativeLibrary.GetExport(handle, "msbuild_graph_build_ex");
            s_free = (delegate* unmanaged[Cdecl]<byte*, void>)NativeLibrary.GetExport(handle, "msbuild_graph_free_string");
            return null;
        }

        public static string Build(byte[] requestUtf8, HostSdkResolver resolver)
        {
            GCHandle context = GCHandle.Alloc(resolver);
            try
            {
                byte* result;
                fixed (byte* request = requestUtf8)
                {
                    result = s_build(request, &ResolveSdk, GCHandle.ToIntPtr(context));
                }

                if (result is null)
                {
                    throw new InvalidOperationException("The native static graph library rejected the request.");
                }

                try
                {
                    return Marshal.PtrToStringUTF8((IntPtr)result) ?? string.Empty;
                }
                finally
                {
                    s_free(result);
                }
            }
            finally
            {
                context.Free();
            }
        }

#pragma warning disable CS3016 // Arrays as attribute arguments: internal interop callback, never part of the public surface.
        [UnmanagedCallersOnly(CallConvs = [typeof(CallConvCdecl)])]
#pragma warning restore CS3016
        private static IntPtr ResolveSdk(IntPtr context, byte* name, byte* version, byte* projectDirectory)
        {
            try
            {
                var resolver = (HostSdkResolver)GCHandle.FromIntPtr(context).Target!;
                return resolver.Resolve(
                    Marshal.PtrToStringUTF8((IntPtr)name) ?? string.Empty,
                    Marshal.PtrToStringUTF8((IntPtr)version) ?? string.Empty,
                    Marshal.PtrToStringUTF8((IntPtr)projectDirectory) ?? string.Empty);
            }
            catch
            {
                // Exceptions must not cross the native boundary.
                return IntPtr.Zero;
            }
        }
    }
#endif
}
