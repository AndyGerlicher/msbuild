using System.Buffers;
using System.Runtime.CompilerServices;

namespace StaticGraph;

/// <summary>Stack-first, ArrayPool-backed string builder for expansion hot paths.</summary>
internal ref struct ValueStringBuilder
{
    private char[]? _rented;
    private Span<char> _chars;
    private int _pos;

    public ValueStringBuilder(Span<char> initial)
    {
        _rented = null;
        _chars = initial;
        _pos = 0;
    }

    public readonly int Length => _pos;

    public readonly ReadOnlySpan<char> AsSpan() => _chars[.._pos];

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    public void Append(char c)
    {
        if ((uint)_pos < (uint)_chars.Length)
        {
            _chars[_pos++] = c;
        }
        else
        {
            Grow(1);
            _chars[_pos++] = c;
        }
    }

    [MethodImpl(MethodImplOptions.AggressiveInlining)]
    public void Append(scoped ReadOnlySpan<char> s)
    {
        if (_pos > _chars.Length - s.Length)
        {
            Grow(s.Length);
        }

        s.CopyTo(_chars[_pos..]);
        _pos += s.Length;
    }

    public void Append(string? s) => Append(s.AsSpan());

    private void Grow(int additional)
    {
        char[] next = ArrayPool<char>.Shared.Rent(Math.Max(_pos + additional, _chars.Length * 2));
        _chars[.._pos].CopyTo(next);
        char[]? old = _rented;
        _chars = _rented = next;
        if (old is not null)
        {
            ArrayPool<char>.Shared.Return(old);
        }
    }

    public override string ToString()
    {
        string s = _chars[.._pos].ToString();
        Dispose();
        return s;
    }

    public void Dispose()
    {
        char[]? r = _rented;
        this = default;
        if (r is not null)
        {
            ArrayPool<char>.Shared.Return(r);
        }
    }
}
