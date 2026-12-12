// Test runner for the generated C# SDK (plain executable, like sdks/csharp/tests: no test framework to restore).
//
//   dotnet run -c Release                 run every test
//   dotnet run -c Release -- <substring>  run the tests whose name contains the substring
//
// Child mode used by the mutation tests: `--mutation-child [operation]` or ISH_MUTATION_CHILD=<operation> prints one JSON snapshot line.
using System.Reflection;
using Ish.Harness.Tests;

if (args.Length > 0 && args[0] == "--mutation-child")
    return MutationTests.Child(args.Length > 1 ? args[1] : "");
if (Environment.GetEnvironmentVariable("ISH_MUTATION_CHILD") is { } only)
    return MutationTests.Child(only);

var filter = args.Length > 0 ? args[0] : "";
var tests = typeof(Check).Assembly.GetTypes()
    .SelectMany(type => type.GetMethods(BindingFlags.Public | BindingFlags.Static))
    .Where(method => method.GetCustomAttribute<TestAttribute>() is not null)
    .Where(method => $"{method.DeclaringType!.Name}.{method.Name}".Contains(filter, StringComparison.OrdinalIgnoreCase))
    .OrderBy(method => method.DeclaringType!.Name, StringComparer.Ordinal).ThenBy(method => method.Name, StringComparer.Ordinal)
    .ToList();
var failed = 0;
foreach (var test in tests)
{
    var name = $"{test.DeclaringType!.Name}.{test.Name}";
    var watch = System.Diagnostics.Stopwatch.StartNew();
    try
    {
        if (test.Invoke(null, null) is Task pending) pending.GetAwaiter().GetResult();
        Console.WriteLine($"ok    {name} ({watch.ElapsedMilliseconds} ms)");
    }
    catch (TargetInvocationException error)
    {
        failed++;
        Console.WriteLine($"FAIL  {name}: {error.InnerException}");
    }
}
Console.WriteLine($"\n{tests.Count - failed}/{tests.Count} tests passed");
return failed == 0 && tests.Count > 0 ? 0 : 1;
