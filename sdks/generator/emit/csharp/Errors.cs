#nullable enable

using System.Text.Json;
using System.Text.Json.Serialization;
using Ish.Harness;
using Ish.Harness.Native;

namespace Ish.Harness.Errors;

/// <summary>The one error of the SDK: Rust's message verbatim, its stable code, and its details (a JSON object). Every class of the catalogue extends it.</summary>
public class IshException : Exception
{
    /// <summary>An error with a message, a code (null for an error that does not come from Rust), details and the host error that caused it.</summary>
    public IshException(string message, string? code, IReadOnlyDictionary<string, JsonElement> details, Exception? cause)
        : base(message, cause)
    {
        Code = code;
        Details = details;
    }

    /// <summary>The stable machine code (null when the error does not come from Rust).</summary>
    public string? Code { get; }

    /// <summary>The details object as Rust sent it (empty when it sent none). An error class that documents its details has a typed `Details` of its own.</summary>
    public IReadOnlyDictionary<string, JsonElement> Details { get; }

    /// <summary>The catalogue type of the error's code (ApprovalRequired); "Ish" for the base error (a code the catalogue does not know).</summary>
    public virtual string Type => "Ish";

    /// <summary>The text the error prints: Rust's message, as in every SDK.</summary>
    public override string ToString() => Message;

    /// <summary>The typed details of this error: Rust reads them (`ish_ffi_error_details`); null when it gives none.</summary>
    internal T? ErrorDetailsAs<T>() where T : class => Runtime.ErrorDetails<T>(Code, Details);
}

internal static class ErrorTable
{
    private static readonly IReadOnlyDictionary<string, JsonElement> NoDetails = new Dictionary<string, JsonElement>();

    private delegate IshException Build(string code, string message, IReadOnlyDictionary<string, JsonElement> details, Exception? cause);

    /// <summary>The class the catalogue gives each stable code.</summary>
    private static readonly IReadOnlyDictionary<string, Build> Classes = new Dictionary<string, Build>
    {
%%arms%%    };

    /// <summary>The error of a stable code, in the class the catalogue gives it (every code of the catalogue has one; there is no fallback class).</summary>
    internal static IshException Create(string code, string message, IReadOnlyDictionary<string, JsonElement>? details, Exception? cause) =>
        Classes[code](code, message, details ?? NoDetails, cause);

    /// <summary>Whether the catalogue has a class for the code.</summary>
    internal static bool Has(string? code) => code is not null && Classes.ContainsKey(code);

    /// <summary>Throws an error already built (a throw that is an expression).</summary>
    internal static T Raise<T>(IshException error) => throw error;

    /// <summary>The typed error of a failure envelope; when the call failed because of a host request, that request's host error is the cause.</summary>
    internal static IshException FromEnvelope(Envelope envelope, Session? session) =>
        Has(envelope.Code)
            ? Create(envelope.Code!, envelope.Error!, envelope.Details, session?.Failure(envelope.Details))
            : new IshException(envelope.Error!, envelope.Code, envelope.Details!, session?.Failure(envelope.Details));
}

/// <summary>The failures the SDK raises itself: Rust builds each one (`ish_ffi_host_error`: the catalogue's code and message with the details
/// filled in); the host library's own text is only the cause. The codes of `LoaderMessages` are worded here from the catalogue's message, never by
/// asking the library: the lookup's, raised before the library is loaded, and the two a library cannot word about itself (native_null, envelope_malformed).</summary>
internal static class HostErrors
{
    /// <summary>The message of each failure the SDK words itself (`{name}` is a details member).</summary>
    private static readonly IReadOnlyDictionary<string, string> LoaderMessages = new Dictionary<string, string>
    {
%%host%%    };

    internal static IshException Make(string code, Exception? cause, params (string Name, object Value)[] details)
    {
        var members = details.ToDictionary(member => member.Name, member => member.Value);
        return LoaderMessages.TryGetValue(code, out var text) && (System.Threading.Volatile.Read(ref Library.Ready) == 0 || code is "native_null" or "envelope_malformed") ? Loader(code, text, cause, members) : FromRust(code, cause, members);
    }

    private static IshException Loader(string code, string text, Exception? cause, Dictionary<string, object> members) =>
        ErrorTable.Create(code, members.Aggregate(text, (message, member) => message.Replace("{" + member.Key + "}", Convert.ToString(member.Value, System.Globalization.CultureInfo.InvariantCulture))),
            members.ToDictionary(member => member.Key, member => Codec.ToElement(member.Value)), cause);

    private static IshException FromRust(string code, Exception? cause, Dictionary<string, object> members)
    {
        var envelope = Runtime.ReadEnvelope(Library.HostError(code, Codec.Encode(members)));
        return ErrorTable.Create(envelope.Code!, envelope.Error!, envelope.Details, cause);
    }

    /// <summary>Throws the catalogue's error (a throw that is an expression).</summary>
    internal static T Raise<T>(string code, Exception? cause, params (string Name, object Value)[] details) => throw Make(code, cause, details);

    internal static T StateUnexpected<T>(string subject, string state) => Raise<T>("state_unexpected", null, ("subject", subject), ("state", state));

    /// <summary>The statement form of `Raise`.</summary>
    [System.Diagnostics.CodeAnalysis.DoesNotReturn]
    internal static void Fail(string code, Exception? cause, params (string Name, object Value)[] details) => throw Make(code, cause, details);
}

%%classes%%
