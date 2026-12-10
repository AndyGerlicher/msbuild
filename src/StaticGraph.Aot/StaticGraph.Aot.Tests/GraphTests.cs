using Xunit;

namespace StaticGraph.Tests;

/// <summary>End-to-end tests of the request/response API on small on-disk project graphs (ported from the Rust crate).</summary>
public sealed class GraphTests : IDisposable
{
    private readonly string _dir = Directory.CreateTempSubdirectory("sgaot").FullName;

    public void Dispose() => Directory.Delete(_dir, recursive: true);

    private string Write(string name, string content)
    {
        string p = Path.Combine(_dir, name);
        Directory.CreateDirectory(Path.GetDirectoryName(p)!);
        File.WriteAllText(p, content);
        return p;
    }

    private static GraphResponse Build(string entry, List<string>? targets = null, List<string>? itemTypes = null)
    {
        var req = new GraphRequest { EntryPoints = [new EntryPointRequest { ProjectPath = entry }], EntryTargets = targets };
        if (itemTypes is not null)
        {
            req.ItemTypesToReturn = itemTypes;
        }

        return Api.Run(req);
    }

    private static NodeOut Node(GraphResponse r, string file, (string Key, string Value)? prop = null) =>
        r.Nodes.Single(n => n.ProjectPath.EndsWith(file, StringComparison.Ordinal)
            && (prop is null ? n.GlobalProperties.Count == 1 : n.GlobalProperties.GetValueOrDefault(prop.Value.Key) == prop.Value.Value));

    private const string Multitargeting = """
        <PropertyGroup>
          <InnerBuildProperty>TF</InnerBuildProperty>
          <InnerBuildPropertyValues>TFs</InnerBuildPropertyValues>
          <TFs>a;b</TFs>
        </PropertyGroup>
        """;

    [Fact]
    public void MultitargetingAndTransitiveReferences()
    {
        string p1 = Write("1.proj", """
            <Project><PropertyGroup><AddTransitiveProjectReferencesInStaticGraph>true</AddTransitiveProjectReferencesInStaticGraph></PropertyGroup>
            <ItemGroup><ProjectReference Include="2.proj" /></ItemGroup><Target Name="Build" /></Project>
            """);
        Write("2.proj", $"""<Project>{Multitargeting}<ItemGroup><ProjectReference Include="3.proj" /></ItemGroup><Target Name="Build" /></Project>""");
        Write("3.proj", """<Project><Target Name="Build" /></Project>""");

        GraphResponse r = Build(p1);
        Assert.Null(r.Error);

        // 1, 2 outer, 2 inner a/b, 3 (referenced by each inner build with TF undefined).
        Assert.Equal(5, r.Nodes.Count);
        NodeOut n1 = Node(r, "1.proj");
        NodeOut outer = Node(r, "2.proj");
        NodeOut innerA = Node(r, "2.proj", ("TF", "a"));
        NodeOut n3 = Node(r, "3.proj");
        Assert.Equal(ProjectType.OuterBuild, outer.ProjectType);
        Assert.Equal(ProjectType.InnerBuild, innerA.ProjectType);

        // Node 1 references the outer build, both inner builds (AddInnerBuildEdges) and 3 transitively.
        Assert.Equal(4, n1.References.Count);
        Assert.Contains(n3.Id, n1.References);
        Assert.Contains(n3.Id, innerA.References);
    }

    [Fact]
    public void TargetListsFollowProjectReferenceTargetsProtocol()
    {
        string p1 = Write("1.proj", """
            <Project DefaultTargets="Build">
              <ItemGroup>
                <ProjectReference Include="2.proj" />
                <ProjectReferenceTargets Include="Build" Targets="GetTargetPath;.default" />
                <ProjectReferenceTargets Include="Build" Targets="Optional" SkipNonexistentTargets="true" />
              </ItemGroup>
              <Target Name="Build" />
            </Project>
            """);
        Write("2.proj", """<Project DefaultTargets="Compile"><Target Name="Compile" /><Target Name="GetTargetPath" /></Project>""");

        GraphResponse r = Build(p1, ["Build"]);
        Assert.Null(r.Error);
        Assert.Equal(["Build"], Node(r, "1.proj").Targets!);

        // ".default" expands to 2.proj's default targets; the skippable "Optional" target doesn't exist there.
        Assert.Equal(["GetTargetPath", "Compile"], Node(r, "2.proj").Targets!);
    }

    [Fact]
    public void CircularDependenciesAreReported()
    {
        string p1 = Write("1.proj", """<Project><ItemGroup><ProjectReference Include="2.proj" /></ItemGroup><Target Name="Build" /></Project>""");
        Write("2.proj", """<Project><ItemGroup><ProjectReference Include="1.proj" /></ItemGroup><Target Name="Build" /></Project>""");

        EvalException e = Assert.IsType<EvalException>(Build(p1).Error);
        Assert.Equal(ErrorKind.CircularDependency, e.Kind);
        Assert.Contains("MSB4251", e.Message, StringComparison.Ordinal);
    }

