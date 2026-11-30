//! Evaluated items and metadata lookup (direct metadata -> item definition defaults -> well-known metadata).

use std::borrow::Cow;
use std::sync::Arc;

use crate::ci::eq_ignore_case;
use crate::escape::{escape, unescape};
use crate::paths;

pub type MetadataList = Vec<(Box<str>, String)>;

#[derive(Debug, Clone)]
pub struct Item {
    /// Escaped evaluated include.
    pub include: String,
    /// Direct metadata (escaped values), later entries win.
    pub metadata: MetadataList,
    /// Item definition metadata for this item type (escaped values).
    pub defaults: Option<Arc<MetadataList>>,
    pub defining_file: Arc<str>,
    pub project_dir: Arc<str>,
    pub recursive_dir: Option<String>,
    /// Lazily computed (full path, path key); `include` and `project_dir` never change after construction.
    path_cache: std::sync::OnceLock<Arc<(String, String)>>,
}

const WELL_KNOWN: &[&str] = &[
    "FullPath",
    "RootDir",
    "Filename",
    "Extension",
    "RelativeDir",
    "Directory",
    "RecursiveDir",
    "Identity",
    "ModifiedTime",
    "CreatedTime",
    "AccessedTime",
    "DefiningProjectFullPath",
    "DefiningProjectDirectory",
    "DefiningProjectName",
    "DefiningProjectExtension",
];

pub fn is_well_known(name: &str) -> bool {
    WELL_KNOWN.iter().any(|w| eq_ignore_case(w, name))
}

impl Item {
    pub fn new(include: String, defining_file: Arc<str>, project_dir: Arc<str>, defaults: Option<Arc<MetadataList>>) -> Self {
        Item { include, metadata: Vec::new(), defaults, defining_file, project_dir, recursive_dir: None, path_cache: Default::default() }
    }

    pub fn set_metadata(&mut self, name: &str, value: String) {
        if let Some(e) = self.metadata.iter_mut().find(|(n, _)| eq_ignore_case(n, name)) {
            e.1 = value;
        } else {
            self.metadata.push((name.into(), value));
        }
    }

    pub fn cleared(&self) -> Item {
        Item { metadata: Vec::new(), defaults: None, ..self.clone() }
    }

    /// Custom metadata defined directly or via item definitions.
    pub fn get_custom(&self, name: &str) -> Option<&str> {
        if let Some((_, v)) = self.metadata.iter().rev().find(|(n, _)| eq_ignore_case(n, name)) {
            return Some(v);
        }
        if let Some(d) = &self.defaults {
            if let Some((_, v)) = d.iter().rev().find(|(n, _)| eq_ignore_case(n, name)) {
                return Some(v);
            }
        }
        None
    }

    /// True if metadata is defined (directly or through item definitions), mirroring `HasMetadata`.
    pub fn has_metadata(&self, name: &str) -> bool {
        self.get_custom(name).is_some()
    }

    /// Escaped metadata value (None if undefined).
    pub fn get_metadata(&self, name: &str) -> Option<Cow<'_, str>> {
        if let Some(v) = self.get_custom(name) {
            return Some(Cow::Borrowed(v));
        }
        self.well_known(name).map(Cow::Owned)
    }

    /// Unescaped metadata value, "" if undefined (like `GetMetadataValue`).
    pub fn metadata_value(&self, name: &str) -> String {
        self.get_metadata(name).map(|v| unescape(&v).into_owned()).unwrap_or_default()
    }

    pub fn evaluated_include(&self) -> String {
        unescape(&self.include).into_owned()
    }

    pub fn full_path(&self) -> String {
        self.full_path_and_key().0.clone()
    }

    /// Full path and its comparison key (lowercase, normalized), computed once per item.
    pub fn full_path_and_key(&self) -> &(String, String) {
        self.path_cache.get_or_init(|| {
            let full = paths::full_path(&self.project_dir, &paths::fix_separators(&unescape(&self.include)));
            let key = paths::path_key(&full);
            Arc::new((full, key))
        })
    }

    fn well_known(&self, name: &str) -> Option<String> {
        let lname = name.to_ascii_lowercase();
        let include = unescape(&self.include);
        let v = match lname.as_str() {
            "identity" => return Some(self.include.clone()),
            "fullpath" => self.full_path(),
            "rootdir" => paths::path_root(&self.full_path()).to_string(),
            "filename" => paths::file_name_without_extension(&include).to_string(),
            "extension" => paths::extension(&include).to_string(),
            "relativedir" => {
                let fixed = paths::fix_separators(&include);
                match fixed.rfind(paths::is_sep) {
                    Some(i) => fixed[..=i].to_string(),
                    None => String::new(),
                }
            }
            "directory" => {
                let full = self.full_path();
                let dir = paths::directory_name(&full).unwrap_or("");
                let root = paths::path_root(dir).len();
                paths::ensure_trailing_slash(&dir[root.min(dir.len())..])
            }
            "recursivedir" => self.recursive_dir.clone().unwrap_or_default(),
            "definingprojectfullpath" => self.defining_file.to_string(),
            "definingprojectdirectory" => paths::ensure_trailing_slash(paths::directory_name(&self.defining_file).unwrap_or("")),
            "definingprojectname" => paths::file_name_without_extension(&self.defining_file).to_string(),
            "definingprojectextension" => paths::extension(&self.defining_file).to_string(),
            "modifiedtime" | "createdtime" | "accessedtime" => return None,
            _ => return None,
        };
        Some(escape(&v).into_owned())
    }
}
