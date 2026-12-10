using System.Diagnostics;

namespace StaticGraph;

/// <summary>
/// Pass 3: lazily applies the item operations of a type. Sound because properties never depend on items, and an item
/// operation only observes other item types as of its own position, which <see cref="ItemsUntil"/> reproduces.
/// </summary>
internal sealed class ItemPass(EvalState st)
{
    private readonly Dictionary<int, bool> _groupCache = [];

    private sealed class AtOp(ItemPass pass, int limit) : IItemLookup
    {
        public IReadOnlyList<Item> ItemsOf(string itemType) => pass.ItemsUntil(itemType, limit);
    }

    /// <summary>Splits an (escaped, property-expanded) include into fragments, keeping <c>@(...)</c> expressions intact.</summary>
    private static List<string> SplitFragments(string s)
    {
        List<string> parts = Expander.SplitTopLevel(s, ';');
        var output = new List<string>(parts.Count);
        foreach (string p in parts)
        {
            string t = p.Trim();
            if (t.Length > 0)
            {
                output.Add(t);
            }
        }

        return output;
    }

    private static string? WholeItemExpression(string frag)
    {
        if (frag.StartsWith("@(", StringComparison.Ordinal) && frag[^1] == ')' && Expander.FindCloseParen(frag, 1) == frag.Length - 1)
        {
            return frag[2..^1];
        }

        return null;
    }

    public List<Item> ItemsUntil(string itemType, int limit)
    {
        if (!st.OpsByType.TryGetValue(itemType, out List<int>? ops))
        {
            return [];
        }

        // Number of this type's operations positioned before `limit`.
        int n = ops.BinarySearch(limit);
        n = n < 0 ? ~n : n;
        if (n == 0)
        {
            return [];
        }

        List<Item> list;
        int start = 0;
        lock (st.ItemsCache)
        {
            if (st.ItemsCache.TryGetValue((itemType, n), out List<Item>? cached))
            {
                return cached;
            }

            list = [];
            for (int m = n - 1; m >= 1; m--)
            {
                if (st.ItemsCache.TryGetValue((itemType, m), out List<Item>? prefix))
                {
                    list = [.. prefix];
                    start = m;
                    break;
                }
            }
        }

        for (int k = start; k < n; k++)
        {
            ApplyOp(ops[k], ref list);
        }

        lock (st.ItemsCache)
        {
            st.ItemsCache[(itemType, n)] = list;
        }

        return list;
    }

    private Expander CreateExpander(ItemOp op, AtOp lookup) => new(st.Props, op.File, st.ProjectDir, lookup, st.Env);

    private bool GroupCondition(ItemOp op)
    {
        string cond = op.Group.Condition;
        if (string.IsNullOrWhiteSpace(cond))
        {
            return true;
        }

        if (_groupCache.TryGetValue(op.GroupStart, out bool v))
        {
            return v;
        }

        v = Condition.Evaluate(CreateExpander(op, new AtOp(this, op.GroupStart)), st.ProjectDir, cond);
        _groupCache[op.GroupStart] = v;
        return v;
    }

    private SpecSet Matchers(in Expander e, string spec)
    {
        string expanded = e.ExpandProps(spec);
        var output = new SpecSet();
        foreach (string frag in SplitFragments(expanded))
        {
            if (WholeItemExpression(frag) is { } body)
            {
                foreach (ItemValue v in e.EvalItemExpression(body).Values)
                {
                    output.Add(SpecMatcher.Create(st.ProjectDir, Escaping.Unescape(v.Value)));
                }
            }
            else
            {
                output.Add(SpecMatcher.Create(st.ProjectDir, Escaping.Unescape(frag)));
            }
        }

        return output;
    }

    private void ApplyOp(int i, ref List<Item> list)
    {
        ItemOp op = st.ItemOps[i];
        try
        {
            ApplyOpCore(op, i, ref list);
        }
        catch (EvalException e) when (e.AttachFile(op.File.Path))
        {
            throw;
        }
    }

