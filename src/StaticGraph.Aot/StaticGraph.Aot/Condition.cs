using System.Globalization;

namespace StaticGraph;

/// <summary>
/// MSBuild condition grammar and evaluation (semantics of Microsoft.Build.Evaluation.Parser/ConditionEvaluator):
///   expr := and ('or' and)*; and := unary ('and' unary)*; unary := '!' unary | cmp; cmp := factor (relop factor)?
///   factor := '(' expr ')' | func '(' args ')' | 'string' | $(..) | @(..) | %(..) | number | word
/// </summary>
internal static class Condition
{
    private enum TokKind : byte
    {
        LParen,
        RParen,
        Comma,
        Not,
        And,
        Or,
        Op,
        Str,
        Expr,
        Func,
    }

    public enum RelOp : byte
    {
        Eq,
        Ne,
        Lt,
        Gt,
        Le,
        Ge,
    }

    private readonly record struct Tok(TokKind Kind, string? Text = null, RelOp Op = RelOp.Eq);

    public abstract class Node;

    private sealed class OrNode(Node a, Node b) : Node
    {
        public readonly Node A = a, B = b;
    }

    private sealed class AndNode(Node a, Node b) : Node
    {
        public readonly Node A = a, B = b;
    }

    private sealed class NotNode(Node a) : Node
    {
        public readonly Node A = a;
    }

    private sealed class CmpNode(RelOp op, Node a, Node b) : Node
    {
        public readonly RelOp Op = op;
        public readonly Node A = a, B = b;
    }

    private sealed class FuncNode(string name, Node[] args) : Node
    {
        public readonly string Name = name;
        public readonly Node[] Args = args;
    }

    private sealed class LeafNode(string text) : Node
    {
        public readonly string Text = text;

        /// <summary>Leaf text without any expressions: its expansion is itself (unescaped).</summary>
        public readonly string? Literal = text.AsSpan().ContainsAny('$', '@', '%') ? null : text;
    }

    private static EvalException Err(string cond, string msg) => EvalException.Invalid($"Invalid condition \"{cond}\": {msg}");

