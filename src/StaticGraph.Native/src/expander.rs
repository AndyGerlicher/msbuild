//! Expansion of MSBuild expressions: `$(prop)`, `$(prop.Method())`, `$([Type]::Method())`, `@(items...)`,
//! and `%(metadata)`. Values are kept in MSBuild's escaped form, like the managed `Expander`.

use std::borrow::Cow;
use std::sync::Arc;

use crate::error::{EvalError, Result};
use crate::escape::{escape, unescape};
use crate::functions::{self, FnEnv, Val};
use crate::items::Item;
use crate::paths;

pub trait PropLookup {
    /// Returns the escaped value of a property (or None if undefined).
    fn get_prop(&self, name: &str) -> Option<&str>;
}

pub trait ItemLookup {
    /// Returns the current items of `item_type` (as of the point of evaluation).
    fn items_of(&self, item_type: &str) -> Result<Arc<Vec<Item>>>;
}

/// File containing the element being evaluated (drives `MSBuildThisFile*`).
#[derive(Debug, Clone)]
pub struct FileCtx {
    pub path: Arc<str>,
    pub dir: Arc<str>,
}

impl FileCtx {
    pub fn new(path: &str) -> Self {
        let dir = paths::directory_name(path).unwrap_or("");
        FileCtx {
            path: path.into(),
            dir: dir.into(),
        }
    }
}

pub struct Expander<'a> {
    pub props: &'a dyn PropLookup,
    pub file: &'a FileCtx,
    pub project_dir: &'a str,
    pub items: Option<&'a dyn ItemLookup>,
    /// Item whose metadata `%(...)` refers to, with its item type.
    pub item: Option<(&'a str, &'a Item)>,
    pub env: &'a FnEnv,
}

fn is_name_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}

