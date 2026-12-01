using System.Text.Json;

namespace Ish.Harness;

/// <summary>Build JSON predicates evaluated by Rust during workflow routing.</summary>
public static class WorkflowCondition
{
    private static JsonElement Compare(string op, string path, object? value = null)
    {
        var condition = new Dictionary<string, object?> { ["op"] = op, ["path"] = path };
        if (value is not null) condition["value"] = value;
        return JsonSerializer.SerializeToElement(condition, IshClient.JsonDefaults.Options);
    }
    public static JsonElement Eq(string path, object value) => Compare("eq", path, value);
    public static JsonElement Ne(string path, object value) => Compare("ne", path, value);
    public static JsonElement Gt(string path, object value) => Compare("gt", path, value);
    public static JsonElement Gte(string path, object value) => Compare("gte", path, value);
    public static JsonElement Lt(string path, object value) => Compare("lt", path, value);
    public static JsonElement Lte(string path, object value) => Compare("lte", path, value);
    public static JsonElement Contains(string path, object value) => Compare("contains", path, value);
    public static JsonElement In(string path, object values) => Compare("in", path, values);
    public static JsonElement NotIn(string path, object values) => Compare("not_in", path, values);
    public static JsonElement StartsWith(string path, object value) => Compare("starts_with", path, value);
    public static JsonElement Exists(string path) => Compare("exists", path);
    public static JsonElement IsEmpty(string path) => Compare("is_empty", path);
    public static JsonElement All(params JsonElement[] conditions) => JsonSerializer.SerializeToElement(new { all = conditions }, IshClient.JsonDefaults.Options);
    public static JsonElement Any(params JsonElement[] conditions) => JsonSerializer.SerializeToElement(new { any = conditions }, IshClient.JsonDefaults.Options);
    public static JsonElement Not(JsonElement condition) => JsonSerializer.SerializeToElement(new { not = condition }, IshClient.JsonDefaults.Options);
}