    private static List<Tok> Tokenize(string cond)
    {
        var toks = new List<Tok>();
        int i = 0;
        while (i < cond.Length)
        {
            char c = cond[i];
            char next = i + 1 < cond.Length ? cond[i + 1] : '\0';
            switch (c)
            {
                case ' ' or '\t' or '\r' or '\n':
                    i++;
                    continue;
                case '(':
                    toks.Add(new Tok(TokKind.LParen));
                    i++;
                    continue;
                case ')':
                    toks.Add(new Tok(TokKind.RParen));
                    i++;
                    continue;
                case ',':
                    toks.Add(new Tok(TokKind.Comma));
                    i++;
                    continue;
                case '!' when next == '=':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Ne));
                    i += 2;
                    continue;
                case '!':
                    toks.Add(new Tok(TokKind.Not));
                    i++;
                    continue;
                case '=' when next == '=':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Eq));
                    i += 2;
                    continue;
                case '<' when next == '=':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Le));
                    i += 2;
                    continue;
                case '>' when next == '=':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Ge));
                    i += 2;
                    continue;
                case '<':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Lt));
                    i++;
                    continue;
                case '>':
                    toks.Add(new Tok(TokKind.Op, Op: RelOp.Gt));
                    i++;
                    continue;
                case '\'' or '"' or '`':
                    {
                        // Like MSBuild's scanner, item lists inside strings are skipped whole, since transforms and
                        // separators contain quotes of their own: '@(X->'%(Y)', ';')'.
                        int j = i + 1;
                        while (true)
                        {
                            if (j >= cond.Length)
                            {
                                throw Err(cond, "unterminated string");
                            }

                            char q = cond[j];
                            if (q == c)
                            {
                                break;
                            }

                            if (q == '@' && j + 1 < cond.Length && cond[j + 1] == '(')
                            {
                                int close = Expander.FindCloseParen(cond, j + 1);
                                if (close < 0)
                                {
                                    throw Err(cond, "unbalanced parentheses");
                                }

                                j = close + 1;
                            }
                            else
                            {
                                j++;
                            }
                        }

                        toks.Add(new Tok(TokKind.Str, cond[(i + 1)..j]));
                        i = j + 1;
                        continue;
                    }

                case '$' or '@' or '%' when next == '(':
                    {
                        int close = Expander.FindCloseParen(cond, i + 1);
                        if (close < 0)
                        {
                            throw Err(cond, "unbalanced parentheses");
                        }

                        toks.Add(new Tok(TokKind.Expr, cond[i..(close + 1)]));
                        i = close + 1;
                        continue;
                    }
            }

            if (char.IsAsciiDigit(c) || c is '-' or '+' or '.')
            {
                int start = i++;
                while (i < cond.Length && (char.IsAsciiLetterOrDigit(cond[i]) || cond[i] == '.'))
                {
                    i++;
                }

                toks.Add(new Tok(TokKind.Expr, cond[start..i]));
            }
            else if (char.IsAsciiLetter(c) || c == '_')
            {
                int start = i;
                while (i < cond.Length && (char.IsAsciiLetterOrDigit(cond[i]) || cond[i] is '_' or '.' or '-'))
                {
                    i++;
                }

                string word = cond[start..i];
                int j = i;
                while (j < cond.Length && cond[j] == ' ')
                {
                    j++;
                }

                if (word.Equals("and", StringComparison.OrdinalIgnoreCase))
                {
                    toks.Add(new Tok(TokKind.And));
                }
                else if (word.Equals("or", StringComparison.OrdinalIgnoreCase))
                {
                    toks.Add(new Tok(TokKind.Or));
                }
                else if (j < cond.Length && cond[j] == '(')
                {
                    toks.Add(new Tok(TokKind.Func, word));
                }
                else
                {
                    toks.Add(new Tok(TokKind.Expr, word));
                }
            }
            else
            {
                throw Err(cond, $"unexpected character '{c}'");
            }
        }

        return toks;
    }

    private sealed class Parser(List<Tok> toks, string cond)
    {
        public int Pos;

        private TokKind? Peek => Pos < toks.Count ? toks[Pos].Kind : null;

        public Node Expr()
        {
            Node left = And();
            while (Peek == TokKind.Or)
            {
                Pos++;
                left = new OrNode(left, And());
            }

            return left;
        }

        private Node And()
        {
            Node left = Unary();
            while (Peek == TokKind.And)
            {
                Pos++;
                left = new AndNode(left, Unary());
            }

            return left;
        }

        private Node Unary()
        {
            if (Peek == TokKind.Not)
            {
                Pos++;
                return new NotNode(Unary());
            }

            Node left = Factor();
            if (Peek == TokKind.Op)
            {
                RelOp op = toks[Pos++].Op;
                return new CmpNode(op, left, Factor());
            }

            return left;
        }

        private Node Factor()
        {
            if (Pos >= toks.Count)
            {
                throw Err(cond, "unexpected end");
            }

            Tok tok = toks[Pos++];
            switch (tok.Kind)
            {
                case TokKind.LParen:
                    {
                        Node e = Expr();
                        if (Peek != TokKind.RParen)
                        {
                            throw Err(cond, "expected ')'");
                        }

                        Pos++;
                        return e;
                    }

                case TokKind.Func:
                    {
                        if (Peek != TokKind.LParen)
                        {
                            throw Err(cond, "expected '('");
                        }

                        Pos++;
                        var args = new List<Node>();
                        if (Peek != TokKind.RParen)
                        {
                            while (true)
                            {
                                args.Add(Factor());
                                if (Peek == TokKind.Comma)
                                {
                                    Pos++;
                                }
                                else if (Peek == TokKind.RParen)
                                {
                                    break;
                                }
                                else
                                {
                                    throw Err(cond, "expected ',' or ')'");
                                }
                            }
                        }

                        Pos++;
                        return new FuncNode(tok.Text!, [.. args]);
                    }

                case TokKind.Str or TokKind.Expr:
                    return new LeafNode(tok.Text!);
                default:
                    throw Err(cond, "unexpected token");
            }
        }
    }

    private static Node Parse(string cond)
    {
        List<Tok> toks = Tokenize(cond);
        var p = new Parser(toks, cond);
        Node node = p.Expr();
        if (p.Pos != toks.Count)
        {
            throw Err(cond, "unexpected trailing tokens");
        }

        return node;
    }

    /// <summary><c>ConversionUtilities.TryConvertDecimalOrHexToDouble</c>.</summary>
    private static bool TryNumber(string s, out double v)
    {
        ReadOnlySpan<char> t = s.AsSpan().Trim();
        if (t.Length > 2 && t[0] == '0' && t[1] is 'x' or 'X')
        {
            bool ok = long.TryParse(t[2..], NumberStyles.AllowHexSpecifier, CultureInfo.InvariantCulture, out long l);
            v = l;
            return ok;
        }

        v = 0;
        if (t.IsEmpty || t.IndexOfAnyExcept("0123456789.-+") >= 0)
        {
            return false;
        }

        return double.TryParse(t, NumberStyles.AllowLeadingSign | NumberStyles.AllowDecimalPoint, CultureInfo.InvariantCulture, out v);
    }

    private static bool? ToBool(string s)
    {
        ReadOnlySpan<char> t = s.AsSpan().Trim();
        if (t.Length is < 2 or > 6)
        {
            return null;
        }

        Span<char> l = stackalloc char[t.Length];
        t.ToLowerInvariant(l);
        return l switch
        {
            "true" or "on" or "yes" or "!false" or "!off" or "!no" => true,
            "false" or "off" or "no" or "!true" or "!on" or "!yes" => false,
            _ => null,
        };
    }

    private static readonly bool s_noCache = Environment.GetEnvironmentVariable("MSBUILD_GRAPH_AOT_NO_CONDITION_CACHE") == "1";

    public static bool Evaluate(in Expander expander, string directory, string cond)
    {
        if (string.IsNullOrWhiteSpace(cond))
        {
            return true;
        }

        string trimmed = cond.Trim();
        if (s_noCache || !expander.Env.Conditions.TryGetValue(trimmed, out Node? node))
        {
            node = Parse(trimmed);
            if (!s_noCache)
            {
                expander.Env.Conditions.TryAdd(trimmed, node);
            }
        }

        return new Evaluator(expander, directory, cond).Bool(node);
    }

    private readonly ref struct Evaluator(in Expander expander, string directory, string cond)
    {
        private readonly Expander _e = expander;

        private string Expand(LeafNode leaf) => leaf.Literal ?? Escaping.Unescape(_e.ExpandAll(leaf.Text));

        public bool Bool(Node n)
        {
            switch (n)
            {
                case OrNode o: return Bool(o.A) || Bool(o.B);
                case AndNode a: return Bool(a.A) && Bool(a.B);
                case NotNode x: return !Bool(x.A);
                case CmpNode c: return Compare(c.Op, Str(c.A), Str(c.B));
                case FuncNode f: return Func(f);
                case LeafNode leaf:
                    {
                        string v = Expand(leaf);
                        return ToBool(v) ?? throw EvalException.Invalid($"Specified condition \"{cond}\" evaluates to \"{v}\" instead of a boolean.");
                    }

                default: throw new InvalidOperationException();
            }
        }

        private string Str(Node n) => n is LeafNode leaf ? Expand(leaf) : Bool(n) ? "true" : "false";

        private bool Func(FuncNode f)
        {
            switch (f.Name.ToLowerInvariant())
            {
                case "exists":
                    {
                        // The argument expands to a ';'-separated file list: true only if non-empty and everything exists.
                        if (f.Args.Length == 0)
                        {
                            throw EvalException.Invalid($"Missing argument in \"{cond}\"");
                        }

                        string escaped = f.Args[0] is LeafNode leaf ? _e.ExpandAll(leaf.Text) : Str(f.Args[0]);
                        bool any = false;
                        foreach (Range r in escaped.AsSpan().Split(';'))
                        {
                            ReadOnlySpan<char> p = escaped.AsSpan(r).Trim();
                            if (p.IsEmpty)
                            {
                                continue;
                            }

                            any = true;
                            string full = Paths.FullPath(directory, Paths.FixSeparators(Escaping.Unescape(p.ToString())));
                            if (!(Paths.FileExists(full) || Paths.DirExists(full)))
                            {
                                return false;
                            }
                        }

                        return any;
                    }

                case "hastrailingslash":
                    {
                        if (f.Args.Length == 0)
                        {
                            throw EvalException.Invalid($"Missing argument in \"{cond}\"");
                        }

                        string s = Str(f.Args[0]);
                        return s.Length > 0 && s[^1] is '/' or '\\';
                    }

                default:
                    throw EvalException.Invalid($"Unknown condition function \"{f.Name}\" in \"{cond}\"");
            }
        }

        private bool Compare(RelOp op, string l, string r)
        {
            bool ln = TryNumber(l, out double a), rn = TryNumber(r, out double b);
            if (op is RelOp.Eq or RelOp.Ne)
            {
                bool eq;
                if (ln && rn)
                {
                    eq = a == b;
                }
                else if (ToBool(l) is bool x && ToBool(r) is bool y)
                {
                    eq = x == y;
                }
                else
                {
                    eq = Ci.Eq(l, r);
                }

                return op == RelOp.Eq ? eq : !eq;
            }

            int ord;
            if (ln && rn)
            {
                ord = a.CompareTo(b);
            }
            else if (Functions.ParseSystemVersion(l) is { } va && Functions.ParseSystemVersion(r) is { } vb)
            {
                ord = Functions.CompareVersions(va, vb);
            }
            else
            {
                throw EvalException.Invalid($"A numeric comparison was attempted on \"{l}\" / \"{r}\" that do not evaluate to numbers in condition \"{cond}\".");
            }

            return op switch
            {
                RelOp.Lt => ord < 0,
                RelOp.Gt => ord > 0,
                RelOp.Le => ord <= 0,
                _ => ord >= 0,
            };
        }
    }
}