    [Fact]
    public void ItemsAreEvaluatedWithImportsConditionsAndOperations()
    {
        Write(@"refs\a.proj", """<Project><Target Name="Build" /></Project>""");
        Write(@"refs\b.proj", """<Project><Target Name="Build" /></Project>""");
        Write(@"refs\c.proj", """<Project><Target Name="Build" /></Project>""");
        Write(@"imports\x.props", """<Project><PropertyGroup><RefDir>$(MSBuildThisFileDirectory)..\refs\</RefDir></PropertyGroup></Project>""");
        string p = Write("main.proj", """
            <Project>
              <Import Project="imports\*.props" />
              <PropertyGroup Condition="Exists('$(RefDir)a.proj') and '$(RefDir.EndsWith(`\`))' == 'true'">
                <UseRefs>true</UseRefs>
              </PropertyGroup>
              <ItemGroup Condition="'$(UseRefs)' == 'true'">
                <ProjectReference Include="$(RefDir)*.proj" Exclude="$(RefDir)c.proj" />
                <ProjectReference Remove="$(RefDir)b.proj" />
                <ProjectReference Update="@(ProjectReference)" SetConfiguration="Configuration=$([System.String]::Copy('Release'))" />
              </ItemGroup>
              <Target Name="Build" />
            </Project>
            """);

        GraphResponse r = Build(p);
        Assert.Null(r.Error);
        Assert.Equal(2, r.Nodes.Count);
        Assert.Equal(2, Node(r, "a.proj", ("Configuration", "Release")).GlobalProperties.Count);
    }

    [Fact]
    public void UnsupportedConstructsAreReportedAsUnsupported()
    {
        string p = Write("1.proj", """<Project><PropertyGroup><X>$([System.Text.Encoding]::GetEncoding(1252))</X></PropertyGroup><Target Name="Build" /></Project>""");
        Assert.Equal(ErrorKind.Unsupported, Build(p).Error?.Kind);
    }

    [Fact]
    public void ItemDefinitionsGlobsAndTransforms()
    {
        Write(@"src\a.cs", string.Empty);
        Write(@"src\b.cs", string.Empty);
        string p = Write("1.proj", """
            <Project>
              <ItemDefinitionGroup><Compile><Kind>source</Kind></Compile></ItemDefinitionGroup>
              <ItemGroup>
                <Compile Include="src\*.cs" />
                <Names Include="@(Compile->'%(Filename)')" Upper="$([System.String]::Copy('%(Filename)').ToUpperInvariant())" />
              </ItemGroup>
            </Project>
            """);

        NodeOut n = Assert.Single(Build(p, itemTypes: ["Compile", "Names"]).Nodes);
        Assert.Equal([@"src\a.cs", @"src\b.cs"], n.Items["Compile"].Select(i => i.Include));
        Assert.Equal("source", n.Items["Compile"][0].Metadata["Kind"]);
        Assert.Equal(["a", "b"], n.Items["Names"].Select(i => i.Include));
        Assert.Equal("A", n.Items["Names"][0].Metadata["Upper"]);
    }

    [Fact]
    public void ItemOperationsMatchMsBuildEdgeCases()
    {
        Write("a.cs", string.Empty);
        Write("b.cs", string.Empty);
        string p = Write("1.proj", """
            <Project>
              <ItemGroup>
                <PackageReference Include="P1" />
                <Compile Include="*.cs" />
                <!-- Quotes inside an item list inside a quoted string. -->
                <Kept Include="k1" Condition="'@(PackageReference->WithMetadataValue('Identity', 'Missing'))' == ''" />
                <!-- %() inside a transform is not a bare metadata reference. -->
                <Kept Include="k2" Condition="'@(Compile->'%(Filename)')' != ''" />
                <!-- A malformed "$(" stays literal. -->
                <Literal Include="x$(Unclosed" />
                <!-- Exists() over a file list: true only if all exist. -->
                <Found Include="all" Condition="Exists('@(Compile)')" />
                <Found Include="some" Condition="Exists('a.cs;missing.cs')" />
                <Found Include="none" Condition="Exists('')" />
                <!-- Literal Remove specs from a large item list. -->
                <Compile Remove="@(Compile)" Condition="'@(Compile->Count())' == '3'" />
                <Remaining Include="@(Compile)" />
                <Compile Remove="a.cs" />
              </ItemGroup>
            </Project>
            """);

        NodeOut n = Assert.Single(Build(p, itemTypes: ["Kept", "Literal", "Found", "Remaining", "Compile"]).Nodes);
        IEnumerable<string> Items(string t) => n.Items[t].Select(i => i.Include);
        Assert.Equal(["k1", "k2"], Items("Kept"));
        Assert.Equal(["x$(Unclosed"], Items("Literal"));
        Assert.Equal(["all"], Items("Found"));
        Assert.Equal(["a.cs", "b.cs"], Items("Remaining"));
        Assert.Equal(["b.cs"], Items("Compile"));
    }
}
