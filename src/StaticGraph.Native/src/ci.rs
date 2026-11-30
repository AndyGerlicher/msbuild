//! Case-insensitive (ASCII + simple Unicode lowercase) string keys for MSBuild names, which are compared with
//! `MSBuildNameIgnoreCaseComparer` / `OrdinalIgnoreCase`. Lookups by `&str` don't allocate.

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

#[repr(transparent)]
#[derive(Debug)]
pub struct CiStr(str);

impl CiStr {
    pub fn new(s: &str) -> &CiStr {
        // SAFETY: CiStr is repr(transparent) over str.
        unsafe { &*(s as *const str as *const CiStr) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PartialEq for CiStr {
    fn eq(&self, other: &Self) -> bool {
        eq_ignore_case(&self.0, &other.0)
    }
}

impl Eq for CiStr {}

impl Hash for CiStr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for c in self.0.chars() {
            if c.is_ascii() {
                state.write_u8(c.to_ascii_lowercase() as u8);
            } else {
                for l in c.to_lowercase() {
                    state.write_u32(l as u32);
                }
            }
        }
        state.write_u8(0xff);
    }
}

#[derive(Debug, Clone)]
pub struct CiString(pub Box<str>);

impl CiString {
    pub fn new(s: &str) -> Self {
        CiString(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for CiString {
    fn from(s: &str) -> Self {
        CiString::new(s)
    }
}

impl Borrow<CiStr> for CiString {
    fn borrow(&self) -> &CiStr {
        CiStr::new(&self.0)
    }
}

impl PartialEq for CiString {
    fn eq(&self, other: &Self) -> bool {
        eq_ignore_case(&self.0, &other.0)
    }
}

impl Eq for CiString {}

impl Hash for CiString {
    fn hash<H: Hasher>(&self, state: &mut H) {
        CiStr::new(&self.0).hash(state)
    }
}

impl PartialOrd for CiString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for CiString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let a = self.0.chars().flat_map(|c| c.to_lowercase());
        let b = other.0.chars().flat_map(|c| c.to_lowercase());
        a.cmp(b)
    }
}

pub fn eq_ignore_case(a: &str, b: &str) -> bool {
    if a.len() == b.len() && a.eq_ignore_ascii_case(b) {
        return true;
    }
    if a.is_ascii() && b.is_ascii() {
        return false;
    }
    a.chars()
        .flat_map(|c| c.to_lowercase())
        .eq(b.chars().flat_map(|c| c.to_lowercase()))
}

pub fn lower(s: &str) -> String {
    if s.is_ascii() {
        s.to_ascii_lowercase()
    } else {
        s.to_lowercase()
    }
}

pub type CiMap<V> = HashMap<CiString, V>;

pub fn ci_get<'a, V>(map: &'a CiMap<V>, key: &str) -> Option<&'a V> {
    map.get(CiStr::new(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_is_case_insensitive() {
        let mut m: CiMap<i32> = HashMap::new();
        m.insert(CiString::new("Configuration"), 1);
        assert_eq!(ci_get(&m, "CONFIGURATION"), Some(&1));
        assert_eq!(ci_get(&m, "configuratio"), None);
    }
}
