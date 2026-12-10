using System.Buffers;
using System.Text;

namespace StaticGraph;

/// <summary>Immutable MSBuild XML element. Parsed once per file per graph construction and shared across evaluations.</summary>
internal sealed class Element(string name, KeyValuePair<string, string>[] attrs, Element[] children, string value)
{
    public readonly string Name = name;
    public readonly KeyValuePair<string, string>[] Attrs = attrs;
    public readonly Element[] Children = children;

    /// <summary>Inner contents for property/metadata elements: text when there are no child elements, otherwise inner XML.</summary>
    public readonly string Value = value;

    public string? Attr(string name)
    {
        foreach (KeyValuePair<string, string> a in Attrs)
        {
            if (a.Key == name)
            {
                return a.Value;
            }
        }

        return null;
    }

    public bool HasAttr(string name) => Attr(name) is not null;

    public string Condition => Attr("Condition") ?? string.Empty;
}

internal sealed class ProjectFile(string path, string dir, Element root)
{
    public readonly string Path = path;
    public readonly string Dir = dir;
    public readonly Element Root = root;
}

/// <summary>
/// Minimal non-validating XML parser for MSBuild files over <see cref="ReadOnlySpan{T}"/>: elements, attributes,
/// text, CDATA, comments, processing instructions and DOCTYPE (skipped). Builds only what evaluation needs.
/// </summary>
internal static class Xml
{
    private static readonly SearchValues<char> s_nameEnd = SearchValues.Create(" \t\r\n/>=");
    private static readonly SearchValues<char> s_textSpecial = SearchValues.Create("&\r");

    public static ProjectFile ParseFile(string path)
    {
        byte[] bytes;
        try
        {
            bytes = File.ReadAllBytes(path);
        }
        catch (Exception e) when (e is IOException or UnauthorizedAccessException)
        {
            throw new EvalException(ErrorKind.InvalidProject, $"Could not read project file: {e.Message}").WithFile(path);
        }

        return ParseString(path, Decode(bytes));
    }

    private static string Decode(byte[] bytes)
    {
        ReadOnlySpan<byte> b = bytes;
        if (b.StartsWith((ReadOnlySpan<byte>)[0xEF, 0xBB, 0xBF]))
        {
            return Encoding.UTF8.GetString(b[3..]);
        }

        if (b.StartsWith((ReadOnlySpan<byte>)[0xFF, 0xFE]))
        {
            return Encoding.Unicode.GetString(b[2..]);
        }

        if (b.StartsWith((ReadOnlySpan<byte>)[0xFE, 0xFF]))
        {
            return Encoding.BigEndianUnicode.GetString(b[2..]);
        }

        if (System.Text.Unicode.Utf8.IsValid(b))
        {
            return Encoding.UTF8.GetString(b);
        }

        // MSBuild would honor the XML declaration's encoding; latin-1 is the common non-UTF-8 case.
        return Encoding.Latin1.GetString(b);
    }

    public static ProjectFile ParseString(string path, string text)
    {
        var p = new Parser(text, path);
        Element root = p.ParseDocument();
        if (root.Name != "Project")
        {
            throw EvalException.Invalid($"The root element of a project file must be <Project>, found <{root.Name}>").WithFile(path);
        }

        return new ProjectFile(path, Paths.DirectoryName(path) ?? string.Empty, root);
    }

