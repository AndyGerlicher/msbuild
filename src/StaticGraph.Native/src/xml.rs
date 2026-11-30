//! Owned, immutable MSBuild XML tree. Parsed once per file per graph construction and shared across evaluations
//! (the analogue of MSBuild's ProjectRootElementCache).

use std::sync::Arc;

use crate::error::{EvalError, Result};
use crate::paths;

#[derive(Debug)]
pub struct Element {
    pub name: Box<str>,
    pub attrs: Vec<(Box<str>, Box<str>)>,
    pub children: Vec<Arc<Element>>,
    /// Inner contents for property/metadata elements: text when there are no child elements, otherwise inner XML.
    pub value: String,
    pub line: u32,
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| &**n == name)
            .map(|(_, v)| &**v)
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attrs.iter().any(|(n, _)| &**n == name)
    }

    /// Condition attribute, or "" when absent.
    pub fn condition(&self) -> &str {
        self.attr("Condition").unwrap_or("")
    }
}

#[derive(Debug)]
pub struct ProjectFile {
    pub path: String,
    pub dir: String,
    pub root: Arc<Element>,
}

fn decode(bytes: Vec<u8>, path: &str) -> Result<String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(bytes[3..].to_vec())
            .map_err(|e| EvalError::invalid(format!("Invalid UTF-8: {e}")).in_file(path));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let le = bytes[0] == 0xFF;
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return String::from_utf16(&units)
            .map_err(|e| EvalError::invalid(format!("Invalid UTF-16: {e}")).in_file(path));
    }
    match String::from_utf8(bytes) {
        Ok(s) => Ok(s),
        // MSBuild would honor the XML declaration's encoding; latin-1 is the common non-UTF-8 case.
        Err(e) => Ok(e.into_bytes().iter().map(|&b| b as char).collect()),
    }
}

pub fn parse_file(path: &str) -> Result<ProjectFile> {
    let bytes = std::fs::read(path).map_err(|e| {
        EvalError::invalid(format!("Could not read project file: {e}")).in_file(path)
    })?;
    let text = decode(bytes, path)?;
    parse_str(path, &text)
}

pub fn parse_str(path: &str, text: &str) -> Result<ProjectFile> {
    let opts = roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = roxmltree::Document::parse_with_options(text, opts).map_err(|e| {
        EvalError::invalid(format!("Project file is not valid XML: {e}")).in_file(path)
    })?;
    let root_node = doc.root_element();
    if root_node.tag_name().name() != "Project" {
        return Err(EvalError::invalid(format!(
            "The root element of a project file must be <Project>, found <{}>",
            root_node.tag_name().name()
        ))
        .in_file(path));
    }
    let root = Arc::new(convert(&doc, text, root_node, false));
    let dir = paths::directory_name(path).unwrap_or("").to_string();
    Ok(ProjectFile {
        path: path.to_string(),
        dir,
        root,
    })
}

fn convert(
    doc: &roxmltree::Document,
    text: &str,
    node: roxmltree::Node,
    want_value: bool,
) -> Element {
    let name: Box<str> = node.tag_name().name().into();
    let attrs = node
        .attributes()
        .filter(|a| a.namespace().is_none() || a.namespace() == Some(""))
        .filter(|a| a.name() != "xmlns")
        .map(|a| (Box::<str>::from(a.name()), Box::<str>::from(a.value())))
        .collect();
    let line = doc.text_pos_at(node.range().start).row;

    let has_element_children = node.children().any(|c| c.is_element());

    // Values only matter for property elements (children of PropertyGroup) and metadata elements (grandchildren
    // of ItemGroup/ItemDefinitionGroup); avoid building strings for everything else.
    let value = if want_value {
        if has_element_children {
            inner_xml(text, node)
        } else {
            let mut s = String::new();
            for c in node.children() {
                if c.is_text() {
                    s.push_str(c.text().unwrap_or(""));
                }
            }
            s
        }
    } else {
        String::new()
    };

    let is_group = matches!(&*name, "PropertyGroup");
    let is_item_group = matches!(&*name, "ItemGroup" | "ItemDefinitionGroup");
    let children = node
        .children()
        .filter(|c| c.is_element())
        .map(|c| {
            let child_wants_value = is_group || (!is_item_group && want_value_for_metadata(node));
            Arc::new(convert(doc, text, c, child_wants_value))
        })
        .collect();

    Element {
        name,
        attrs,
        children,
        value,
        line,
    }
}

/// True if `node` is an item element (a child of ItemGroup/ItemDefinitionGroup), so its children are metadata.
fn want_value_for_metadata(node: roxmltree::Node) -> bool {
    node.parent_element()
        .map(|p| matches!(p.tag_name().name(), "ItemGroup" | "ItemDefinitionGroup"))
        .unwrap_or(false)
}

fn inner_xml(text: &str, node: roxmltree::Node) -> String {
    let mut first = None;
    let mut last = None;
    for c in node.children() {
        let r = c.range();
        if first.is_none() {
            first = Some(r.start);
        }
        last = Some(r.end);
    }
    match (first, last) {
        (Some(s), Some(e)) if s <= e && e <= text.len() => text[s..e].to_string(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_values() {
        let p = parse_str(
            "p.proj",
            r#"<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003"><PropertyGroup><A>x<!-- c -->y</A><B><X a="1"/></B></PropertyGroup>
            <ItemGroup><I Include="a"><M>v</M></I></ItemGroup></Project>"#,
        )
        .unwrap();
        let pg = &p.root.children[0];
        assert_eq!(pg.children[0].value, "xy");
        assert_eq!(pg.children[1].value, r#"<X a="1"/>"#);
        assert_eq!(p.root.children[1].children[0].children[0].value, "v");
    }
}
