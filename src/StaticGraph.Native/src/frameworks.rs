//! Minimal NuGet framework parsing for MSBuild's `GetTargetFramework*`/`GetTargetPlatform*`/`IsTargetFrameworkCompatible`.

#[derive(Debug, Clone, PartialEq)]
pub struct Framework {
    pub identifier: String,
    pub version: [u32; 4],
    pub platform: String,
    pub platform_version: [u32; 4],
}

fn parse_version_parts(s: &str) -> Option<[u32; 4]> {
    let mut v = [0u32; 4];
    if s.is_empty() {
        return Some(v);
    }
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() > 4 {
        return None;
    }
    for (i, p) in parts.iter().enumerate() {
        v[i] = p.parse().ok()?;
    }
    Some(v)
}

/// Short folder version: "472" => 4.7.2, "4.7.2" => 4.7.2, "10" => 1.0 (digits) unless dotted.
fn parse_short_version(s: &str) -> Option<[u32; 4]> {
    if s.contains('.') {
        return parse_version_parts(s);
    }
    if s.is_empty() {
        return Some([0; 4]);
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v = [0u32; 4];
    for (i, c) in s.chars().take(4).enumerate() {
        v[i] = c.to_digit(10)?;
    }
    Some(v)
}

pub fn parse(tfm: &str) -> Option<Framework> {
    let tfm = tfm.trim();
    if tfm.is_empty() {
        return None;
    }

    // Full form: ".NETCoreApp,Version=v8.0[,Profile=...]"
    if tfm.contains(',') {
        let mut parts = tfm.split(',');
        let id = parts.next()?.trim().to_string();
        let mut version = [0; 4];
        for p in parts {
            let p = p.trim();
            if let Some(v) = p
                .strip_prefix("Version=")
                .or_else(|| p.strip_prefix("version="))
            {
                version = parse_version_parts(v.trim_start_matches(['v', 'V']))?;
            }
        }
        return Some(Framework {
            identifier: id,
            version,
            platform: String::new(),
            platform_version: [0; 4],
        });
    }

    let lower = tfm.to_ascii_lowercase();
    let (main, platform_part) = match lower.find('-') {
        Some(i) => (&lower[..i], Some(&lower[i + 1..])),
        None => (&lower[..], None),
    };

    let alpha_end = main
        .find(|c: char| c.is_ascii_digit() || c == '.')
        .unwrap_or(main.len());
    let (prefix, ver) = main.split_at(alpha_end);
    let (identifier, version) = match prefix {
        "net" => {
            let v = parse_short_version(ver)?;
            if v[0] >= 5 {
                (".NETCoreApp", v)
            } else {
                (".NETFramework", v)
            }
        }
        "netcoreapp" => (".NETCoreApp", parse_short_version(ver)?),
        "netstandard" => (".NETStandard", parse_short_version(ver)?),
        "netcore" => (".NETCore", parse_short_version(ver)?),
        "uap" => ("UAP", parse_short_version(ver)?),
        "netmf" => (".NETMicroFramework", parse_short_version(ver)?),
        "monoandroid" => ("MonoAndroid", parse_short_version(ver)?),
        "xamarinios" => ("Xamarin.iOS", parse_short_version(ver)?),
        "native" => ("native", [0; 4]),
        _ => return None,
    };

    let (platform, platform_version) = match platform_part {
        Some(p) if identifier == ".NETCoreApp" && version[0] >= 5 => {
            let pend = p.find(|c: char| c.is_ascii_digit()).unwrap_or(p.len());
            let (pname, pver) = p.split_at(pend);
            (canonical_platform(pname), parse_version_parts(pver)?)
        }
        // Profiles like net40-client; ignore.
        _ => (String::new(), [0; 4]),
    };

    Some(Framework {
        identifier: identifier.to_string(),
        version,
        platform,
        platform_version,
    })
}

fn canonical_platform(p: &str) -> String {
    match p {
        "windows" => "Windows".into(),
        "android" => "android".into(),
        "ios" => "ios".into(),
        "maccatalyst" => "maccatalyst".into(),
        "macos" => "macos".into(),
        "tvos" => "tvos".into(),
        "browser" => "browser".into(),
        other => other.to_string(),
    }
}

/// Mirrors `GetNonZeroVersionParts`: keep at least `min_parts`, and all parts up to the last non-zero one.
pub fn format_version(v: &[u32; 4], min_parts: usize) -> String {
    let last_non_zero = v.iter().rposition(|&x| x != 0).map(|i| i + 1).unwrap_or(0);
    let n = last_non_zero.max(min_parts).min(4);
    v[..n]
        .iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(".")
}

fn ver_le(a: &[u32; 4], b: &[u32; 4]) -> bool {
    a <= b
}

/// Rough port of NuGet's DefaultCompatibilityProvider for the common .NET families.
pub fn is_compatible(target: &Framework, candidate: &Framework) -> bool {
    if !candidate.platform.is_empty() {
        if !target.platform.eq_ignore_ascii_case(&candidate.platform)
            || !ver_le(&candidate.platform_version, &target.platform_version)
        {
            return false;
        }
    }
    let t = target.identifier.as_str();
    let c = candidate.identifier.as_str();
    if t.eq_ignore_ascii_case(c) {
        return ver_le(&candidate.version, &target.version);
    }
    if c.eq_ignore_ascii_case(".NETStandard") {
        let max_ns: [u32; 4] = match t {
            ".NETCoreApp" if target.version[0] >= 3 => [2, 1, 0, 0],
            ".NETCoreApp" if target.version[0] == 2 => [2, 0, 0, 0],
            ".NETCoreApp" => [1, 6, 0, 0],
            ".NETFramework" if target.version >= [4, 6, 1, 0] => [2, 0, 0, 0],
            ".NETFramework" if target.version >= [4, 6, 0, 0] => [1, 3, 0, 0],
            ".NETFramework" if target.version >= [4, 5, 2, 0] => [1, 2, 0, 0],
            ".NETFramework" if target.version >= [4, 5, 0, 0] => [1, 1, 0, 0],
            _ => return false,
        };
        return ver_le(&candidate.version, &max_ns);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common() {
        let f = parse("net8.0-windows10.0.19041.0").unwrap();
        assert_eq!(f.identifier, ".NETCoreApp");
        assert_eq!(format_version(&f.version, 2), "8.0");
        assert_eq!(f.platform, "Windows");
        assert_eq!(format_version(&f.platform_version, 2), "10.0.19041");
        let f = parse("net472").unwrap();
        assert_eq!(
            (f.identifier.as_str(), format_version(&f.version, 2)),
            (".NETFramework", "4.7.2".to_string())
        );
        assert_eq!(parse("netstandard2.0").unwrap().identifier, ".NETStandard");
        assert!(is_compatible(
            &parse("net8.0").unwrap(),
            &parse("netstandard2.0").unwrap()
        ));
        assert!(!is_compatible(
            &parse("net6.0").unwrap(),
            &parse("net8.0").unwrap()
        ));
    }
}
