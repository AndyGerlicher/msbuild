//! Property storage for evaluation, and `GlobalProps`: the global property set that (with the project path)
//! identifies a graph node, compared like MSBuild's PropertyDictionary (names case-insensitive, values ordinal).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use crate::ci::{eq_ignore_case, lower, CiStr, CiString};
use crate::expander::PropLookup;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropKind {
    /// Environment, toolset, or project-defined: may be (re)defined by the project.
    Normal,
    /// Global properties: project assignments are ignored (unless TreatAsLocalProperty).
    Global,
    /// Reserved properties: project assignments are an error.
    Reserved,
}

#[derive(Debug, Clone)]
pub struct Prop {
    pub name: Box<str>,
    /// Escaped value.
    pub value: String,
    pub kind: PropKind,
}

#[derive(Debug, Default, Clone)]
pub struct PropTable {
    map: HashMap<CiString, Prop>,
}

impl PropTable {
    pub fn with_capacity(n: usize) -> Self {
        PropTable {
            map: HashMap::with_capacity(n),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Prop> {
        self.map.get(CiStr::new(name))
    }

    pub fn set(&mut self, name: &str, value: String, kind: PropKind) {
        match self.map.get_mut(CiStr::new(name)) {
            Some(p) => {
                p.value = value;
                p.kind = kind;
            }
            None => {
                self.map.insert(
                    CiString::new(name),
                    Prop {
                        name: name.into(),
                        value,
                        kind,
                    },
                );
            }
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Prop> {
        self.map.values()
    }
}

impl PropLookup for PropTable {
    fn get_prop(&self, name: &str) -> Option<&str> {
        self.get(name).map(|p| p.value.as_str())
    }
}

/// Ordered (by lowercase name) set of global properties. Values are stored in escaped form, as MSBuild does.
#[derive(Debug, Clone, Default)]
pub struct GlobalProps {
    entries: Vec<(String, String)>,
}

impl GlobalProps {
    pub fn new() -> Self {
        GlobalProps {
            entries: Vec::new(),
        }
    }

    pub fn from_pairs<I: IntoIterator<Item = (String, String)>>(pairs: I) -> Self {
        let mut g = GlobalProps::new();
        for (k, v) in pairs {
            g.set(&k, v);
        }
        g
    }

    fn find(&self, name: &str) -> Result<usize, usize> {
        let key = lower(name);
        self.entries.binary_search_by(|(n, _)| lower(n).cmp(&key))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.find(name).ok().map(|i| self.entries[i].1.as_str())
    }

    pub fn contains(&self, name: &str) -> bool {
        self.find(name).is_ok()
    }

    pub fn set(&mut self, name: &str, value: String) {
        match self.find(name) {
            Ok(i) => self.entries[i].1 = value,
            Err(i) => self.entries.insert(i, (name.to_string(), value)),
        }
    }

    pub fn remove(&mut self, name: &str) {
        if let Ok(i) = self.find(name) {
            self.entries.remove(i);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl PartialEq for GlobalProps {
    fn eq(&self, other: &Self) -> bool {
        self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .zip(other.entries.iter())
                .all(|((ak, av), (bk, bv))| eq_ignore_case(ak, bk) && av == bv)
    }
}

impl Eq for GlobalProps {}

impl Hash for GlobalProps {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for (k, v) in &self.entries {
            CiStr::new(k).hash(state);
            v.hash(state);
        }
    }
}
