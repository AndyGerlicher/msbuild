using Xunit;

namespace StaticGraph.Tests;

/// <summary>Unit tests of the evaluator building blocks (ported from the Rust crate's module tests).</summary>
public sealed class UnitTests
{
    [Fact]
    public void EscapingRoundTrips()
    {
        Assert.Equal("a%3bb%24%28c%29", Escaping.Escape("a;b$(c)"));
        Assert.Equal("a;b$(c)", Escaping.Unescape("a%3bb%24%28c%29"));
        Assert.Equal("100%", Escaping.Unescape("100%"));
        Assert.Equal("%zz;", Escaping.Unescape("%zz%3B"));
        Assert.Equal("x%2", Escaping.Unescape("x%2"));
    }

    [Fact]
    public void FullPathCollapses()
    {
        Assert.SkipUnless(OperatingSystem.IsWindows(), "Windows paths");
        Assert.Equal(@"C:\a\c\d.proj", Paths.FullPath(@"C:\a\b", @"..\c\.\d.proj"));
        Assert.Equal(@"C:\a\x\y\", Paths.FullPath(@"C:\a", "x/y/"));
        Assert.Equal(@"D:\z", Paths.FullPath(@"C:\a", @"D:\z"));
        Assert.Equal(@"C:\z", Paths.FullPath(@"C:\a", @"\z"));
        Assert.Equal(@"C:\", Paths.Normalize(@"C:\"));
        Assert.Equal(@"C:\a\", Paths.Normalize(@"C:\a\\"));
        Assert.Equal(@"\\srv\share\b", Paths.Normalize(@"\\srv\share\a\..\b"));
        Assert.Equal(@"..\c\d.txt", Paths.MakeRelative(@"C:\a\b\", @"C:\a\c\d.txt"));
    }

    [Fact]
    public void GlobSegments()
    {
        Assert.True(Glob.SegmentMatches("*.csproj", "A.CSPROJ"));
        Assert.True(Glob.SegmentMatches("a?c", "abc"));
        Assert.False(Glob.SegmentMatches("*.cs", "a.csproj"));
    }

    [Fact]
    public void XmlValues()
    {
        ProjectFile p = Xml.ParseString("p.proj", """
            <Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003"><PropertyGroup><A>x<!-- c -->y&amp;<![CDATA[<z>]]></A><B><X a="1"/></B></PropertyGroup>
            <ItemGroup><I Include="a&#59;b
            c"><M>v</M></I></ItemGroup></Project>
            """);
        Element pg = p.Root.Children[0];
        Assert.Equal("xy&<z>", pg.Children[0].Value);
        Assert.Equal("""<X a="1"/>""", pg.Children[1].Value);
        Element item = p.Root.Children[1].Children[0];
        Assert.Equal("a;b c", item.Attr("Include"));
        Assert.Equal("v", item.Children[0].Value);
        Assert.Throws<EvalException>(() => Xml.ParseString("p.proj", "<Project><A></B></Project>"));
    }

    private static bool Eval(string cond)
    {
        var props = new PropTable(4);
        props.Set("A", "Debug", PropKind.Normal);
        props.Set("N", "10", PropKind.Normal);
        props.Set("T", "true", PropKind.Normal);
        var e = new Expander(props, new FileCtx(@"c:\x\p.proj"), @"c:\x", null, new FnEnv());
        return Condition.Evaluate(e, @"c:\x", cond);
    }

    [Fact]
    public void Conditions()
    {
        Assert.True(Eval("'$(A)' == 'debug'"));
        Assert.True(Eval("'$(A)' != 'Release' and ('$(N)' > '9' or false)"));
        Assert.True(Eval("$(T)"));
        Assert.False(Eval("!$(T)"));
        Assert.True(Eval("'$(N)' == '10.0'"));
        Assert.True(Eval("'$(Undefined)' == ''"));
        Assert.True(Eval("'1.2.3' < '1.10.0'"));
        Assert.True(Eval(@"HasTrailingSlash('a\')"));
        Assert.True(Eval("'$([MSBuild]::Add($(N), 5))' == '15'"));
        Assert.True(Eval("$([System.String]::IsNullOrEmpty('$(Undefined)'))"));
        Assert.True(Eval("'$(A.ToLower())' == 'debug' And '$(A.Length)' == '5'"));
        Assert.Throws<EvalException>(() => Eval("'a' == "));
    }

    [Fact]
    public void Functions()
    {
        // hash1 = hash2 = (5381 << 16) + 5381 for the empty string.
        int seed = (5381 << 16) + 5381;
        Assert.Equal(unchecked(seed + (seed * 1566083941)), StaticGraph.Functions.StableStringHash(string.Empty));
        Assert.Equal([1L, 2, 3, 0], StaticGraph.Functions.ParseSimpleVersion("v1.2.3-preview")!);
        Assert.Null(StaticGraph.Functions.ParseSimpleVersion("abc"));
    }

    [Fact]
    public void Frameworks()
    {
        Framework f = Framework.Parse("net8.0-windows10.0.19041.0")!;
        Assert.Equal(".NETCoreApp", f.Identifier);
        Assert.Equal("8.0", Framework.FormatVersion(f.Version, 2));
        Assert.Equal("Windows", f.Platform);
        Assert.Equal("10.0.19041", Framework.FormatVersion(f.PlatformVersion, 2));
        f = Framework.Parse("net472")!;
        Assert.Equal((".NETFramework", "4.7.2"), (f.Identifier, Framework.FormatVersion(f.Version, 2)));
        Assert.Equal(".NETStandard", Framework.Parse("netstandard2.0")!.Identifier);
        Assert.True(Framework.IsCompatible(Framework.Parse("net8.0")!, Framework.Parse("netstandard2.0")!));
        Assert.False(Framework.IsCompatible(Framework.Parse("net6.0")!, Framework.Parse("net8.0")!));
    }

    [Fact]
    public void PropertyPairsAndPlatformNegotiation()
    {
        Assert.Equal([new("A", "1"), new("B", "x;C")], GraphBuilder.SplitPropertyPairs("Properties", "A=1;B= x ;C"));
        Assert.Throws<EvalException>(() => GraphBuilder.SplitPropertyPairs("Properties", "NoEquals"));
        Assert.Equal("%24%28x%29", GraphBuilder.SplitPropertyPairs("P", ";;A=$(x)")[0].Value);

        Assert.Equal("AnyCPU", GraphBuilder.GetNearestPlatform("", "", "x64;AnyCPU", "", "", "x86"));
        Assert.Equal("x86", GraphBuilder.GetNearestPlatform("", "", "x64;x86", "", "", "x86"));
        Assert.Equal("x64", GraphBuilder.GetNearestPlatform("", "", "x64", "", "x86=x64", "x86"));
        Assert.Equal("", GraphBuilder.GetNearestPlatform("", "x86", "x86", "", "", "x86"));
    }
}
