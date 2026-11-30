//! MSBuild escaping (`%XX`), matching `EscapingUtilities` in Microsoft.Build.

use std::borrow::Cow;

const SPECIAL: &[u8] = b"%*?@$();'";

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Unescapes every `%XX` sequence (any hex pair), like `EscapingUtilities.UnescapeAll`.
pub fn unescape(s: &str) -> Cow<'_, str> {
    let bytes = s.as_bytes();
    let Some(first) = bytes.iter().position(|&b| b == b'%') else {
        return Cow::Borrowed(s);
    };

    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    out.extend_from_slice(&bytes[..first]);
    let mut i = first;
    let mut changed = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                changed = true;
                continue;
            }
        }
        out.push(b);
        i += 1;
    }

    if !changed {
        return Cow::Borrowed(s);
    }

    // %XX can produce arbitrary bytes; MSBuild operates on UTF-16 chars, so an escaped byte >= 0x80 is a char.
    match String::from_utf8(out) {
        Ok(v) => Cow::Owned(v),
        Err(e) => Cow::Owned(e.into_bytes().iter().map(|&b| b as char).collect()),
    }
}

/// Escapes MSBuild special characters (`%*?@$();'`) as lowercase `%xx`, like `EscapingUtilities.Escape`.
pub fn escape(s: &str) -> Cow<'_, str> {
    if !s.bytes().any(|b| SPECIAL.contains(&b)) {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_ascii() && SPECIAL.contains(&(c as u8)) {
            out.push('%');
            out.push_str(&format!("{:02x}", c as u8));
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// True if the (escaped) string contains unescaped wildcard characters.
pub fn has_wildcards(escaped: &str) -> bool {
    escaped.bytes().any(|b| b == b'*' || b == b'?')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        assert_eq!(escape("a;b$(c)"), "a%3bb%24%28c%29");
        assert_eq!(unescape("a%3bb%24%28c%29"), "a;b$(c)");
        assert_eq!(unescape("100%"), "100%");
        assert_eq!(unescape("%zz%3B"), "%zz;");
        assert_eq!(unescape("x%2"), "x%2");
    }
}
