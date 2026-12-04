// Licensed to the .NET Foundation under one or more agreements.
// The .NET Foundation licenses this file to you under the MIT license.

using System;
using System.Collections.Generic;
using System.Collections.Immutable;
using System.IO;
using System.Linq;
using System.Text;
using Microsoft.Build.Evaluation;

namespace Microsoft.Build.Graph;

/// <summary>
/// Shadow validation for the native static graph prototype: compares a managed <see cref="ProjectGraph"/> with the
/// graph the native parser builds from the same inputs.
/// </summary>
/// <remarks>
/// Enabled with MSBUILDNATIVEGRAPHVALIDATION:
///   "log"    - append one JSON line per graph to the file in MSBUILDNATIVEGRAPHVALIDATIONLOG (or stderr).
///   "throw"  - also throw on any mismatch or native failure other than "Unsupported".
///   "strict" - also throw when the native parser reports "Unsupported".
/// </remarks>
internal static class NativeStaticGraphValidation
{
    internal const string ModeEnvironmentVariable = "MSBUILDNATIVEGRAPHVALIDATION";
    internal const string LogEnvironmentVariable = "MSBUILDNATIVEGRAPHVALIDATIONLOG";

    internal enum Mode
    {
        Off,
        Log,
        Throw,
        Strict,
    }

    internal static Mode CurrentMode => Environment.GetEnvironmentVariable(ModeEnvironmentVariable)?.Trim().ToLowerInvariant() switch
    {
        null or "" or "0" or "off" => Mode.Off,
        "log" => Mode.Log,
        "strict" => Mode.Strict,
        _ => Mode.Throw,
    };

    internal sealed record Result(bool Matched, bool Unsupported, IReadOnlyList<string> Differences, NativeStaticGraph? Native)
    {
        /// <summary>Wall-clock time of the native graph construction, including request creation and interop.</summary>
        public TimeSpan NativeWallTime { get; init; }

        public string Summary => Matched
            ? "native graph matches"
            : Unsupported ? $"native graph unsupported: {Differences[0]}" : $"native graph mismatch:{Environment.NewLine}  {string.Join(Environment.NewLine + "  ", Differences)}";
    }

    /// <summary>The native graph built ahead of the managed one, or the exception building it threw.</summary>
    internal sealed record NativeAttempt(NativeStaticGraph? Native, Exception? Error, TimeSpan WallTime);

    /// <summary>
    /// Builds the native graph for <paramref name="options"/>, or returns null when validation does not apply
    /// (disabled, solutions, library unavailable).
    /// </summary>
    internal static NativeAttempt? BuildNative(ProjectGraphOptions options)
    {
        if (CurrentMode == Mode.Off
            || options.EntryPoints.Any(e => IsSolution(e.ProjectFile))
            || !NativeStaticGraph.IsAvailable(out _))
        {
            return null;
        }

        var timer = System.Diagnostics.Stopwatch.StartNew();
        try
        {
            NativeStaticGraph native = NativeStaticGraph.Build(options.EntryPoints, options.ProjectCollection, entryTargets: null, options.Mode, options.DegreeOfParallelism);
            return new NativeAttempt(native, null, timer.Elapsed);
        }
        catch (Exception e) when (e is not OutOfMemoryException)
        {
            return new NativeAttempt(null, e, timer.Elapsed);
        }
    }

    /// <summary>
    /// Called from the <see cref="ProjectGraph"/> constructor with the result of <see cref="BuildNative"/>.
    /// <paramref name="managedException"/> is set if managed graph construction failed, in which case the native parser
    /// is expected to fail too.
    /// </summary>
    internal static Result Validate(ProjectGraph? managed, ProjectGraphOptions options, Exception? managedException, NativeAttempt attempt)
    {
        Mode mode = CurrentMode;

        // A custom ProjectInstance factory may legitimately change evaluation (global properties, load settings), so
        // graphs built with one are compared and reported, but never fail the build.
        if (options.ProjectInstanceFactoryFunc is not null)
        {
            mode = Mode.Log;
        }

        Result result;
        if (attempt.Native is null)
        {
            result = new Result(false, false, [$"native graph construction threw: {attempt.Error}"], null);
        }
        else
        {
            try
            {
                result = managed is null
                    ? CompareFailure(managedException!, attempt.Native)
                    : Compare(managed, managed.GetTargetLists(null), attempt.Native);
            }
            catch (Exception e) when (e is not OutOfMemoryException)
            {
                result = new Result(false, false, [$"native graph comparison threw: {e}"], attempt.Native);
            }
        }

        result = result with { NativeWallTime = attempt.WallTime };
        Report(options, result, managedException);

        if ((mode == Mode.Throw && !result.Matched && !result.Unsupported) || (mode == Mode.Strict && !result.Matched))
        {
            throw new InvalidOperationException(result.Summary, managedException);
        }

        return result;
    }