    private void ApplyOpCore(ItemOp op, int i, ref List<Item> list)
    {
        Element el = op.El;
        string ty = el.Name;
        Expander e = CreateExpander(op, new AtOp(this, i));
        string projectDir = st.ProjectDir;

        if (!GroupCondition(op))
        {
            return;
        }

        string cond = el.Condition;
        bool perItemCondition = Expander.HasBareMetadata(cond);
        if (!perItemCondition && !Condition.Evaluate(e, projectDir, cond))
        {
            return;
        }

        if (el.Attr("Include") is { } include)
        {
            if (perItemCondition)
            {
                throw EvalException.Invalid($"Item metadata references are not allowed in the condition of <{ty} Include=...> outside targets");
            }

            MetadataList? defaults = st.Defs.GetValueOrDefault(ty);
            string expanded = e.ExpandProps(include);

            // Excludes are computed up front so that globs never walk into fully excluded directories.
            string? excludeKey = null;
            SpecSet excludes;
            List<SpecMatcher> prune = [];
            if (el.Attr("Exclude") is { } exclude)
            {
                string expandedExclude = e.ExpandProps(exclude);
                // Without item references, the expanded text fully determines the excludes, so excluded glob results
                // can be shared across evaluations.
                if (!expandedExclude.Contains("@(", StringComparison.Ordinal))
                {
                    excludeKey = expandedExclude;
                }

                foreach (string f in SplitFragments(expandedExclude))
                {
                    if (WholeItemExpression(f) is null && SpecMatcher.DirPrefix(projectDir, Escaping.Unescape(f)) is { } m)
                    {
                        prune.Add(m);
                    }
                }

                excludes = Matchers(e, exclude);
            }
            else
            {
                excludeKey = string.Empty;
                excludes = new SpecSet();
            }

            var newItems = new List<Item>();
            // Whether each new item still needs the Exclude filter (glob results may come pre-filtered).
            var needsExclude = new List<bool>();
            foreach (string frag in SplitFragments(expanded))
            {
                if (WholeItemExpression(frag) is { } body)
                {
                    foreach (ItemValue v in e.EvalItemExpression(body).Values)
                    {
                        var it = new Item(v.Value, op.File.Path, projectDir, defaults);
                        if (v.Source is { } src)
                        {
                            MetadataList md = src.Defaults is null ? [] : new MetadataList(src.Defaults);
                            if (src.Metadata is not null)
                            {
                                foreach (KeyValuePair<string, string> kv in src.Metadata)
                                {
                                    md.RemoveAll(x => Ci.Eq(x.Key, kv.Key));
                                    md.Add(kv);
                                }
                            }

                            it.Metadata = md;
                            // Built-in RecursiveDir travels with items copied from other items.
                            it.RecursiveDir = src.RecursiveDir;
                        }

                        newItems.Add(it);
                        needsExclude.Add(true);
                    }
                }
                else if (Escaping.HasWildcards(frag))
                {
                    string pattern = Escaping.Unescape(frag);
                    GlobMatch[] matches = excludeKey is not null
                        ? Glob.ExpandExcluding(projectDir, pattern, prune, excludes, excludeKey)
                        : Glob.ExpandPruned(projectDir, pattern, prune);
                    foreach (GlobMatch g in matches)
                    {
                        newItems.Add(new Item(Escaping.Escape(g.Include), op.File.Path, projectDir, defaults) { RecursiveDir = g.RecursiveDir });
                        needsExclude.Add(excludeKey is null);
                    }
                }
                else
                {
                    newItems.Add(new Item(frag, op.File.Path, projectDir, defaults));
                    needsExclude.Add(true);
                }
            }

            if (!excludes.IsEmpty)
            {
                int w = 0;
                for (int k = 0; k < newItems.Count; k++)
                {
                    if (!needsExclude[k] || !excludes.Matches(newItems[k].FullPath))
                    {
                        newItems[w++] = newItems[k];
                    }
                }

                newItems.RemoveRange(w, newItems.Count - w);
            }

            ApplyMetadata(e, ty, el, newItems);
            list.AddRange(newItems);
            return;
        }

        if (el.Attr("Remove") is { } remove)
        {
            if (el.HasAttr("MatchOnMetadata"))
            {
                throw EvalException.Unsupported("Item Remove with MatchOnMetadata is not supported by the native evaluator");
            }

            SpecSet ms = Matchers(e, remove);
            list.RemoveAll(it => ms.Matches(it.FullPath));
            return;
        }

        if (el.Attr("Update") is { } update)
        {
            SpecSet ms = Matchers(e, update);
            var matched = new List<int>();
            for (int idx = 0; idx < list.Count; idx++)
            {
                Item it = list[idx];
                if (ms.Matches(it.FullPath))
                {
                    if (perItemCondition && !Condition.Evaluate(e.WithItem(ty, it), projectDir, cond))
                    {
                        continue;
                    }

                    matched.Add(idx);
                }
            }

            if (matched.Count == 0)
            {
                return;
            }

            var subset = new List<Item>(matched.Count);
            foreach (int k in matched)
            {
                subset.Add(list[k].Copy());
            }

            ApplyMetadata(e, ty, el, subset);
            for (int k = 0; k < matched.Count; k++)
            {
                list[matched[k]] = subset[k];
            }

            return;
        }

        throw EvalException.Invalid($"The <{ty}> item element requires an Include, Remove or Update attribute.");
    }

    private void ApplyMetadata(in Expander e, string ty, Element el, List<Item> items)
    {
        if (items.Count == 0)
        {
            return;
        }

        foreach ((string name, string value, string cond) in EvalState.MetadataOf(el))
        {
            bool perItem = value.Contains("%(", StringComparison.Ordinal) || value.Contains("@(", StringComparison.Ordinal) || cond.Contains("%(", StringComparison.Ordinal);
            if (!perItem)
            {
                if (cond.Length > 0 && !Condition.Evaluate(e, st.ProjectDir, cond))
                {
                    continue;
                }

                string v = e.ExpandAll(value);
                foreach (Item it in items)
                {
                    it.SetMetadata(name, v);
                }

                continue;
            }

            foreach (Item it in items)
            {
                Expander ie = e.WithItem(ty, it);
                if (cond.Length > 0 && !Condition.Evaluate(ie, st.ProjectDir, cond))
                {
                    continue;
                }

                it.SetMetadata(name, ie.ExpandAll(value));
            }
        }
    }
}
