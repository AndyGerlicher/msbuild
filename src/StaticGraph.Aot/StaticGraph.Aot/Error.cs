namespace StaticGraph;

/// <summary>
/// Category of failure. <see cref="Unsupported"/> means "this prototype does not implement a construct MSBuild
/// supports", so callers should fall back to MSBuild rather than treat it as a user error.
/// </summary>
public enum ErrorKind
{
    Unsupported,
    InvalidProject,
    CircularDependency,
    InvalidRequest,
    Internal,
}

public sealed class EvalException(ErrorKind kind, string message) : Exception(message)
{
    public ErrorKind Kind { get; } = kind;

    public string? File { get; private set; }

    public static EvalException Unsupported(string message) => new(ErrorKind.Unsupported, message);

    public static EvalException Invalid(string message) => new(ErrorKind.InvalidProject, message);

    /// <summary>
    /// Exception filter helper: attaches <paramref name="file"/> if no (inner) file is set yet and never catches.
    /// Used as <c>catch (EvalException e) when (e.AttachFile(path))</c> so errors unwind once.
    /// </summary>
    public bool AttachFile(string file)
    {
        File ??= file;
        return false;
    }

    public override string ToString() => File is null ? $"{Kind}: {Message}" : $"{Kind}: {Message} ({File})";
}
