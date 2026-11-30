// Licensed to the .NET Foundation under one or more agreements.
// The .NET Foundation licenses this file to you under the MIT license.

using System.Collections.Generic;
using System.Linq;
using Microsoft.Build.UnitTests;
using Shouldly;
using Xunit;

namespace Microsoft.Build.Graph.UnitTests;

/// <summary>
/// Parity tests for the native (Rust) static graph prototype. They run only when the native library is available
/// (set MSBUILDNATIVEGRAPHPATH to artifacts/cargo/release/msbuild_static_graph.dll after `cargo build --release` in
/// src/StaticGraph.Native). Running the other graph test classes with MSBUILDNATIVEGRAPHVALIDATION=throw validates
/// every graph they build.
/// </summary>
public class NativeStaticGraph_Tests
{
    private readonly ITestOutputHelper _output;

    public NativeStaticGraph_Tests(ITestOutputHelper output) => _output = output;

    public static bool NativeLibraryAvailable => NativeStaticGraph.IsAvailable(out _);

    private const string Skip = "Native static graph library is not available.";

    [Fact(Skip = Skip, SkipUnless = nameof(NativeLibraryAvailable))]
    public void NativeGraphMatchesManagedGraph()
    {
        using TestEnvironment env = TestEnvironment.Create(_output);
        const string Multitargeting = """
            <PropertyGroup>
              <InnerBuildProperty>TF</InnerBuildProperty>
              <InnerBuildPropertyValues>TFs</InnerBuildPropertyValues>
              <TFs>a;b</TFs>
            </PropertyGroup>
            <ItemGroup>
              <ProjectReferenceTargets Include="Build" Targets="GetTargetPath;.default" />
            </ItemGroup>
            """;
        ProjectGraph managed = Helpers.CreateProjectGraph(
            env,
            dependencyEdges: new Dictionary<int, int[]> { { 1, [2, 3] }, { 2, [4] }, { 3, [4] } },
            extraContentPerProjectNumber: new Dictionary<int, string> { { 2, Multitargeting } },
            extraContentForAllNodes: "<PropertyGroup><AddTransitiveProjectReferencesInStaticGraph>true</AddTransitiveProjectReferencesInStaticGraph></PropertyGroup><Target Name='GetTargetPath' />");

        NativeStaticGraph native = NativeStaticGraph.Build(
            managed.EntryPointNodes.Select(n => new ProjectGraphEntryPoint(n.ProjectInstance.FullPath)),
            env.CreateProjectCollection().Collection,
            entryTargets: ["Build"]);

        NativeStaticGraphValidation.Result result = NativeStaticGraphValidation.Compare(managed, managed.GetTargetLists(["Build"]), native);
        result.Differences.ShouldBeEmpty();
        result.Matched.ShouldBeTrue();
        native.Nodes.Count.ShouldBe(managed.ProjectNodes.Count);
    }

    [Fact(Skip = Skip, SkipUnless = nameof(NativeLibraryAvailable))]
    public void UnsupportedConstructsAreReportedAsUnsupported()
    {
        using TestEnvironment env = TestEnvironment.Create(_output);
        TransientTestFile project = env.CreateFile("1.proj", """
            <Project>
              <PropertyGroup><X>$([System.Text.Encoding]::GetEncoding(1252))</X></PropertyGroup>
              <Target Name="Build" />
            </Project>
            """);

        NativeStaticGraph native = NativeStaticGraph.Build([new ProjectGraphEntryPoint(project.Path)], env.CreateProjectCollection().Collection);

        native.Error.ShouldNotBeNull();
        native.Error.IsUnsupported.ShouldBeTrue();
    }
}