fn is_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// Given `s[open]` == '(' returns the index of the matching ')' honoring quotes.
pub fn find_close_paren(s: &[u8], open: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open;
    let mut quote: u8 = 0;
    while i < s.len() {
        let c = s[i];
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else {
            match c {
                b'\'' | b'"' | b'`' => quote = c,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Splits on top-level `sep` honoring quotes and parentheses.
pub fn split_top_level(s: &str, sep: u8) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut quote = 0u8;
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        if quote != 0 {
            if c == quote {
                quote = 0;
            }
            continue;
        }
        match c {
            b'\'' | b'"' | b'`' => quote = c,
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ if c == sep && depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn strip_quotes(s: &str) -> Option<&str> {
    let b = s.as_bytes();
    if b.len() >= 2 && (b[0] == b'\'' || b[0] == b'"' || b[0] == b'`') && b[b.len() - 1] == b[0] {
        Some(&s[1..s.len() - 1])
    } else {
        None
    }
}

/// One element of an item expression result.
pub struct ItemValue<'i> {
    pub value: String,
    pub source: Option<Cow<'i, Item>>,
}

impl<'a> Expander<'a> {
    pub fn with_item(&self, item_type: &'a str, item: &'a Item) -> Expander<'a> {
        Expander {
            item: Some((item_type, item)),
            ..*self
        }
    }

    fn fn_env(&self) -> functions::CallCtx<'_> {
        functions::CallCtx {
            env: self.env,
            project_dir: self.project_dir,
            this_file_dir: &self.file.dir,
        }
    }

    /// Full expansion as done for property values / metadata values / conditions: metadata, properties, items.
    pub fn expand_all<'s>(&self, s: &'s str) -> Result<Cow<'s, str>> {
        let s = self.expand_metadata(s)?;
        let s = match self.expand_props(&s)? {
            Cow::Borrowed(_) => s,
            Cow::Owned(o) => Cow::Owned(o),
        };
        if self.items.is_some() && s.contains("@(") {
            return Ok(Cow::Owned(self.expand_items_to_string(&s)?));
        }
        Ok(s)
    }

    /// Expand `%(...)` against the current item (outside of `@(...)` transforms). Leaves them untouched with no item.
    pub fn expand_metadata<'s>(&self, s: &'s str) -> Result<Cow<'s, str>> {
        let Some((item_type, item)) = self.item else {
            return Ok(Cow::Borrowed(s));
        };
        if !s.contains("%(") {
            return Ok(Cow::Borrowed(s));
        }
        let b = s.as_bytes();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        let mut last = 0;
        while i < b.len() {
            if b[i] == b'@' && i + 1 < b.len() && b[i + 1] == b'(' {
                // Skip item vectors; their transforms are expanded per item.
                if let Some(close) = find_close_paren(b, i + 1) {
                    i = close + 1;
                    continue;
                }
            }
            if b[i] == b'%' && i + 1 < b.len() && b[i + 1] == b'(' {
                if let Some(close) = s[i + 2..].find(')').map(|x| x + i + 2) {
                    let body = s[i + 2..close].trim();
                    let (qual, name) = match body.find('.') {
                        Some(d) => (Some(&body[..d]), &body[d + 1..]),
                        None => (None, body),
                    };
                    if !name.is_empty() && name.bytes().all(is_name_char) {
                        out.push_str(&s[last..i]);
                        if qual.is_none_or(|q| crate::ci::eq_ignore_case(q, item_type)) {
                            if let Some(v) = item.get_metadata(name) {
                                out.push_str(&v);
                            }
                        }
                        i = close + 1;
                        last = i;
                        continue;
                    }
                }
            }
            i += 1;
        }
        out.push_str(&s[last..]);
        Ok(Cow::Owned(out))
    }

    /// Expands all `$(...)` occurrences. Result is escaped.
    pub fn expand_props<'s>(&self, s: &'s str) -> Result<Cow<'s, str>> {
        let Some(first) = s.find("$(") else {
            return Ok(Cow::Borrowed(s));
        };
        let b = s.as_bytes();
        let mut out = String::with_capacity(s.len() + 16);
        out.push_str(&s[..first]);
        let mut i = first;
        while i < b.len() {
            if b[i] == b'$' && i + 1 < b.len() && b[i + 1] == b'(' {
                let close = find_close_paren(b, i + 1).ok_or_else(|| {
                    EvalError::invalid(format!(
                        "The expression \"{s}\" cannot be evaluated: unbalanced parentheses."
                    ))
                })?;
                let body = &s[i + 2..close];
                self.eval_property_body(body, &mut out)?;
                i = close + 1;
                continue;
            }
            // Copy one char (UTF-8 aware).
            let ch_len = utf8_len(b[i]);
            out.push_str(&s[i..i + ch_len]);
            i += ch_len;
        }
        Ok(Cow::Owned(out))
    }

    fn this_file_prop(&self, name: &str) -> Option<String> {
        if name.len() < 15 || !name[..15].eq_ignore_ascii_case("MSBuildThisFile") {
            return None;
        }
        let suffix = name[15..].to_ascii_lowercase();
        let path: &str = &self.file.path;
        let v = match suffix.as_str() {
            "" => paths::file_name(path).to_string(),
            "directory" => paths::ensure_trailing_slash(&self.file.dir),
            "directorynoroot" => {
                let d = paths::ensure_trailing_slash(&self.file.dir);
                let root = paths::path_root(&d).len();
                d[root..].to_string()
            }
            "extension" => paths::extension(path).to_string(),
            "fullpath" => path.to_string(),
            "name" => paths::file_name_without_extension(path).to_string(),
            _ => return None,
        };
        Some(escape(&v).into_owned())
    }

    fn lookup_prop(&self, name: &str) -> Cow<'_, str> {
        if let Some(v) = self.this_file_prop(name) {
            return Cow::Owned(v);
        }
        Cow::Borrowed(self.props.get_prop(name).unwrap_or(""))
    }

    /// Evaluates the inside of `$(...)` and appends the escaped result.
    fn eval_property_body(&self, body: &str, out: &mut String) -> Result<()> {
        let body_trimmed = body.trim();
        let b = body_trimmed.as_bytes();
        if b.is_empty() {
            return Ok(());
        }

        if b[0] == b'[' {
            let close = body_trimmed
                .find(']')
                .ok_or_else(|| EvalError::invalid(format!("Invalid static function \"{body}\"")))?;
            let type_name = body_trimmed[1..close].trim();
            let rest = body_trimmed[close + 1..].trim_start();
            let rest = rest
                .strip_prefix("::")
                .ok_or_else(|| EvalError::invalid(format!("Invalid static function \"{body}\"")))?;
            let (name, args, rest) = self.parse_member(rest, body)?;
            let mut val = functions::call_static(&self.fn_env(), type_name, name, args.as_deref())?;
            val = self.apply_chain(val, rest, body)?;
            append_val(out, &val);
            return Ok(());
        }

        if body_trimmed.len() > 9 && body_trimmed[..9].eq_ignore_ascii_case("Registry:") {
            // Registry access isn't supported off Windows and is rarely relevant to graph shape.
            return Ok(());
        }

        if !is_name_start(b[0]) {
            return Err(EvalError::invalid(format!(
                "Invalid property expression \"$({body})\""
            )));
        }
        let mut n = 1;
        while n < b.len() && is_name_char(b[n]) {
            n += 1;
        }
        let name = &body_trimmed[..n];
        let rest = body_trimmed[n..].trim_start();
        if rest.is_empty() {
            out.push_str(&self.lookup_prop(name));
            return Ok(());
        }
        if !rest.starts_with('.') {
            return Err(EvalError::invalid(format!(
                "Invalid property expression \"$({body})\""
            )));
        }
        let receiver = Val::Str(unescape(&self.lookup_prop(name)).into_owned());
        let val = self.apply_chain(receiver, rest, body)?;
        append_val(out, &val);
        Ok(())
    }

    /// Parses `Name` or `Name(args)` at the start of `s`. Returns (name, args, rest).
    fn parse_member<'s>(
        &self,
        s: &'s str,
        whole: &str,
    ) -> Result<(&'s str, Option<Vec<String>>, &'s str)> {
        let s = s.trim_start();
        let b = s.as_bytes();
        let mut n = 0;
        while n < b.len() && (b[n].is_ascii_alphanumeric() || b[n] == b'_') {
            n += 1;
        }
        if n == 0 {
            return Err(EvalError::invalid(format!(
                "Invalid function expression \"{whole}\""
            )));
        }
        let name = &s[..n];
        let after = s[n..].trim_start();
        if after.starts_with('(') {
            let off = s.len() - after.len();
            let close = find_close_paren(b, off).ok_or_else(|| {
                EvalError::invalid(format!("Invalid function expression \"{whole}\""))
            })?;
            let inner = &s[off + 1..close];
            let args = self.parse_args(inner)?;
            Ok((name, Some(args), &s[close + 1..]))
        } else {
            Ok((name, None, after))
        }
    }

    fn parse_args(&self, inner: &str) -> Result<Vec<String>> {
        if inner.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut args = Vec::new();
        for raw in split_top_level(inner, b',') {
            let raw = raw.trim();
            let content = strip_quotes(raw).unwrap_or(raw);
            let expanded = self.expand_props(content)?;
            let expanded = if self.items.is_some() && expanded.contains("@(") {
                Cow::Owned(self.expand_items_to_string(&expanded)?)
            } else {
                expanded
            };
            args.push(unescape(&expanded).into_owned());
        }
        Ok(args)
    }

    fn apply_chain(&self, mut val: Val, mut rest: &str, whole: &str) -> Result<Val> {
        loop {
            rest = rest.trim_start();
            if rest.is_empty() {
                return Ok(val);
            }
            if let Some(r) = rest.strip_prefix('.') {
                let (name, args, r2) = self.parse_member(r, whole)?;
                val = functions::call_instance(&self.fn_env(), val, name, args.as_deref())?;
                rest = r2;
            } else if let Some(r) = rest.strip_prefix('[') {
                let close = r
                    .find(']')
                    .ok_or_else(|| EvalError::invalid(format!("Invalid indexer in \"{whole}\"")))?;
                let idx_str = unescape(&self.expand_props(r[..close].trim())?).into_owned();
                let idx: usize = idx_str.trim().parse().map_err(|_| {
                    EvalError::invalid(format!("Invalid index \"{idx_str}\" in \"{whole}\""))
                })?;
                val = match val {
                    Val::Arr(a) => Val::Str(a.get(idx).cloned().ok_or_else(|| {
                        EvalError::invalid(format!("Index out of range in \"{whole}\""))
                    })?),
                    Val::Str(s) | Val::Raw(s) => {
                        Val::Char(s.chars().nth(idx).ok_or_else(|| {
                            EvalError::invalid(format!("Index out of range in \"{whole}\""))
                        })?)
                    }
                    _ => {
                        return Err(EvalError::unsupported(format!(
                            "Indexer on this value type is not supported: \"{whole}\""
                        )))
                    }
                };
                rest = &r[close + 1..];
            } else {
                return Err(EvalError::invalid(format!(
                    "Invalid function expression \"{whole}\""
                )));
            }
        }
    }

    // ---------------------------------------------------------------- items

    pub fn expand_items_to_string(&self, s: &str) -> Result<String> {
        let b = s.as_bytes();
        let mut out = String::with_capacity(s.len());
        let mut i = 0;
        let mut last = 0;
        while i < b.len() {
            if b[i] == b'@' && i + 1 < b.len() && b[i + 1] == b'(' {
                if let Some(close) = find_close_paren(b, i + 1) {
                    out.push_str(&s[last..i]);
                    let (values, sep) = self.eval_item_expression(&s[i + 2..close])?;
                    let sep = sep.unwrap_or_else(|| ";".to_string());
                    for (k, v) in values.iter().enumerate() {
                        if k > 0 {
                            out.push_str(&sep);
                        }
                        out.push_str(&v.value);
                    }
                    i = close + 1;
                    last = i;
                    continue;
                }
            }
            i += 1;
        }
        out.push_str(&s[last..]);
        Ok(out)
    }

    /// Evaluates the body of `@(...)`: `Type(->transform)*(, 'separator')?`.
    pub fn eval_item_expression(
        &self,
        body: &str,
    ) -> Result<(Vec<ItemValue<'static>>, Option<String>)> {
        let items_src = self
            .items
            .ok_or_else(|| EvalError::unsupported("Item expression in a context without items"))?;
        let body = body.trim();
        let b = body.as_bytes();
        let mut n = 0;
        while n < b.len() && is_name_char(b[n]) {
            n += 1;
        }
        if n == 0 {
            return Err(EvalError::invalid(format!(
                "Invalid item expression \"@({body})\""
            )));
        }
        let item_type = &body[..n];
        let items = items_src.items_of(item_type)?;
        let mut values: Vec<ItemValue<'static>> = items
            .iter()
            .map(|it| ItemValue {
                value: it.include.clone(),
                source: Some(Cow::Owned(it.clone())),
            })
            .collect();

        let mut rest = body[n..].trim_start();
        let mut separator = None;
        while !rest.is_empty() {
            if let Some(r) = rest.strip_prefix("->") {
                let r = r.trim_start();
                if r.starts_with(['\'', '"', '`']) {
                    let q = r.as_bytes()[0] as char;
                    let end = r[1..].find(q).ok_or_else(|| {
                        EvalError::invalid(format!("Invalid transform in \"@({body})\""))
                    })? + 1;
                    let transform = &r[1..end];
                    values = self.apply_string_transform(item_type, values, transform)?;
                    rest = r[end + 1..].trim_start();
                } else {
                    let (name, args, r2) = self.parse_member(r, body)?;
                    values = self.apply_item_function(
                        item_type,
                        values,
                        name,
                        args.unwrap_or_default(),
                    )?;
                    rest = r2.trim_start();
                }
            } else if let Some(r) = rest.strip_prefix(',') {
                let r = r.trim();
                let sep = strip_quotes(r).ok_or_else(|| {
                    EvalError::invalid(format!("Invalid separator in \"@({body})\""))
                })?;
                separator = Some(self.expand_props(sep)?.into_owned());
                rest = "";
            } else {
                return Err(EvalError::invalid(format!(
                    "Invalid item expression \"@({body})\""
                )));
            }
        }
        Ok((values, separator))
    }

    fn apply_string_transform(
        &self,
        item_type: &str,
        values: Vec<ItemValue<'static>>,
        transform: &str,
    ) -> Result<Vec<ItemValue<'static>>> {
        let mut out = Vec::with_capacity(values.len());
        for v in values {
            let new_value = match &v.source {
                Some(src) => {
                    let e = Expander {
                        item: Some((item_type, src.as_ref())),
                        ..*self
                    };
                    let s = e.expand_metadata(transform)?;
                    e.expand_props(&s)?.into_owned()
                }
                None => transform.to_string(),
            };
            // Empty transform results are dropped by MSBuild.
            if !new_value.is_empty() {
                out.push(ItemValue {
                    value: new_value,
                    source: v.source,
                });
            }
        }
        Ok(out)
    }

    fn apply_item_function(
        &self,
        item_type: &str,
        values: Vec<ItemValue<'static>>,
        name: &str,
        args: Vec<String>,
    ) -> Result<Vec<ItemValue<'static>>> {
        let lname = name.to_ascii_lowercase();
        let md = |v: &ItemValue, m: &str| -> String {
            v.source
                .as_ref()
                .and_then(|s| s.get_metadata(m))
                .map(|x| unescape(&x).into_owned())
                .unwrap_or_default()
        };
        let single = |s: String| {
            vec![ItemValue {
                value: s,
                source: None,
            }]
        };
        Ok(match lname.as_str() {
            "count" => single(values.len().to_string()),
            "distinct" | "distinctwithcase" => {
                let ci = lname == "distinct";
                let mut seen = std::collections::HashSet::new();
                values
                    .into_iter()
                    .filter(|v| {
                        seen.insert(if ci {
                            crate::ci::lower(&v.value)
                        } else {
                            v.value.clone()
                        })
                    })
                    .collect()
            }
            "reverse" => values.into_iter().rev().collect(),
            "clearmetadata" => values
                .into_iter()
                .map(|v| ItemValue {
                    source: v.source.map(|s| Cow::Owned(s.cleared())),
                    ..v
                })
                .collect(),
            "hasmetadata" => {
                let m = args.first().cloned().unwrap_or_default();
                values
                    .into_iter()
                    .filter(|v| !md(v, &m).is_empty())
                    .collect()
            }
            "withmetadatavalue" | "withoutmetadatavalue" => {
                let m = args.first().cloned().unwrap_or_default();
                let val = args.get(1).cloned().unwrap_or_default();
                let with = lname == "withmetadatavalue";
                values
                    .into_iter()
                    .filter(|v| crate::ci::eq_ignore_case(&md(v, &m), &val) == with)
                    .collect()
            }
            "anyhavemetadatavalue" => {
                let m = args.first().cloned().unwrap_or_default();
                let val = args.get(1).cloned().unwrap_or_default();
                let any = values
                    .iter()
                    .any(|v| crate::ci::eq_ignore_case(&md(v, &m), &val));
                single(if any { "true".into() } else { "false".into() })
            }
            "metadata" => {
                let m = args.first().cloned().unwrap_or_default();
                values
                    .into_iter()
                    .filter_map(|v| {
                        let s = v
                            .source
                            .as_ref()
                            .and_then(|s| s.get_metadata(&m))
                            .map(|x| x.into_owned())
                            .unwrap_or_default();
                        if s.is_empty() {
                            None
                        } else {
                            Some(ItemValue {
                                value: s,
                                source: v.source,
                            })
                        }
                    })
                    .collect()
            }
            "directoryname" => values
                .into_iter()
                .map(|v| {
                    let full = paths::full_path(self.project_dir, &unescape(&v.value));
                    let d = paths::directory_name(&full).unwrap_or("").to_string();
                    ItemValue {
                        value: escape(&d).into_owned(),
                        source: v.source,
                    }
                })
                .collect(),
            "exists" => values
                .into_iter()
                .filter(|v| {
                    let full = paths::full_path(self.project_dir, &unescape(&v.value));
                    paths::file_exists(&full) || paths::dir_exists(&full)
                })
                .collect(),
            _ => {
                // Intrinsic item functions fall back to string instance methods on each item's identity.
                let mut out = Vec::with_capacity(values.len());
                for v in values {
                    let r = functions::call_instance(
                        &self.fn_env(),
                        Val::Str(unescape(&v.value).into_owned()),
                        name,
                        Some(&args),
                    )
                    .map_err(|e| {
                        EvalError::unsupported(format!(
                            "Item function \"{name}\" on @({item_type}): {}",
                            e.message
                        ))
                    })?;
                    let s = r.to_escaped_string();
                    if !s.is_empty() {
                        out.push(ItemValue {
                            value: s,
                            source: v.source,
                        });
                    }
                }
                out
            }
        })
    }
}

fn append_val(out: &mut String, val: &Val) {
    out.push_str(&val.to_escaped_string());
}

#[inline]
fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
    }
}