    private static bool IsSolution(string path) =>
        path.EndsWith(".sln", StringComparison.OrdinalIgnoreCase)
        || path.EndsWith(".slnx", StringComparison.OrdinalIgnoreCase)
        || path.EndsWith(".slnf", StringComparison.OrdinalIgnoreCase);

    private static Result CompareFailure(Exception managedException, NativeStaticGraph native)
    {
        if (native.Error is null)
        {
            return new Result(false, false, [$"managed graph construction failed ({managedException.GetType().Name}: {managedException.Message}) but the native graph succeeded"], native);
        }

        if (native.Error.IsUnsupported)
        {
            return new Result(false, true, [native.Error.ToString()], native);
        }

        string expectedKind = managedException is Exceptions.CircularDependencyException ? "CircularDependency" : "InvalidProject";
        return native.Error.Kind == expectedKind || expectedKind == "InvalidProject"
            ? new Result(true, false, [], native)
            : new Result(false, false, [$"managed failed with {managedException.GetType().Name}, native with {native.Error}"], native);
    }

    private static string Unescape(string s) => ProjectCollection.Unescape(s);

    private static string NodeKey(string path, IEnumerable<KeyValuePair<string, string>> globalProperties)
    {
        var sb = new StringBuilder(Path.GetFullPath(path).ToUpperInvariant());
        foreach (KeyValuePair<string, string> p in globalProperties.OrderBy(p => p.Key, StringComparer.OrdinalIgnoreCase))
        {
            sb.Append('|').Append(p.Key.ToUpperInvariant()).Append('=').Append(Unescape(p.Value));
        }

        return sb.ToString();
    }

