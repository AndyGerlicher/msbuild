namespace StaticGraph;

/// <summary>Minimal NuGet framework parsing for <c>GetTargetFramework*</c>/<c>GetTargetPlatform*</c>/<c>IsTargetFrameworkCompatible</c>.</summary>
internal sealed record Framework(string Identifier, uint[] Version, string Platform, uint[] PlatformVersion)
{
    private static uint[]? ParseVersionParts(ReadOnlySpan<char> s)
    {
        var v = new uint[4];
        if (s.IsEmpty)
        {
            return v;
        }

        int i = 0;
        foreach (Range r in s.Split('.'))
        {
            if (i >= 4 || !uint.TryParse(s[r], System.Globalization.NumberStyles.None, null, out v[i]))
            {
                return null;
            }

            i++;
        }

        return v;
    }

    /// <summary>Short folder version: "472" =&gt; 4.7.2, "4.7.2" =&gt; 4.7.2.</summary>
    private static uint[]? ParseShortVersion(ReadOnlySpan<char> s)
    {
        if (s.Contains('.'))
        {
            return ParseVersionParts(s);
        }

        var v = new uint[4];
        foreach (char c in s)
        {
            if (!char.IsAsciiDigit(c))
            {
                return null;
            }
        }

        for (int i = 0; i < Math.Min(4, s.Length); i++)
        {
            v[i] = (uint)(s[i] - '0');
        }

        return v;
    }

    public static Framework? Parse(string tfm)
    {
        tfm = tfm.Trim();
        if (tfm.Length == 0)
        {
            return null;
        }

        // Full form: ".NETCoreApp,Version=v8.0[,Profile=...]"
        if (tfm.Contains(','))
        {
            string[] parts = tfm.Split(',');
            string id = parts[0].Trim();
            var fullVersion = new uint[4];
            foreach (string part in parts.AsSpan(1))
            {
                string p = part.Trim();
                if (p.StartsWith("Version=", StringComparison.Ordinal) || p.StartsWith("version=", StringComparison.Ordinal))
                {
                    uint[]? v = ParseVersionParts(p.AsSpan(8).TrimStart("vV"));
                    if (v is null)
                    {
                        return null;
                    }

                    fullVersion = v;
                }
            }

            return new Framework(id, fullVersion, string.Empty, new uint[4]);
        }

        string lower = tfm.ToLowerInvariant();
        int dash = lower.IndexOf('-');
        string main = dash < 0 ? lower : lower[..dash];
        string? platformPart = dash < 0 ? null : lower[(dash + 1)..];

        int alphaEnd = main.AsSpan().IndexOfAny("0123456789.");
        if (alphaEnd < 0)
        {
            alphaEnd = main.Length;
        }

        string prefix = main[..alphaEnd];
        ReadOnlySpan<char> ver = main.AsSpan(alphaEnd);
        string identifier;
        uint[]? version;
        switch (prefix)
        {
            case "net":
                version = ParseShortVersion(ver);
                identifier = version is not null && version[0] >= 5 ? ".NETCoreApp" : ".NETFramework";
                break;
            case "netcoreapp": identifier = ".NETCoreApp"; version = ParseShortVersion(ver); break;
            case "netstandard": identifier = ".NETStandard"; version = ParseShortVersion(ver); break;
            case "netcore": identifier = ".NETCore"; version = ParseShortVersion(ver); break;
            case "uap": identifier = "UAP"; version = ParseShortVersion(ver); break;
            case "netmf": identifier = ".NETMicroFramework"; version = ParseShortVersion(ver); break;
            case "monoandroid": identifier = "MonoAndroid"; version = ParseShortVersion(ver); break;
            case "xamarinios": identifier = "Xamarin.iOS"; version = ParseShortVersion(ver); break;
            case "native": identifier = "native"; version = new uint[4]; break;
            default: return null;
        }

        if (version is null)
        {
            return null;
        }

        string platform = string.Empty;
        uint[] platformVersion = new uint[4];
        if (platformPart is not null && identifier == ".NETCoreApp" && version[0] >= 5)
        {
            int pend = platformPart.AsSpan().IndexOfAnyInRange('0', '9');
            if (pend < 0)
            {
                pend = platformPart.Length;
            }

            platform = platformPart[..pend] == "windows" ? "Windows" : platformPart[..pend];
            uint[]? pv = ParseVersionParts(platformPart.AsSpan(pend));
            if (pv is null)
            {
                return null;
            }

            platformVersion = pv;
        }

        return new Framework(identifier, version, platform, platformVersion);
    }

    /// <summary>Mirrors <c>GetNonZeroVersionParts</c>: keep at least <paramref name="minParts"/> and all parts up to the last non-zero one.</summary>
    public static string FormatVersion(uint[] v, int minParts)
    {
        int lastNonZero = 0;
        for (int i = 0; i < 4; i++)
        {
            if (v[i] != 0)
            {
                lastNonZero = i + 1;
            }
        }

        int n = Math.Min(Math.Max(lastNonZero, minParts), 4);
        return string.Join('.', v.AsSpan(0, n).ToArray());
    }

    private static int CompareVersions(uint[] a, uint[] b)
    {
        for (int i = 0; i < 4; i++)
        {
            int c = a[i].CompareTo(b[i]);
            if (c != 0)
            {
                return c;
            }
        }

        return 0;
    }

    /// <summary>Rough port of NuGet's DefaultCompatibilityProvider for the common .NET families.</summary>
    public static bool IsCompatible(Framework target, Framework candidate)
    {
        if (candidate.Platform.Length > 0
            && (!Ci.Eq(target.Platform, candidate.Platform) || CompareVersions(candidate.PlatformVersion, target.PlatformVersion) > 0))
        {
            return false;
        }

        if (Ci.Eq(target.Identifier, candidate.Identifier))
        {
            return CompareVersions(candidate.Version, target.Version) <= 0;
        }

        if (Ci.Eq(candidate.Identifier, ".NETStandard"))
        {
            uint[]? maxNs = target.Identifier switch
            {
                ".NETCoreApp" when target.Version[0] >= 3 => [2, 1, 0, 0],
                ".NETCoreApp" when target.Version[0] == 2 => [2, 0, 0, 0],
                ".NETCoreApp" => [1, 6, 0, 0],
                ".NETFramework" when CompareVersions(target.Version, [4, 6, 1, 0]) >= 0 => [2, 0, 0, 0],
                ".NETFramework" when CompareVersions(target.Version, [4, 6, 0, 0]) >= 0 => [1, 3, 0, 0],
                ".NETFramework" when CompareVersions(target.Version, [4, 5, 2, 0]) >= 0 => [1, 2, 0, 0],
                ".NETFramework" when CompareVersions(target.Version, [4, 5, 0, 0]) >= 0 => [1, 1, 0, 0],
                _ => null,
            };
            return maxNs is not null && CompareVersions(candidate.Version, maxNs) <= 0;
        }

        return false;
    }
}
