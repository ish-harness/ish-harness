// Test runner for the generated C# SDK (plain executable, like sdks/csharp/tests: no test framework to restore).
//
//   dotnet run -c Release                 run every test
//   dotnet run -c Release -- <substring>  run the tests whose name contains the substring
//
using System.Reflection;
using Ish.Harness.Tests;

// a child process of AgentHostCloseTests: nothing runs between the end of its part and the end of the process
if (args is [AgentHostCloseTests.ChildArgument, var part]) return AgentHostCloseTests.Child(part);
// and one of NativeCallTests
if (args is [NativeCallTests.ChildArgument, var values]) return NativeCallTests.Send(int.Parse(values));
// and one of LoopFailureTests
if (args is [LoopFailureTests.ChildArgument, var loop]) return LoopFailureTests.Child(loop);
// and one of CancelNoticeTests
// and one of QuietRunTests
if (args is [QuietRunTests.ChildArgument]) return QuietRunTests.Child();
if (args is [StoreCloseTests.ChildArgument, var store]) return StoreCloseTests.Child(store);
if (args is [CancelNoticeTests.ChildArgument]) return CancelNoticeTests.Child();
if (args is [LoaderDetailsTests.ChildArgument]) return LoaderDetailsTests.Child();
if (args is [ErrorDetailsTableTests.ChildArgument]) return ErrorDetailsTableTests.Child();
if (args is [CancelNoticeTests.UnloadedArgument]) return CancelNoticeTests.Unloaded();

using var home = new TestHome();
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