    internal static Result Compare(ProjectGraph managed, IReadOnlyDictionary<ProjectGraphNode, ImmutableList<string>>? managedTargets, NativeStaticGraph native)
    {
        if (native.Error is not null)
        {
            return new Result(false, native.Error.IsUnsupported, [native.Error.ToString()], native);
        }

        var differences = new List<string>();

        var managedKeys = managed.ProjectNodes.ToDictionary(n => NodeKey(n.ProjectInstance.FullPath, n.ProjectInstance.GlobalProperties), StringComparer.Ordinal);
        string[] nativeKeys = native.Nodes.Select(n => NodeKey(n.ProjectPath, n.GlobalProperties)).ToArray();
        var nativeIndex = new Dictionary<string, int>(StringComparer.Ordinal);
        for (int i = 0; i < nativeKeys.Length; i++)
        {
            nativeIndex[nativeKeys[i]] = i;
        }

        foreach (string k in managedKeys.Keys.Where(k => !nativeIndex.ContainsKey(k)).OrderBy(k => k, StringComparer.Ordinal))
        {
            differences.Add($"node missing from native graph: {k}");
        }

        foreach (string k in nativeKeys.Where(k => !managedKeys.ContainsKey(k)).OrderBy(k => k, StringComparer.Ordinal))
        {
            differences.Add($"extra node in native graph: {k}");
        }

        if (differences.Count == 0)
        {
            var managedEdges = new HashSet<string>(StringComparer.Ordinal);
            foreach (ProjectGraphNode n in managed.ProjectNodes)
            {
                string from = NodeKey(n.ProjectInstance.FullPath, n.ProjectInstance.GlobalProperties);
                foreach (ProjectGraphNode r in n.ProjectReferences)
                {
                    managedEdges.Add($"{from} -> {NodeKey(r.ProjectInstance.FullPath, r.ProjectInstance.GlobalProperties)}");
                }
            }

            var nativeEdges = new HashSet<string>(native.Edges.Select(e => $"{nativeKeys[e.From]} -> {nativeKeys[e.To]}"), StringComparer.Ordinal);
            differences.AddRange(managedEdges.Except(nativeEdges).OrderBy(e => e, StringComparer.Ordinal).Select(e => $"edge missing from native graph: {e}"));
            differences.AddRange(nativeEdges.Except(managedEdges).OrderBy(e => e, StringComparer.Ordinal).Select(e => $"extra edge in native graph: {e}"));

            CompareSets("entry point", managed.EntryPointNodes, native.EntryPointNodes);
            CompareSets("root", managed.GraphRoots, native.RootNodes);

            foreach (KeyValuePair<string, ProjectGraphNode> m in managedKeys)
            {
                NativeStaticGraph.Node n = native.Nodes[nativeIndex[m.Key]];
                string managedType = ProjectInterpretation.GetProjectType(m.Value.ProjectInstance).ToString();
                if (!managedType.Equals(n.ProjectType, StringComparison.Ordinal))
                {
                    differences.Add($"project type differs for {m.Key}: managed {managedType}, native {n.ProjectType}");
                }

                if (!m.Value.ProjectInstance.DefaultTargets.SequenceEqual(n.DefaultTargets, StringComparer.OrdinalIgnoreCase))
                {
                    differences.Add($"default targets differ for {m.Key}: managed [{string.Join(";", m.Value.ProjectInstance.DefaultTargets)}], native [{string.Join(";", n.DefaultTargets)}]");
                }

                if (managedTargets is not null && n.Targets is not null)
                {
                    ImmutableList<string> mt = managedTargets[m.Value];
                    if (!mt.SequenceEqual(n.Targets, StringComparer.OrdinalIgnoreCase))
                    {
                        differences.Add($"target list differs for {m.Key}: managed [{string.Join(";", mt)}], native [{string.Join(";", n.Targets)}]");
                    }
                }
            }
        }

        return new Result(differences.Count == 0, false, differences, native);

        void CompareSets(string what, IReadOnlyCollection<ProjectGraphNode> managedNodes, IReadOnlyList<int> nativeNodes)
        {
            var m = new HashSet<string>(managedNodes.Select(n => NodeKey(n.ProjectInstance.FullPath, n.ProjectInstance.GlobalProperties)), StringComparer.Ordinal);
            var n = new HashSet<string>(nativeNodes.Select(i => nativeKeys[i]), StringComparer.Ordinal);
            if (!m.SetEquals(n))
            {
                differences.Add($"{what} nodes differ: managed [{string.Join(", ", m)}], native [{string.Join(", ", n)}]");
            }
        }
    }

    private static void Report(ProjectGraphOptions options, Result result, Exception? managedException)
    {
        var sb = new StringBuilder();
        sb.Append("{\"entryPoints\":[");
        sb.Append(string.Join(",", options.EntryPoints.Select(e => Quote(e.ProjectFile))));
        sb.Append("],\"matched\":").Append(result.Matched ? "true" : "false");
        sb.Append(",\"unsupported\":").Append(result.Unsupported ? "true" : "false");
        if (result.Native is not null)
        {
            sb.Append(",\"nativeMs\":").Append(result.Native.ElapsedMilliseconds.ToString("F1", System.Globalization.CultureInfo.InvariantCulture));
            sb.Append(",\"nodes\":").Append(result.Native.Nodes.Count);
            sb.Append(",\"approximations\":[").Append(string.Join(",", result.Native.Approximations.Select(Quote))).Append(']');
        }

        if (managedException is not null)
        {
            sb.Append(",\"managedError\":").Append(Quote(managedException.GetType().Name));
        }

        sb.Append(",\"differences\":[").Append(string.Join(",", result.Differences.Take(50).Select(Quote))).Append("]}");

        string? log = Environment.GetEnvironmentVariable(LogEnvironmentVariable);
        if (string.IsNullOrEmpty(log))
        {
            // Matches are reported by the build (see BuildManager); only surface problems here.
            if (!result.Matched)
            {
                Console.Error.WriteLine($"[native static graph] {result.Summary}");
            }

            return;
        }

        lock (typeof(NativeStaticGraphValidation))
        {
            File.AppendAllText(log, sb.ToString() + Environment.NewLine);
        }

        static string Quote(string s) => "\"" + System.Text.Json.JsonEncodedText.Encode(s).ToString() + "\"";
    }
}
