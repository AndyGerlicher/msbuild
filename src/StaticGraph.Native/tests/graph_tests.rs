//! End-to-end tests of the JSON API on small on-disk project graphs.

use std::path::Path;

use msbuild_static_graph::api::{self, EntryPointRequest, GraphRequest, GraphResponse};
use msbuild_static_graph::error::ErrorKind;

fn write(dir: &Path, name: &str, content: &str) -> String {
    let p = dir.join(name);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, content).unwrap();
    p.to_string_lossy().into_owned()
}

fn build(entry: &str, targets: Option<Vec<&str>>) -> GraphResponse {
    let req = GraphRequest {
        entry_points: vec![EntryPointRequest { project_path: entry.to_string(), global_properties: None }],
        entry_targets: targets.map(|t| t.into_iter().map(String::from).collect()),
        ..Default::default()
    };
    api::run(&req).unwrap()
}

fn node<'a>(r: &'a GraphResponse, file: &str, prop: Option<(&str, &str)>) -> &'a api::NodeOut {
    r.nodes
        .iter()
        .find(|n| {
            n.project_path.ends_with(file)
                && prop.is_none_or(|(k, v)| n.global_properties.get(k).map(|x| x.as_str()) == Some(v))
                && (prop.is_some() || n.global_properties.len() == 1)
        })
        .unwrap_or_else(|| panic!("node {file} {prop:?} not found"))
}

const MULTITARGETING: &str = r#"
  <PropertyGroup>
    <InnerBuildProperty>TF</InnerBuildProperty>
    <InnerBuildPropertyValues>TFs</InnerBuildPropertyValues>
    <TFs>a;b</TFs>
  </PropertyGroup>"#;

