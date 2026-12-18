#nullable enable

using System.Text.Json;
using System.Text.Json.Serialization;
using Ish.Harness;

namespace Ish.Harness.Errors;

/// <summary>The one error of the SDK: Rust's message verbatim, its stable code, and its details (a JSON object). Every class of the catalogue extends it.</summary>
public class IshException : Exception
{
    private static readonly IReadOnlyDictionary<string, JsonElement> NoDetails = new Dictionary<string, JsonElement>();

    /// <summary>An error with a message, a code (null for an error that does not come from Rust), details and the host error that caused it.</summary>
    public IshException(string message, string? code = null, IReadOnlyDictionary<string, JsonElement>? details = null, Exception? cause = null)
        : base(message, cause)
    {
        Code = code;
        Details = details ?? NoDetails;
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
    private delegate IshException Build(string code, string message, IReadOnlyDictionary<string, JsonElement>? details, Exception? cause);

    /// <summary>The class the catalogue gives each stable code.</summary>
    private static readonly IReadOnlyDictionary<string, Build> Classes = new Dictionary<string, Build>
    {
%%arms%%    };

    /// <summary>The error of a stable code, in the class the catalogue gives it (every code of the catalogue has one; there is no fallback class).</summary>
    internal static IshException Create(string code, string message, IReadOnlyDictionary<string, JsonElement>? details, Exception? cause) =>
        Classes[code](code, message, details, cause);

    /// <summary>Whether the catalogue has a class for the code.</summary>
    internal static bool Has(string? code) => code is not null && Classes.ContainsKey(code);

    /// <summary>Throws an error already built (a throw that is an expression).</summary>
    internal static T Raise<T>(IshException error) => throw error;

    /// <summary>The typed error of a failure envelope; when the call failed because of a host request, that request's host error is the cause.</summary>
    internal static IshException FromEnvelope(Envelope envelope, Session? session) =>
        Has(envelope.Code)
            ? Create(envelope.Code!, envelope.Error!, envelope.Details, session?.Failure(envelope.Details))
            : HostErrors.Make("envelope_malformed", session?.Failure(envelope.Details));
}

/// <summary>The failures the SDK raises itself: the shared catalogue's code and message (error-codes.json host_codes), the details filled in; the
/// host library's own text is only the cause.</summary>
internal static class HostErrors
{
    /// <summary>The message of each failure (`{name}` is a details member).</summary>
    private static readonly IReadOnlyDictionary<string, string> Messages = new Dictionary<string, string>
    {
%%host%%    };

    internal static IshException Make(string code, Exception? cause, params (string Name, object Value)[] details)
    {
        var text = details.Aggregate(Messages[code], (message, member) => message.Replace("{" + member.Name + "}", Convert.ToString(member.Value, System.Globalization.CultureInfo.InvariantCulture)));
        return ErrorTable.Create(code, text, details.ToDictionary(member => member.Name, member => Codec.ToElement(member.Value)), cause);
    }

    /// <summary>Throws the catalogue's error (a throw that is an expression).</summary>
    internal static T Raise<T>(string code, Exception? cause, params (string Name, object Value)[] details) => throw Make(code, cause, details);

    /// <summary>The catalogue's state_unexpected: the host found `subject` in the state `state`.</summary>
    internal static T StateUnexpected<T>(string subject, string state) => Raise<T>("state_unexpected", null, ("subject", subject), ("state", state));

    /// <summary>The statement form of `Raise`.</summary>
    [System.Diagnostics.CodeAnalysis.DoesNotReturn]
    internal static void Fail(string code, Exception? cause, params (string Name, object Value)[] details) => throw Make(code, cause, details);
}

%%classes%%