    private ref struct Parser(string text, string path)
    {
        private readonly string _text = text;
        private readonly string _path = path;
        private int _pos;

        private readonly EvalException Error(string message) =>
            EvalException.Invalid($"Project file is not valid XML: {message} at offset {_pos}").WithFile(_path);

        public Element ParseDocument()
        {
            if (_text.Length > 0 && _text[0] == '\uFEFF')
            {
                _pos = 1;
            }

            while (true)
            {
                SkipWhitespace();
                if (_pos >= _text.Length)
                {
                    throw Error("no root element");
                }

                if (StartsWith("<?"))
                {
                    SkipPast("?>");
                }
                else if (StartsWith("<!--"))
                {
                    SkipPast("-->");
                }
                else if (StartsWith("<!DOCTYPE"))
                {
                    SkipDoctype();
                }
                else if (_text[_pos] == '<')
                {
                    return ParseElement(wantValue: false, parentIsItemGroup: false);
                }
                else
                {
                    throw Error("unexpected content before the root element");
                }
            }
        }

        private readonly bool StartsWith(string s) => _text.AsSpan(_pos).StartsWith(s, StringComparison.Ordinal);

        private void SkipWhitespace()
        {
            while (_pos < _text.Length && _text[_pos] is ' ' or '\t' or '\r' or '\n')
            {
                _pos++;
            }
        }

        private void SkipPast(string terminator)
        {
            int i = _text.AsSpan(_pos).IndexOf(terminator, StringComparison.Ordinal);
            if (i < 0)
            {
                throw Error($"missing '{terminator}'");
            }

            _pos += i + terminator.Length;
        }

        private void SkipDoctype()
        {
            int depth = 0;
            while (_pos < _text.Length)
            {
                char c = _text[_pos++];
                if (c == '[')
                {
                    depth++;
                }
                else if (c == ']')
                {
                    depth--;
                }
                else if (c == '>' && depth == 0)
                {
                    return;
                }
            }

            throw Error("unterminated DOCTYPE");
        }

        private string ReadName()
        {
            int len = _text.AsSpan(_pos).IndexOfAny(s_nameEnd);
            if (len <= 0)
            {
                throw Error("expected a name");
            }

            string name = _text.Substring(_pos, len);
            _pos += len;
            return name;
        }

        private static string LocalName(string qname)
        {
            int c = qname.IndexOf(':');
            return c < 0 ? qname : qname[(c + 1)..];
        }

        private Element ParseElement(bool wantValue, bool parentIsItemGroup)
        {
            _pos++; // '<'
            string name = LocalName(ReadName());
            List<KeyValuePair<string, string>>? attrs = null;
            bool selfClosing = false;
            while (true)
            {
                SkipWhitespace();
                if (_pos >= _text.Length)
                {
                    throw Error($"unterminated start tag <{name}>");
                }

                char c = _text[_pos];
                if (c == '/')
                {
                    if (_pos + 1 >= _text.Length || _text[_pos + 1] != '>')
                    {
                        throw Error("expected '/>'");
                    }

                    _pos += 2;
                    selfClosing = true;
                    break;
                }

                if (c == '>')
                {
                    _pos++;
                    break;
                }

                string attrName = ReadName();
                SkipWhitespace();
                if (_pos >= _text.Length || _text[_pos] != '=')
                {
                    throw Error($"expected '=' after attribute {attrName}");
                }

                _pos++;
                SkipWhitespace();
                if (_pos >= _text.Length || _text[_pos] is not ('"' or '\''))
                {
                    throw Error("expected a quoted attribute value");
                }

                char q = _text[_pos++];
                int end = _text.IndexOf(q, _pos);
                if (end < 0)
                {
                    throw Error("unterminated attribute value");
                }

                ReadOnlySpan<char> raw = _text.AsSpan(_pos, end - _pos);
                _pos = end + 1;

                // Namespace declarations and namespaced attributes are not MSBuild attributes.
                if (attrName == "xmlns" || attrName.Contains(':'))
                {
                    continue;
                }

                (attrs ??= new List<KeyValuePair<string, string>>(4)).Add(new(attrName, DecodeAttribute(raw)));
            }

            KeyValuePair<string, string>[] attrArray = attrs is null ? [] : [.. attrs];
            if (selfClosing)
            {
                return new Element(name, attrArray, [], string.Empty);
            }

            bool isGroup = name == "PropertyGroup";
            bool isItemGroup = name is "ItemGroup" or "ItemDefinitionGroup";
            bool childWantsValue = isGroup || (!isItemGroup && parentIsItemGroup);

            List<Element>? children = null;
            int contentStart = _pos;
            var text = new ValueStringBuilder(stackalloc char[128]);
            try
            {
                while (true)
                {
                    int lt = _text.IndexOf('<', _pos);
                    if (lt < 0)
                    {
                        throw Error($"missing end tag for <{name}>");
                    }

                    if (wantValue && lt > _pos)
                    {
                        AppendText(ref text, _text.AsSpan(_pos, lt - _pos));
                    }

                    _pos = lt;
                    if (StartsWith("</"))
                    {
                        int contentEnd = _pos;
                        _pos += 2;
                        string endName = LocalName(ReadName());
                        if (endName != name)
                        {
                            throw Error($"end tag </{endName}> does not match <{name}>");
                        }

                        SkipWhitespace();
                        if (_pos >= _text.Length || _text[_pos] != '>')
                        {
                            throw Error("expected '>'");
                        }

                        _pos++;
                        string value = string.Empty;
                        if (wantValue)
                        {
                            value = children is not null ? _text[contentStart..contentEnd] : text.AsSpan().ToString();
                        }

                        return new Element(name, attrArray, children is null ? [] : [.. children], value);
                    }

                    if (StartsWith("<!--"))
                    {
                        SkipPast("-->");
                    }
                    else if (StartsWith("<![CDATA["))
                    {
                        int start = _pos + 9;
                        SkipPast("]]>");
                        if (wantValue)
                        {
                            AppendNormalizedNewlines(ref text, _text.AsSpan(start, _pos - 3 - start));
                        }
                    }
                    else if (StartsWith("<?"))
                    {
                        SkipPast("?>");
                    }
                    else
                    {
                        (children ??= new List<Element>()).Add(ParseElement(childWantsValue, isItemGroup));
                    }
                }
            }
            finally
            {
                text.Dispose();
            }
        }

        private readonly void AppendText(ref ValueStringBuilder sb, ReadOnlySpan<char> raw)
        {
            while (true)
            {
                int i = raw.IndexOfAny(s_textSpecial);
                if (i < 0)
                {
                    sb.Append(raw);
                    return;
                }

                sb.Append(raw[..i]);
                if (raw[i] == '\r')
                {
                    sb.Append('\n');
                    raw = raw[(i + 1)..];
                    if (!raw.IsEmpty && raw[0] == '\n')
                    {
                        raw = raw[1..];
                    }

                    continue;
                }

                raw = raw[i..];
                int semi = raw.IndexOf(';');
                if (semi < 0)
                {
                    throw Error("unterminated entity reference");
                }

                AppendEntity(ref sb, raw[1..semi]);
                raw = raw[(semi + 1)..];
            }
        }

        private static void AppendNormalizedNewlines(ref ValueStringBuilder sb, ReadOnlySpan<char> raw)
        {
            for (int i = 0; i < raw.Length; i++)
            {
                char c = raw[i];
                if (c == '\r')
                {
                    sb.Append('\n');
                    if (i + 1 < raw.Length && raw[i + 1] == '\n')
                    {
                        i++;
                    }
                }
                else
                {
                    sb.Append(c);
                }
            }
        }

        private readonly void AppendEntity(ref ValueStringBuilder sb, ReadOnlySpan<char> entity)
        {
            switch (entity)
            {
                case "lt": sb.Append('<'); return;
                case "gt": sb.Append('>'); return;
                case "amp": sb.Append('&'); return;
                case "apos": sb.Append('\''); return;
                case "quot": sb.Append('"'); return;
            }

            if (entity.Length > 1 && entity[0] == '#')
            {
                bool hex = entity[1] is 'x' or 'X';
                ReadOnlySpan<char> digits = hex ? entity[2..] : entity[1..];
                if (int.TryParse(digits, hex ? System.Globalization.NumberStyles.AllowHexSpecifier : System.Globalization.NumberStyles.None, null, out int cp)
                    && Rune.IsValid(cp))
                {
                    Span<char> buf = stackalloc char[2];
                    int n = new Rune(cp).EncodeToUtf16(buf);
                    sb.Append(buf[..n]);
                    return;
                }
            }

            throw Error($"unknown entity '&{entity};'");
        }

        /// <summary>Entity decoding plus XML attribute-value normalization (tabs/newlines become spaces).</summary>
        private readonly string DecodeAttribute(ReadOnlySpan<char> raw)
        {
            if (raw.IndexOfAny("&\r\n\t") < 0)
            {
                return raw.ToString();
            }

            var sb = new ValueStringBuilder(stackalloc char[256]);
            for (int i = 0; i < raw.Length; i++)
            {
                char c = raw[i];
                switch (c)
                {
                    case '\r':
                        sb.Append(' ');
                        if (i + 1 < raw.Length && raw[i + 1] == '\n')
                        {
                            i++;
                        }

                        break;
                    case '\n' or '\t':
                        sb.Append(' ');
                        break;
                    case '&':
                        int semi = raw[i..].IndexOf(';');
                        if (semi < 0)
                        {
                            throw Error("unterminated entity reference");
                        }

                        AppendEntity(ref sb, raw.Slice(i + 1, semi - 1));
                        i += semi;
                        break;
                    default:
                        sb.Append(c);
                        break;
                }
            }

            return sb.ToString();
        }
    }
}

internal static class EvalExceptionExtensions
{
    public static EvalException WithFile(this EvalException e, string file)
    {
        e.AttachFile(file);
        return e;
    }
}