#[test]
fn multitargeting_and_transitive_references() {
    let d = tempfile::tempdir().unwrap();
    let p1 = write(
        d.path(),
        "1.proj",
        r#"<Project><PropertyGroup><AddTransitiveProjectReferencesInStaticGraph>true</AddTransitiveProjectReferencesInStaticGraph></PropertyGroup>
           <ItemGroup><ProjectReference Include="2.proj" /></ItemGroup><Target Name="Build" /></Project>"#,
    );
    write(
        d.path(),
        "2.proj",
        &format!(
            r#"<Project>{MULTITARGETING}<ItemGroup><ProjectReference Include="3.proj" /></ItemGroup><Target Name="Build" /></Project>"#
        ),
    );
    write(d.path(), "3.proj", r#"<Project><Target Name="Build" /></Project>"#);

    let r = build(&p1, None);
    assert!(r.error.is_none(), "{:?}", r.error);
    // 1, 2 outer, 2 inner a/b, 3 (referenced by each inner build with TF undefined).
    assert_eq!(r.nodes.len(), 5);
    let n1 = node(&r, "1.proj", None);
    let outer = node(&r, "2.proj", None);
    let inner_a = node(&r, "2.proj", Some(("TF", "a")));
    let n3 = node(&r, "3.proj", None);
    assert_eq!(format!("{:?}", outer.project_type), "OuterBuild");
    assert_eq!(format!("{:?}", inner_a.project_type), "InnerBuild");
    // Node 1 references the outer build, both inner builds (AddInnerBuildEdges) and 3 transitively.
    assert_eq!(n1.references.len(), 4);
    assert!(n1.references.contains(&n3.id));
    assert!(inner_a.references.contains(&n3.id));
}

#[test]
fn target_lists_follow_project_reference_targets_protocol() {
    let d = tempfile::tempdir().unwrap();
    let p1 = write(
        d.path(),
        "1.proj",
        r#"<Project DefaultTargets="Build">
             <ItemGroup>
               <ProjectReference Include="2.proj" />
               <ProjectReferenceTargets Include="Build" Targets="GetTargetPath;.default" />
               <ProjectReferenceTargets Include="Build" Targets="Optional" SkipNonexistentTargets="true" />
             </ItemGroup>
             <Target Name="Build" />
           </Project>"#,
    );
    write(d.path(), "2.proj", r#"<Project DefaultTargets="Compile"><Target Name="Compile" /><Target Name="GetTargetPath" /></Project>"#);

    let r = build(&p1, Some(vec!["Build"]));
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(node(&r, "1.proj", None).targets.as_deref(), Some(&["Build".to_string()][..]));
    // ".default" expands to 2.proj's default targets; the skippable "Optional" target doesn't exist there.
    assert_eq!(node(&r, "2.proj", None).targets.as_deref(), Some(&["GetTargetPath".to_string(), "Compile".to_string()][..]));
}

#[test]
fn circular_dependencies_are_reported() {
    let d = tempfile::tempdir().unwrap();
    let p1 = write(
        d.path(),
        "1.proj",
        r#"<Project><ItemGroup><ProjectReference Include="2.proj" /></ItemGroup><Target Name="Build" /></Project>"#,
    );
    write(d.path(), "2.proj", r#"<Project><ItemGroup><ProjectReference Include="1.proj" /></ItemGroup><Target Name="Build" /></Project>"#);

    let req = GraphRequest { entry_points: vec![EntryPointRequest { project_path: p1, global_properties: None }], ..Default::default() };
    let e = api::run(&req).err().expect("cycle should fail");
    assert_eq!(e.kind, ErrorKind::CircularDependency);
    assert!(e.message.contains("MSB4251"));
}

#[test]
fn items_are_evaluated_with_imports_conditions_and_operations() {
    let d = tempfile::tempdir().unwrap();
    write(d.path(), "refs/a.proj", r#"<Project><Target Name="Build" /></Project>"#);
    write(d.path(), "refs/b.proj", r#"<Project><Target Name="Build" /></Project>"#);
    write(d.path(), "refs/c.proj", r#"<Project><Target Name="Build" /></Project>"#);
    write(
        d.path(),
        "imports/x.props",
        r#"<Project><PropertyGroup><RefDir>$(MSBuildThisFileDirectory)..\refs\</RefDir></PropertyGroup></Project>"#,
    );
    let p = write(
        d.path(),
        "main.proj",
        r#"<Project>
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
           </Project>"#,
    );

    let r = build(&p, None);
    assert!(r.error.is_none(), "{:?}", r.error);
    assert_eq!(r.nodes.len(), 2);
    let a = node(&r, "a.proj", Some(("Configuration", "Release")));
    assert_eq!(a.global_properties.len(), 2);
}

#[test]
fn unsupported_constructs_are_reported_as_unsupported() {
    let d = tempfile::tempdir().unwrap();
    let p = write(
        d.path(),
        "1.proj",
        r#"<Project><PropertyGroup><X>$([System.Text.Encoding]::GetEncoding(1252))</X></PropertyGroup><Target Name="Build" /></Project>"#,
    );
    let req = GraphRequest { entry_points: vec![EntryPointRequest { project_path: p, global_properties: None }], ..Default::default() };
    assert_eq!(api::run(&req).err().unwrap().kind, ErrorKind::Unsupported);
}

#[test]
fn sessions_answer_queries_on_retained_evaluations() {
    use msbuild_static_graph::session::Session;

    let d = tempfile::tempdir().unwrap();
    write(d.path(), "src/a.cs", "");
    write(d.path(), "src/b.cs", "");
    let p = write(
        d.path(),
        "1.proj",
        r#"<Project DefaultTargets="Build" InitialTargets="Init">
             <PropertyGroup><OutDir>bin\</OutDir></PropertyGroup>
             <ItemDefinitionGroup><Compile><Kind>source</Kind></Compile></ItemDefinitionGroup>
             <ItemGroup><Compile Include="src\*.cs" /></ItemGroup>
             <Target Name="Init" />
             <Target Name="Build" DependsOnTargets="Init">
               <Copy SourceFiles="@(Compile)" DestinationFolder="$(OutDir)" Condition="'$(OutDir)' != ''" ContinueOnError="true" />
             </Target>
           </Project>"#,
    );
    let request = serde_json::json!({ "entryPoints": [{ "projectPath": p }] }).to_string();
    let (session, response) = Session::create(&request, None);
    let session = session.unwrap_or_else(|| panic!("{response}"));

    let project: serde_json::Value = serde_json::from_str(&session.query(r#"{"op":"project","node":0}"#)).unwrap();
    assert_eq!(project["properties"]["OutDir"], "bin\\");
    assert_eq!(project["initialTargets"][0], "Init");
    let build = project["targets"].as_array().unwrap().iter().find(|t| t["name"] == "Build").unwrap();
    assert_eq!(build["dependsOnTargets"], "Init");
    assert_eq!(build["tasks"][0]["name"], "Copy");
    assert_eq!(build["tasks"][0]["parameters"]["DestinationFolder"], "$(OutDir)");
    assert!(build["tasks"][0]["parameters"].get("ContinueOnError").is_none());

    // Compile isn't needed for the graph; it is evaluated lazily on first query.
    let items: serde_json::Value = serde_json::from_str(&session.query(r#"{"op":"items","node":0,"itemType":"Compile"}"#)).unwrap();
    let items = items["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["metadata"]["Kind"], "source");

    let expanded: serde_json::Value =
        serde_json::from_str(&session.query(r#"{"op":"expand","node":0,"value":"$(OutDir)@(Compile->'%(Filename)')"}"#)).unwrap();
    assert_eq!(expanded["value"], "bin\\a;b", "{expanded}");
    let cond: serde_json::Value =
        serde_json::from_str(&session.query(r#"{"op":"condition","node":0,"value":"'@(Compile)' != '' and '$(OutDir)' == 'bin\\'"}"#))
            .unwrap();
    assert_eq!(cond["value"], true);
}

#[test]
fn item_operations_match_msbuild_edge_cases() {
    use msbuild_static_graph::session::Session;

    let d = tempfile::tempdir().unwrap();
    write(d.path(), "a.cs", "");
    write(d.path(), "b.cs", "");
    let p = write(
        d.path(),
        "1.proj",
        r#"<Project>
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
           </Project>"#,
    );
    let request = serde_json::json!({ "entryPoints": [{ "projectPath": p }] }).to_string();
    let (session, response) = Session::create(&request, None);
    let session = session.unwrap_or_else(|| panic!("{response}"));
    let items = |t: &str| -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(&session.query(&format!(r#"{{"op":"items","node":0,"itemType":"{t}"}}"#))).unwrap();
        v["items"].as_array().unwrap_or_else(|| panic!("{v}")).iter().map(|i| i["include"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(items("Kept"), ["k1", "k2"]);
    assert_eq!(items("Literal"), ["x$(Unclosed"]);
    assert_eq!(items("Found"), ["all"]);
    assert_eq!(items("Remaining"), ["a.cs", "b.cs"]);
    assert_eq!(items("Compile"), ["b.cs"]);
}
