"""sdks/generator/check_template_decisions.py: every rule fires on a minimal example and stays quiet on plumbing."""

import importlib.util
import os
import json
import re
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[2] / "generator" / "check_template_decisions.py"
SPEC = importlib.util.spec_from_file_location("check_template_decisions", SCRIPT)
gate = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
sys.modules[SPEC.name] = gate
SPEC.loader.exec_module(gate)


def rules(lang: str, source: str, origin: str = "template") -> set[str]:
    return {f.rule for f in gate.scan_code(lang, textwrap.dedent(source), origin)}


# The shapes the real marked sites have: the function around a marked statement introduces the variables the proof is about.
RUST_FILL = ("fn fill(\n    layer: &mut serde_json::Map<String, Json>,\n    rows: impl IntoIterator<Item = Row>,\n) -> Result<(), Error> {\n"
             "    for row in rows {\n        // disjoint: request-keys\n        layer.extend(row?.map(|(key, value)| (key.to_string(), value)));\n    }\n    Ok(())\n}\n")
PY_STRUCT_WIRE = ("def _struct_wire(obj: Any) -> dict[str, Any]:\n    plan = _plan(type(obj))\n    wire: dict[str, Any] = {}\n"
                  "    wire.update(_extra_members(obj, plan))  # disjoint: struct-keys\n    return wire\n")
PY_ENTRY_REQUEST = ("def entry_request(members: dict[str, Any], items: str, nested: dict[str, list[str]]) -> dict[str, Any]:\n"
                    "    request = wire_members({name: v for name, v in members.items() if name not in nested}, {})  # disjoint: nested-parents\n"
                    "    request.update(nested_requests(members, nested))  # disjoint: nested-parents\n    return request\n")
JAVA_EXTRA = ("public static Map<String, JsonNode> extra(JsonNode node, Set<String> known) {\n"
              "  return node.properties().stream().filter(entry -> !known.contains(entry.getKey())).toList(); // disjoint: struct-keys\n}\n")
TS_HOLDER = ("function holderOf(request: JsonObject, parent: string | undefined): JsonObject {\n  // disjoint: nested-parents\n"
             "  return parent === undefined ? request : ((request[parent] ??= {}) as JsonObject);\n}\n")


class Case(unittest.TestCase):
    def fires(self, rule: str, lang: str, source: str) -> None:
        self.assertIn(rule, rules(lang, source), f"{rule} must fire for {lang}: {source!r}")

    def quiet(self, rule: str, lang: str, source: str) -> None:
        self.assertNotIn(rule, rules(lang, source), f"{rule} must stay quiet for {lang}: {source!r}")


class DroppedErrorTests(Case):
    def test_an_error_of_rust_bound_to_nothing_is_a_finding(self):
        self.fires("DROPPED", "go", 'func (c *Cell) release() {\n\t_, _ = listenerCommand[any]("dispose", c.id, nil)\n}\n')
        self.fires("DROPPED", "go", 'func (c *Cell) cancel() {\n\treply, _ := askHandle[reply](c.state, "cancel", nil)\n}\n')
        self.fires("DROPPED", "go", 'func stop(close func() error) {\n\t_ = close()\n}\n')
        self.fires("DROPPED", "rust", "fn drop_it(id: &str) {\n    let _ = native_call(RELEASE, id);\n}\n")
        self.fires("DROPPED", "rust", 'fn read(text: &str) {\n    let id = union_answer("Id", text).ok();\n}\n')
        self.fires("DROPPED", "rust", 'fn read(text: &str) {\n    let Ok(plan) = union_answer("Plan", text) else { return };\n}\n')

    def test_an_error_answered_as_an_ordinary_value_is_a_finding(self):
        self.fires("DROPPED", "go", 'func closed(c *Cell) bool {\n\tclosed, err := askHandle[bool](c.state, "closed", nil)\n\treturn err == nil && closed\n}\n')
        self.fires("DROPPED", "go", 'func add() func() {\n\t_, err := ask[int]("Add", nil)\n\tif err != nil { return func() {} }\n\treturn nil\n}\n')

    def test_a_handler_that_swallows_what_rust_raised_is_a_finding(self):
        self.fires("DROPPED", "python", "def __del__(self):\n    with contextlib.suppress(Exception):\n        _forget_causes(self.id)\n")
        self.fires("DROPPED", "python", "def closed(self):\n    try:\n        native_call('x', {})\n    except Exception:\n        pass\n")
        self.fires("DROPPED", "typescript", 'function release(id) {\n  try { hostHandle("finalize", { id }); } catch { }\n}\n')
        self.fires("DROPPED", "csharp", "~Session()\n{\n    try { Causes(\"forget\", id); }\n    catch { }\n}\n")
        self.fires("DROPPED", "java", 'void release() {\n  try { Kernel.load().unionVariant("HostCauses", text); } catch (RuntimeException ignored) { }\n}\n')

    def test_a_handler_of_several_lines_with_nothing_in_it_swallows_too(self):
        self.fires("DROPPED", "java", "public void run() {\n  try {\n    call(action);\n  } catch (RuntimeException ignored) {\n    // never raises\n  }\n}\n")
        self.fires("DROPPED", "python", "def __del__(self):\n    with contextlib.suppress(Exception):\n        self._command('dispose')\n")

    def test_a_notice_handler_and_debug_text_that_hide_rusts_error_are_findings(self):
        self.fires("DROPPED", "typescript", "notice(session, name) {\n  try {\n    NOTICES[name]?.(this);\n  } catch {\n    // no caller\n  }\n}\n")
        self.fires("DROPPED", "csharp", "void Notify()\n{\n    try\n    {\n        session.Receive(id);\n    }\n    catch\n    {\n    }\n}\n")
        self.fires("DROPPED", "python", "def __del__(self):\n    try:\n        self._native('dispose')\n    except Exception:\n        return None\n")
        self.fires("DROPPED", "go", 'func shown(text []byte) string {\n\tif data, failure := wire.UnionAnswer(nil, "D", text); failure == nil && ok(data) { return "" }\n\treturn "x"\n}\n')
        self.fires("DROPPED", "rust", 'fn show(value: &str) {\n    match redacted("D", value) {\n        Ok(shown) => write(shown),\n        Err(_) => placeholder(),\n    }\n}\n')

    def test_a_go_call_of_a_package_or_a_method_bound_to_nothing_is_a_finding(self):
        self.fires("DROPPED", "go", 'func read() {\n\t_, _ = core.UnionAs[reply]("HostStream", nil)\n}\n')
        self.fires("DROPPED", "go", 'func read() int {\n\tvalue, _ := wire.UnionAnswer(nil, "D", nil)\n\treturn value\n}\n')
        self.fires("DROPPED", "go", "func stop(s *Stream) {\n\t_ = s.Close()\n}\n")

    def test_a_close_or_release_whose_error_nobody_reads_is_a_finding(self):
        self.fires("DROPPED", "go", "func stop(s *Stream) {\n\ts.Close()\n}\n")
        self.fires("DROPPED", "go", "func stop(s *Stream) {\n\tdefer s.Close()\n}\n")
        self.quiet("DROPPED", "go", "func owner() {\n\ttoken, err := syscall.OpenCurrentProcessToken()\n\tfail(err)\n\tdefer token.Close()\n}\n")

    def test_a_close_that_is_caught_and_ignored_is_a_finding(self):
        self.fires("DROPPED", "python", "def stop(s):\n    try:\n        s.close()\n    except IshError:\n        pass\n")
        self.fires("DROPPED", "typescript", "function stop(s) {\n  try { s.close(); } catch { }\n}\n")
        self.fires("DROPPED", "csharp", "class A {\n    ~A() { try { Finish(); } catch { } }\n}\n")
        self.fires("DROPPED", "java", "class A {\n  void stop() {\n    try { stream.release(); } catch (IshError refused) { }\n  }\n}\n")
        self.quiet("DROPPED", "csharp", "class A {\n    Task Stop() {\n        try { Close(); return Task.CompletedTask; }\n        catch (Exception error) { return Task.FromException(error); }\n    }\n}\n")

    def test_a_future_nobody_observes_is_a_finding(self):
        self.fires("DROPPED", "java", "class A {\n  void cancel() {\n    found.ifPresent(first -> closeAsync());\n  }\n}\n")
        self.fires("DROPPED", "csharp", "class A {\n    void Stop() {\n        stream.DisposeAsync();\n    }\n}\n")
        self.fires("DROPPED", "csharp", "class A {\n    void Stop(Action close) {\n        Task.Run(close);\n    }\n}\n")
        self.fires("DROPPED", "typescript", "function stop(s) {\n  void s.closeAsync();\n}\n")
        self.fires("DROPPED", "python", "def stop(s):\n    s.close_async()\n")
        self.quiet("DROPPED", "typescript", "async function stop(s) {\n  await s.closeAsync();\n}\n")
        self.quiet("DROPPED", "typescript", "function stop(s) {\n  return s.closeAsync();\n}\n")

    def test_a_value_of_the_sdks_own_in_place_of_a_failed_answer_is_a_finding(self):
        self.fires("DROPPED", "go", 'func shown() string {\n\tdata, err := wire.UnionAnswer(nil, "D", nil)\n'
                                    '\tif err != nil { report(Lift(err)); return "<hidden>" }\n\treturn data\n}\n')
        self.fires("DROPPED", "go", 'func shown(fallback string) string {\n\tdata, err := wire.UnionAnswer(nil, "D", nil)\n'
                                    '\tif err != nil { report(err); return fallback }\n\treturn data\n}\n')
        self.quiet("DROPPED", "go", 'func read() (string, error) {\n\tdata, err := wire.UnionAnswer(nil, "D", nil)\n'
                                    '\tif err != nil { return "", err }\n\treturn data, nil\n}\n')

    def test_quiet_for_an_error_that_goes_on_and_for_a_hosts_own(self):
        self.quiet("DROPPED", "go", 'func read() (int, error) {\n\tvalue, err := ask[int]("Read", nil)\n\tif err != nil { return 0, err }\n\treturn value, nil\n}\n')
        self.quiet("DROPPED", "go", "func same(path string) bool {\n\tcontent, err := os.ReadFile(path)\n\treturn err == nil && len(content) > 0\n}\n")
        self.quiet("DROPPED", "python", "def serve(self):\n    try:\n        native_call('x', {})\n    except _Settled:\n        pass\n")
        self.quiet("DROPPED", "typescript", "function ready(later) {\n  later.catch(() => undefined);\n}\n")
        self.quiet("DROPPED", "typescript", "function text(error) {\n  try { message = error.message; } catch { }\n}\n")


class ExcuseTests(Case):
    def test_a_function_of_the_go_core_asks_rust(self):
        self.fires("DROPPED", "go", 'func (c *Skills) names() []string {\n\tlisted, err := core.Call[types.SkillsListResponse]("skills.list", request)\n'
                                    '\tif err != nil { return []string{"default"} }\n\treturn listed.Names\n}\n')

    def test_a_close_is_the_operating_systems_only_when_a_call_of_it_made_the_value(self):
        self.fires("DROPPED", "go", "func stop(s *Stream) {\n\tif s.verbose { out := os.Stderr; _ = out }\n\ts.Close()\n}\n")
        self.fires("DROPPED", "go", "func stop(s *Stream) {\n\tvar err error\n\ts.path, err = os.Getwd()\n\t_ = err\n\ts.Close()\n}\n")
        self.quiet("DROPPED", "go", "func owner() error {\n\ttoken, err := syscall.OpenCurrentProcessToken()\n\tif err != nil { return err }\n"
                                    "\tdefer token.Close()\n\treturn nil\n}\n")

    def test_a_handler_hands_an_error_on_only_as_itself_or_to_a_function_that_raises(self):
        for lang in ("csharp", "java"):
            for body in ("return Log(error);", "return error is null;"):
                self.fires("DROPPED", lang, f"class A {{ bool Stop() {{ try {{ Close(); return true; }} catch (IshError error) {{ {body} }} }} }}\n")
            for body in ("return error;", "return Task.FromException(error);", "return HostErrors.Raise<T>(code, error);",
                         "return CompletableFuture.failedFuture(error);"):
                self.quiet("DROPPED", lang, f"class A {{ object Stop() {{ try {{ Close(); return null; }} catch (IshError error) {{ {body} }} }} }}\n")
        self.fires("DROPPED", "typescript", "function stop() {\n  try { close(); return true; } catch (error) { return log(error); }\n}\n")

    def test_an_error_reported_and_then_answered_for_is_a_finding(self):
        go = "func f() int {\n\tn, err := ask()\n\tif err != nil { Report(err); n = 100 }\n\treturn n\n}\n"
        self.fires("DROPPED", "go", go)
        self.fires("DROPPED", "go", "func f() func() {\n\tstop, err := watch()\n\tif err != nil { Report(err); return func() {} }\n\treturn stop\n}\n")
        self.fires("DROPPED", "go", "func f(closed bool) bool {\n\tif _, err := ask(); err != nil { Report(err); return closed }\n\treturn true\n}\n")
        self.fires("DROPPED", "go", "func f(s *Session) {\n\tstate, err := s.causes()\n\tReport(err)\n\tif state.Close { s.close() }\n}\n")
        self.fires("DROPPED", "go", "func f() {\n\tdefer func() { _ = recover() }()\n\tcallback()\n}\n")
        self.fires("DROPPED", "csharp", "class A { bool F() { var closed = false; try { closed = Ask(); } catch (Exception failed) { Unheard(failed); } return closed; } }\n")
        self.fires("DROPPED", "java", "class A { int f() { try { return ask(); } catch (RuntimeException failed) { Errors.unheard(failed); return 100; } } }\n")
        self.fires("DROPPED", "typescript", "function f() {\n  try { return ask(); } catch (error) { unheard(error); return 100; }\n}\n")
        self.fires("DROPPED", "python", "def f():\n    with unheard():\n        return native_union_answer('Ask', {})\n    return 100\n")
        self.fires("DROPPED", "rust", "fn f() -> i64 {\n    match ask() {\n        Ok(n) => n,\n        Err(error) => {\n            tell(&error);\n            100\n        }\n    }\n}\n")
        self.quiet("DROPPED", "go", "func f() {\n\tif err := stop(); err != nil { Report(err) }\n}\n")
        self.quiet("DROPPED", "csharp", 'class A { string F() { try { return Ask(); } catch (Exception failed) { Unheard(failed); return "<redacted>"; } } }\n')

    def test_a_go_report_before_a_later_return(self):
        self.fires("DROPPED", "go", 'func f() int {\n\tn, err := ask()\n\tif err != nil {\n\t\tReport(err)\n\t}\n\treturn n\n}\n')
        self.quiet("DROPPED", "go", 'func f() (int, error) {\n\tn, err := ask()\n\tif err != nil {\n\t\tReport(err)\n\t\treturn 0, err\n\t}\n\treturn n, nil\n}\n')

    def test_a_go_report_of_a_wrapped_error_before_a_later_return(self):
        self.fires("DROPPED", "go", 'func f() int {\n\tn, err := ask()\n\tif err != nil {\n\t\tReport(Lift(err))\n\t}\n\treturn n\n}\nfunc Lift(err error) error { return wrapped{err} }\n')
        self.quiet("DROPPED", "go", 'func f() {\n\tif err := stop(); err != nil {\n\t\tReport(Lift(err))\n\t}\n}\nfunc Lift(err error) error { return wrapped{err} }\n')

    def test_a_value_written_into_a_go_named_return_after_a_print(self):
        self.fires("DROPPED", "go", 'func f() (n int) {\n\tn, err := ask()\n\tif err != nil {\n\t\tfmt.Fprintln(os.Stderr, err)\n\t\tn = 100\n\t}\n\treturn\n}\n')
        self.quiet("DROPPED", "go", 'func f() (n int, failed error) {\n\tn, err := ask()\n\tif err != nil {\n\t\tfmt.Fprintln(os.Stderr, err)\n\t\tfailed = err\n\t}\n\treturn\n}\n')

    def test_a_go_recover_that_keeps_nothing(self):
        self.fires("DROPPED", "go", 'func f() {\n\tdefer func() {\n\t\tif recover() != nil {\n\t\t}\n\t}()\n\tg()\n}\n')
        self.quiet("DROPPED", "go", 'func f() (err error) {\n\tdefer func() {\n\t\tif caught := recover(); caught != nil {\n\t\t\terr = panicked(caught)\n\t\t}\n\t}()\n\tg()\n\treturn nil\n}\n')

    def test_a_rust_inspect_err_followed_by_a_filling_value(self):
        self.fires("DROPPED", "rust", 'fn f() -> bool {\n    ask().inspect_err(tell).unwrap_or_default()\n}\n')
        self.quiet("DROPPED", "rust", 'fn f() {\n    let _n = ask().inspect_err(tell).ok();\n}\n')

    def test_a_rust_reporting_helper_or_let_else_followed_by_a_value(self):
        self.fires("DROPPED", "rust", 'fn f() -> bool {\n    let closed = false;\n    report(ask());\n    closed\n}\nfn report(answer: Result<Json, Error>) { if let Err(error) = answer { tell(&error); } }\nfn g() -> i64 {\n    let Ok(n) = ask().inspect_err(tell) else { return 100 };\n    n\n}\n')
        self.quiet("DROPPED", "rust", 'fn g() -> Result<i64, Error> {\n    let Ok(n) = ask().inspect_err(tell) else { return Err(Error::closed()) };\n    Ok(n)\n}\n')

    def test_a_rust_match_arm_that_returns_its_own_value(self):
        self.fires("DROPPED", "rust", 'fn g() -> i64 {\n    match ask() {\n        Ok(n) => n,\n        Err(error) => {\n            tell(&error);\n            return 100;\n        }\n    }\n}\n')
        self.quiet("DROPPED", "rust", 'fn g() -> Result<i64, Error> {\n    match ask() {\n        Ok(n) => Ok(n),\n        Err(error) => {\n            tell(&error);\n            Err(error)\n        }\n    }\n}\n')

    def test_a_csharp_closure_of_a_helper_that_keeps_the_failure(self):
        self.fires("DROPPED", "csharp", 'class A { bool F() { var closed = false; Runtime.Leave(() => closed = Ask()); return closed; } }\nclass Runtime { internal static void Leave(Action leave) { try { leave(); } catch (Exception error) { Unheard(error); } } }\n')
        self.quiet("DROPPED", "csharp", 'class A { bool F() { var closed = false; Runtime.Run(() => closed = Ask()); return closed; } }\nclass Runtime { internal static void Run(Action leave) { try { leave(); } catch (Exception error) { throw Lift(error); } } }\n')

    def test_a_java_closure_of_a_helper_that_keeps_the_failure(self):
        self.fires("DROPPED", "java", 'class A { int f() { int[] n = {0}; Errors.unheard(() -> n[0] = ask()); return n[0]; } }\nclass Errors { static void unheard(Runnable run) { try { run.run(); } catch (Throwable error) { warn(error); } } }\n')
        self.quiet("DROPPED", "java", 'class A { void f() { int[] n = {0}; Errors.unheard(() -> n[0] = ask()); } }\nclass Errors { static void unheard(Runnable run) { try { run.run(); } catch (Throwable error) { warn(error); } } }\n')

    def test_a_python_closure_of_a_helper_that_keeps_the_failure(self):
        self.fires("DROPPED", "python", 'def close_left(close):\n    try:\n        close()\n    except Exception as failed:\n        _tell_unheard(failed)\ndef f():\n    n = []\n    close_left(lambda: n.append(ask()))\n    return n\n')
        self.quiet("DROPPED", "python", 'def close_left(close):\n    try:\n        close()\n    except Exception as failed:\n        _tell_unheard(failed)\ndef f(n):\n    close_left(lambda: n.close())\n    return True\n')

    def test_a_promise_handler_that_answers_a_value(self):
        self.fires("DROPPED", "typescript", 'function f() { return ask().catch((error) => { unheard(error); return 100; }); }\n')
        self.quiet("DROPPED", "typescript", 'function f() { return ask().catch((error) => { unheard(error); throw error; }); }\n')

    def test_a_promise_handler_named_and_used(self):
        self.fires("DROPPED", "typescript", 'function f() { return ask().catch(unheard); }\n')
        self.quiet("DROPPED", "typescript", 'function f() { void ask().catch(unheard); }\n')
        self.quiet("DROPPED", "typescript", 'const f = (ask) => void ask().catch(unheard);\n')
        self.fires("DROPPED", "typescript", 'const f = (ask) => ask().catch(unheard);\n')
        self.fires("DROPPED", "typescript", 'const f = (ask) => !ask().catch(unheard);\n')

    def test_a_typescript_variable_set_in_a_catch(self):
        self.fires("DROPPED", "typescript", 'function f() {\n  let n = 0;\n  try { n = ask(); } catch (error) { console.error(error); n = 100; }\n  return n;\n}\n')
        self.quiet("DROPPED", "typescript", 'function f(reject) {\n  try { return ask(); } catch (error) { console.error(error); reject(error); }\n}\n')

    def test_a_csharp_variable_set_after_a_print(self):
        self.fires("DROPPED", "csharp", 'class A { int F() { int n = 0; try { n = Ask(); } catch (Exception error) { Console.Error.WriteLine(error.Message); n = 100; } return n; } }\n')
        self.quiet("DROPPED", "csharp", 'class A { int F() { try { return Ask(); } catch (Exception error) { Console.Error.WriteLine(error.Message); throw; } } }\n')

    def test_a_java_future_handler_that_answers_a_value(self):
        self.fires("DROPPED", "java", 'class A { CompletableFuture<Integer> f() { return ask().exceptionally(error -> { Errors.unheard(error); return 100; }); } }\n')
        self.quiet("DROPPED", "java", 'class A { CompletableFuture<Integer> f() { return ask().exceptionally(error -> { Errors.unheard(error); throw new CompletionException(error); }); } }\n')

    def test_a_python_variable_used_after_a_print(self):
        self.fires("DROPPED", "python", 'def f():\n    n = 0\n    try:\n        n = ask()\n    except Exception as failed:\n        print(failed)\n    return n\n')
        self.quiet("DROPPED", "python", 'def f():\n    try:\n        return ask()\n    except Exception as failed:\n        print(failed)\n        raise\n')

    def test_a_recover_answered_with_a_value_not_of_the_failure(self):
        self.fires("DROPPED", "go", 'func f(err error) (text string) {\n\tname := func() string { return "x" }\n\tdefer func() {\n\t\tif recover() != nil {\n\t\t\ttext = name()\n\t\t}\n\t}()\n\treturn err.Error()\n}\n')
        self.quiet("DROPPED", "go", 'func f(err error) (text string) {\n\tname := func() string { return fmt.Sprintf("%T", err) }\n\tdefer func() {\n\t\tif recover() != nil {\n\t\t\ttext = name()\n\t\t}\n\t}()\n\treturn err.Error()\n}\n')

    def test_a_synchronous_callable_that_answers_nothing_is_no_future_whatever_its_name(self):
        self.fires("DROPPED", "python", "def stop(s):\n    s.close_async()\n")
        self.quiet("DROPPED", "python", "def refuse_async(rid):\n    reject(rid)\ndef route(rid):\n    refuse_async(rid)\n")

    def test_a_java_helper_that_takes_a_call_of_the_library_and_answers(self):
        self.fires("DROPPED", 'java', 'class A { static <T> T answer(Call<T> call, T otherwise) { try { return call.make(); } catch (Throwable error) { return otherwise; } }\n boolean closed(long key) { return answer(() -> Wire.readEnvelope(Ish.library().unionVariant("HostHandle", action(key, "closed"))).path("closed").asBoolean(), true); } }\n')
        self.quiet("DROPPED", 'java', 'class A { static <T> T answer(Call<T> call, T otherwise) { try { return call.make(); } catch (Throwable error) { return otherwise; } }\n boolean closed(long key) { return answer(() -> Files.isRegularFile(path), true); } }\n')

    def test_a_csharp_helper_that_takes_a_call_of_the_library_and_answers(self):
        self.fires("DROPPED", 'csharp', 'class A { static T Answer<T>(Func<T> call, T otherwise) { try { return call(); } catch (Exception) { return otherwise; } }\n bool Closed(ulong key) => Answer(() => Runtime.OpenEnvelope(Library.UnionVariant("HostHandle", key)).GetBoolean(), true); }\n')
        self.quiet("DROPPED", 'csharp', 'class A { static T Answer<T>(Func<T> call, T otherwise) { try { return call(); } catch (Exception) { return otherwise; } }\n bool Closed(ulong key) => Answer(() => File.Exists(path), true); }\n')

    def test_a_typescript_helper_that_takes_a_call_of_the_library_and_answers(self):
        self.fires("DROPPED", 'typescript', 'function answer<T>(call: () => T, otherwise: T): T { try { return call(); } catch { return otherwise; } }\nfunction limit(id: string) { return answer(() => unionAnswer("Limit", id) as number, 100); }\n')
        self.quiet("DROPPED", 'typescript', 'function answer<T>(call: () => T, otherwise: T): T { try { return call(); } catch { return otherwise; } }\nfunction limit(id: string) { return answer(() => statSync(id).size, 100); }\n')

    def test_a_rust_helper_that_takes_a_call_of_the_library_and_answers(self):
        self.fires("DROPPED", 'rust', 'fn answer<T>(call: impl FnOnce() -> Result<T, Error>, otherwise: T) -> T { match call() { Ok(v) => v, Err(_) => otherwise } }\nfn closed(id: u64) -> bool { answer(|| union_answer("HostHandle", &id.to_string()).and_then(decode::<bool>), true) }\n')
        self.quiet("DROPPED", 'rust', 'fn answer<T>(call: impl FnOnce() -> Result<T, Error>, otherwise: T) -> T { match call() { Ok(v) => v, Err(_) => otherwise } }\nfn closed(id: u64) -> bool { answer(|| std::fs::metadata(path).map(|m| m.is_file()), true) }\n')

    def test_a_number_answered_in_silence_for_a_failed_call(self):
        self.fires("DROPPED", 'python', 'def limit(id):\n    try:\n        return native_union_answer("HostHandle", id)["limit"]\n    except Exception:\n        return 100\n')
        self.quiet("DROPPED", 'python', 'def limit(id):\n    try:\n        return os.stat(id).st_size\n    except Exception:\n        return 100\n')

    def test_a_record_answered_in_silence_for_a_failed_call(self):
        self.fires("DROPPED", 'python', 'def state(id):\n    try:\n        return native_union_answer("HostHandle", id)\n    except Exception:\n        return {"closed": True}\n')
        self.quiet("DROPPED", 'python', 'def state(id):\n    try:\n        return native_union_answer("HostHandle", id)\n    except Exception as failed:\n        return native_union_answer("HostFailureReport", {"unreadable": True})\n')

    def test_an_exception_filter_that_tells_and_a_handler_that_answers(self):
        self.fires("DROPPED", 'csharp', 'class A { int F(ulong id) { try { return Ask(id); } catch (Exception error) when (Told(error)) { return 100; } } static bool Told(Exception e) { Runtime.Unheard(e); return true; } }\n')
        self.quiet("DROPPED", 'csharp', 'class A { int F(ulong id) { try { return Ask(id); } catch (Exception error) when (Told(error)) { throw; } } static bool Told(Exception e) { Runtime.Unheard(e); return true; } }\n')

    def test_a_rust_arm_that_answers_in_silence_for_a_failed_call(self):
        self.fires("DROPPED", 'rust', 'fn f(id: &str) -> i64 {\n    match union_answer("Limit", id) {\n        Ok(n) => n,\n        Err(_) => 100,\n    }\n}\n')
        self.quiet("DROPPED", 'rust', 'fn f(id: &str) -> i64 {\n    match std::fs::metadata(id) {\n        Ok(n) => n,\n        Err(_) => 100,\n    }\n}\n')

    def test_a_typescript_handler_that_answers_in_silence_for_a_failed_call(self):
        self.fires("DROPPED", 'typescript', 'function f(id: string) { try { return unionAnswer("Limit", id); } catch { return 100; } }\n')
        self.quiet("DROPPED", 'typescript', 'function f(id: string) { try { return statSync(id).size; } catch { return 100; } }\n')

    def test_a_java_handler_that_answers_in_silence_for_a_failed_call(self):
        self.fires("DROPPED", 'java', 'class A { int f(String id) { try { return Wire.readEnvelope(Kernel.load().unionVariant("Limit", id)).asInt(); } catch (RuntimeException e) { return 100; } } }\n')
        self.quiet("DROPPED", 'java', 'class A { int f(String id) { try { return Integer.parseInt(id); } catch (RuntimeException e) { return 100; } } }\n')

    def test_a_record_answered_where_the_library_would_have_answered(self):
        self.fires("DROPPED", 'python', 'def plan(id):\n    try:\n        return native_union_answer("HostHandle", id)\n    except Exception:\n        return {"closed": True}\ndef notify(id):\n    answer = plan(id)\n    return native_union_answer("HostNotify", answer)\n')
        self.quiet("DROPPED", 'python', 'def host_member(value):\n    try:\n        return {"value": wire(value)}\n    except Exception:\n        return {"unavailable": True}\ndef shown(values):\n    members = [host_member(v) for v in values]\n    return native_union_answer("DebugObject", members)\n')

    def test_a_record_from_a_callable_also_called_elsewhere(self):
        self.fires("DROPPED", 'python', 'def host_member(value):\n    try:\n        return {"value": wire(value)}\n    except Exception:\n        return {"unavailable": True}\ndef shown(value):\n    native_union_answer("DebugObject", host_member(value))\n    return host_member(value)\n')
        self.quiet("DROPPED", 'python', 'def host_member(value):\n    try:\n        return {"value": wire(value)}\n    except Exception:\n        return {"unavailable": True}\ndef shown(value):\n    return native_union_answer("DebugObject", host_member(value))\n')

    def test_a_value_class_member_that_shares_a_name_with_a_call_of_the_library(self):
        self.fires("DROPPED", 'rust', 'fn f(held: &Held) -> String { match held.id() { Ok(id) => id, Err(_) => String::new() } }\n')
        self.quiet("DROPPED", 'rust', 'fn f(held: &str) -> u64 { match held.parse::<u64>() { Ok(id) => id, Err(_) => 0 } }\n')

    def test_the_second_handler_of_a_then(self):
        self.fires("DROPPED", 'typescript', 'function f() { return runAsync("x").then((v) => v, () => 100); }\nfunction runAsync(x: string) { return loadNative().ish_ffi_union_variant(x, x); }\n')
        self.quiet("DROPPED", 'typescript', 'function f() { return runAsync("x").then((v) => v, (error) => { throw error; }); }\nfunction runAsync(x: string) { return loadNative().ish_ffi_union_variant(x, x); }\n')

    def test_a_branch_of_a_ternary_that_is_a_statement_answers_no_one(self):
        self.fires("DROPPED", "typescript", 'function f(a: boolean) { const n = a ? 1 : runAsync("x").then((v) => v, () => 100); return n; }\nfunction runAsync(x: string) { return loadNative().ish_ffi_union_variant(x, x); }\n')
        self.quiet("DROPPED", "typescript", 'function f(a: boolean) { a ? done() : runAsync("x").then(done, done); }\nfunction runAsync(x: string) { return loadNative().ish_ffi_union_variant(x, x); }\n')

    def test_a_killed_worker_ends_the_check_with_an_error(self):
        import concurrent.futures.process

        import check_template_decisions as gate

        self.assertEqual(gate.forked(abs, [-1, -2]), [1, 2])
        if hasattr(os, "fork") and (os.cpu_count() or 1) > 1:
            with self.assertRaises(concurrent.futures.process.BrokenProcessPool):
                gate.forked(os._exit, [1, 1])

    def test_an_error_built_with_words_of_its_own_is_not_excused_by_the_name_of_its_function(self):
        self.fires("ERR-TEXT", "typescript", 'function fromEnvelope(envelope: Failure) {\n  return new IshError("no words of Rust", "made_up", {});\n}\n')
        self.quiet("ERR-TEXT", "typescript", "function fromEnvelope(envelope: Failure) {\n  return new IshError(envelope.error, envelope.code, envelope.details);\n}\n")

    def test_only_the_handler_of_a_parse_of_the_answer_and_of_nothing_else_is_excused(self):
        import decision_syntax

        excused = decision_syntax.parse_handler_lines
        self.assertIn(5, excused("typescript", "function read(answer) {\n  try {\n    return JSON.parse(answer);\n  }\n  catch (error) { fail(error); }\n}\n"))
        self.assertIn(2, excused("go", "func read(answer []byte) {\n\tif err := json.Unmarshal(answer, &value); err != nil { fail(err) }\n}\n"))
        self.assertFalse(excused("typescript", "function read(answer) {\n  try {\n    return decide(JSON.parse(answer));\n  }\n  catch (error) { fail(error); }\n}\n"))
        self.assertFalse(excused("python", "def read(answer):\n    value = json.loads(answer)\n    try:\n        decide(value)\n    except ValueError:\n        fail()\n"))


class LexerTests(Case):
    def test_comments_and_string_bodies_are_not_code(self):
        self.quiet("POLICY", "python", "# time.sleep(1)\nx = 'time.sleep(1)'\n")
        self.quiet("REWRITE", "typescript", "// names.sort()\nconst s = \"names.sort()\";\n")
        self.quiet("REWRITE", "go", "/* sort.Strings(x) */\nvar s = `sort.Strings(x)`\n")
        self.quiet("DEFAULT", "rust", "// x.unwrap_or(0)\nlet s = \"x.unwrap_or(0)\";\n")

    def test_emitter_strings_are_read_but_generator_words_are_not(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "go_x.py"
            path.write_text(textwrap.dedent('''
                """Docstring: sort.Strings(names)."""
                def emit(n):
                    if n < 0:
                        raise SystemExit("sort.Strings(x) is not allowed")
                    return f"\\tsort.Strings(names{n})\\n"
                '''), encoding="utf-8")
            found = gate.scan_emitter("go", path, Path(directory))
            self.assertEqual([f.rule for f in found], ["REWRITE"])
            self.assertEqual(found[0].origin, "emitter")


    def test_generator_time_dedupe_merge_and_filtering_in_an_emitter_are_not_the_sdks_decisions(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "python_x.py"
            path.write_text(textwrap.dedent('''
                def emit(classes, found, options):
                    for c in classes:
                        if c not in found:
                            found[c] = []
                        found.setdefault(c, []).extend(options)
                    options.update({k: v for k, v in found.items() if v})
                    return "def build(): return 1\\n"
                '''), encoding="utf-8")
            self.assertEqual(gate.scan_emitter("python", path, Path(directory)), [])
            path.write_text(textwrap.dedent('''
                def emit(name):
                    return f"    routes.setdefault({name!r}, route)\\n"
                '''), encoding="utf-8")
            found = gate.scan_emitter("python", path, Path(directory))
            self.assertIn("REWRITE", [f.rule for f in found], "the same shape inside the text an emitter writes is the SDK's code")


class ErrTextTests(Case):
    def test_fires_for_a_text_the_sdk_words_in_every_language(self):
        self.fires("ERR-TEXT", "python", 'raise IshError._from_envelope({"error": "native call returned NULL"})')
        self.fires("ERR-TEXT", "typescript", 'throw fromEnvelope({ error: "native call returned NULL" });')
        self.fires("ERR-TEXT", "go", 'return nil, fromEnvelope("", "native call returned NULL", nil)')
        self.fires("ERR-TEXT", "csharp", 'var source = text ?? Errors.Host<string>(null, "native call returned NULL");')
        self.fires("ERR-TEXT", "java", 'body.put("error", "native call returned NULL");\nthrow Errors.fromEnvelope(body);')
        self.fires("ERR-TEXT", "rust", 'let text = text.ok_or_else(|| Error::library("native call returned NULL"))?;')

    def test_quiet_for_rusts_envelope_state_requests_and_the_catalogue(self):
        self.quiet("ERR-TEXT", "python", "raise IshError._from_envelope(envelope, cause)")
        self.quiet("ERR-TEXT", "typescript", "throw fromEnvelope(envelope, cause);")
        self.quiet("ERR-TEXT", "go", "return nil, fromEnvelope(parsed.Code, parsed.Error, details)")
        self.quiet("ERR-TEXT", "csharp", "Errors.Fail(code, message);")
        self.quiet("ERR-TEXT", "java", 'throw Ish.require(subject, "stopped", label);')
        self.quiet("ERR-TEXT", "rust", "Error::from_envelope(&envelope)")
        self.quiet("ERR-TEXT", "python", 'raise host_error("native_null")')
        self.quiet("ERR-TEXT", "java", 'throw HostErrors.raise("native_null", Map.of(), null);')


class ErrCodeTests(Case):
    def test_a_state_only_rust_can_find_is_a_finding_however_it_is_asked(self):
        for lang, source in (
            ("python", 'return refuse("handler", "not_registered", name)'),
            ("typescript", 'return requireState(native, "handler", "not_registered", name);'),
            ("go", 'return Work{err: Require("handler", "not_registered", &name)}'),
            ("csharp", '_ => Runtime.Require<Route>("handler", "not_registered", name)'),
            ("java", 'throw Ish.require("handler", "not_registered", name);'),
            ("rust", 'let handler = table(&name).ok_or_else(|| require("handler", "not_registered", Some(&name)))?;'),
            ("java", 'library().unionVariant("HostRequire", Wire.text(state("not_registered")));'),
            ("java", 'throw Ish.require(subject, "closed", label);'),
            ("python", 'return refuse(subject, "closed", name)'),
            ("python", 'return refuse("event_loop", "stopped")'),
        ):
            self.fires("ERR-CODE", lang, source)

    def test_quiet_for_a_state_the_host_observes(self):
        self.quiet("ERR-CODE", "rust", 'fn run() {\n    tokio::task::spawn_blocking(work).await.map_err(|e| require("blocking task", "failed", None));\n}\n')
        self.quiet("ERR-CODE", "csharp", 'var answer = Entries.TryGetValue(entry, out var open) ? open(entry) : Runtime.Require<string?>("open_entry", "unknown", null);')

    def test_fires_for_a_code_literal_and_for_classification_by_code(self):
        self.fires("ERR-CODE", "go", 'return fromEnvelope("invalid_argument", text, nil)')
        self.fires("ERR-CODE", "csharp", 'return Errors.Host<T>("invalid_argument", error.Message);')
        self.fires("ERR-CODE", "python", 'if error.code == "approval_required":\n    pass')
        self.fires("ERR-CODE", "typescript", 'if (error.code === "approval_required") {}')
        self.fires("ERR-CODE", "java", 'if (error.code().equals("approval_required")) {}')
        self.fires("ERR-CODE", "rust", 'if error.code == "approval_required" {}')

    def test_quiet_for_codes_that_pass_through_and_the_generated_class_table(self):
        self.quiet("ERR-CODE", "go", "return fromEnvelope(parsed.Code, parsed.Error, details)")
        self.quiet("ERR-CODE", "python", "code = envelope.get('code')\nraise IshError._from_envelope(envelope)")
        self.quiet("ERR-CODE", "csharp", '["invalid_argument"] = (code, message, details, cause) => new InvalidArgumentException(code, message, details, cause),')
        self.quiet("ERR-CODE", "csharp", 'throw HostErrors.Of("invalid_argument");')


class DefaultTests(Case):
    def test_fires_for_a_default_in_every_language(self):
        self.fires("DEFAULT", "python", 'value = options.get("timeout", 30)')
        self.fires("DEFAULT", "python", "names = given or []")
        self.fires("DEFAULT", "typescript", "const limit = options.limit ?? 10;")
        self.fires("DEFAULT", "go", "return cmp.Or(value, fallback)")
        self.fires("DEFAULT", "csharp", "var limit = request.Limit ?? 10;")
        self.fires("DEFAULT", "csharp", "public IReadOnlyList<string> Names { get; init; } = [];")
        self.fires("DEFAULT", "java", "int limit = options.getOrDefault(\"limit\", 10);")
        self.fires("DEFAULT", "rust", "let limit = request.limit.unwrap_or(10);")
        self.fires("DEFAULT", "rust", '#[serde(rename = "tools", default)]\npub tools: Vec<Tool>,')
        # a class field with an initialiser (TypeScript, Java) and Jackson's default argument for an absent node
        self.fires("DEFAULT", "typescript", "export class Options {\n  names?: string[] = [];\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  public limit = 10;\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  label: string = \"x\";\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  public List<String> names = new ArrayList<>();\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  private int limit = 10;\n}\n")
        self.fires("DEFAULT", "java", 'String variant = node.path("variant").asText("");')
        self.fires("DEFAULT", "java", "long limit = node.path(\"limit\").asLong(5);")

    def test_a_default_is_a_finding_whatever_the_member_is_called(self):
        # no word on the line sets it aside: a member called `extra`, or a line that mentions one, is judged like any other
        self.fires("DEFAULT", "python", "extra: dict[str, Any] = field(default_factory=dict)")
        self.fires("DEFAULT", "python", "limit = options.get('limit', 10)  # beside extra\nextra = given or [1]")
        self.fires("DEFAULT", "typescript", "const extra = options.extra ?? 5;")
        self.fires("DEFAULT", "rust", "let extra = given.extra.unwrap_or(5);")

    def test_quiet_for_absent_values_and_optional_members(self):
        self.quiet("DEFAULT", "python", "value = options.get('timeout')\nother = given or None")
        self.quiet("DEFAULT", "typescript", "const limit = options.limit ?? null;")
        self.quiet("DEFAULT", "rust", "let v = x.unwrap_or(Json::Null);")
        self.quiet("DEFAULT", "rust", '#[serde(rename = "tools", default, skip_serializing_if = "Option::is_none")]\npub tools: Option<Vec<Tool>>,')
        self.quiet("DEFAULT", "typescript", "export class Session {\n  private raised: string[] = [];\n}\n")
        self.quiet("DEFAULT", "typescript", "function f() {\n  const out: string[] = [];\n  this.items = [];\n}\n")
        self.quiet("DEFAULT", "java", "class Cancellation {\n  private final List<Runnable> listeners = new ArrayList<>();\n}\n")
        self.quiet("DEFAULT", "java", "void f() {\n  List<String> out = new ArrayList<>();\n}\n")
        self.quiet("DEFAULT", "java", 'String variant = node.path("variant").textValue();')


class ValidateTests(Case):
    def test_fires_outside_a_codec_function(self):
        self.fires("VALIDATE", "python", "def prepare(request):\n    if isinstance(request.name, str):\n        pass\n")
        self.fires("VALIDATE", "typescript", 'function check(value) {\n  if (typeof value === "string") { sink(value); }\n}\n')
        self.fires("VALIDATE", "go", "func check(name string) {\n\tif len(name) == 0 {\n\t}\n}\n")
        self.fires("VALIDATE", "csharp", 'class C { void Check(string name) {\n  if (name == "") { }\n} }\n')
        self.fires("VALIDATE", "java", "class C {\n  void check(String name) {\n    if (name.isEmpty()) { }\n  }\n}\n")
        self.fires("VALIDATE", "rust", "fn check(name: &str) {\n    if name.is_empty() {}\n}\n")

    def test_quiet_inside_a_codec_function_and_for_native_status_checks(self):
        self.quiet("VALIDATE", "python", "def decode(hint, data):\n    if isinstance(data, dict):\n        return data\n")
        self.quiet("VALIDATE", "typescript", 'function encode(value) {\n  return typeof value === "bigint" ? 1 : 2;\n}\n')
        self.quiet("VALIDATE", "go", "func marshalOpen(x any) any {\n\tif len(members) == 0 {\n\t}\n\treturn x\n}\n")
        self.quiet("VALIDATE", "go", "func spawn() {\n\tif status != 0 {\n\t}\n}\n")
        self.quiet("VALIDATE", "java", "class C {\n  boolean equals(Object other) {\n    return other instanceof C;\n  }\n}\n")


class VariantTests(Case):
    def test_fires_for_trial_decoding_and_guard_tables(self):
        self.fires("VARIANT", "python", "guard = getattr(variant, 'GUARD', {})")
        self.fires("VARIANT", "csharp", "private static readonly IshVariantGuardAttribute[] Guards = typeof(T).GetCustomAttributes();")
        self.fires("VARIANT", "go", "func decodeUnion(raw []byte, variants []variantDecoder) (any, error) {")
        self.fires("VARIANT", "java", "return Json.firstOf(\"Condition\", node, ConditionAll::decode);")
        self.fires("VARIANT", "rust", ".or_else(|| pick::<ConditionAll>(&json, \"op\", &[]).map(Self::All))")
        self.fires("VARIANT", "typescript", 'throw new X("data did not match any variant of Condition");')

    def test_quiet_for_decoding_on_the_discriminator_rust_wrote(self):
        self.quiet("VARIANT", "python", "kind = data['variant']\nreturn VARIANTS[kind](**data)")
        self.quiet("VARIANT", "go", "switch envelope.Variant {\ncase \"all\":\n}\n")


class RewriteTests(Case):
    def test_fires_for_reordering_merging_and_coercion(self):
        self.fires("REWRITE", "python", "names = sorted(handlers)")
        self.fires("REWRITE", "python", "request = {**request, **fixed}")
        self.fires("REWRITE", "python", "pairs = list(zip(names, handlers))")
        self.fires("REWRITE", "typescript", "names.sort();")
        self.fires("REWRITE", "typescript", "const merged = { ...request, handle: id };")
        self.fires("REWRITE", "typescript", "return Number.isSafeInteger(value) ? value : BigInt(context.source);")
        self.fires("REWRITE", "go", "sort.Strings(names)")
        self.fires("REWRITE", "csharp", "var names = handlers.Keys.OrderBy(k => k).ToList();")
        self.fires("REWRITE", "csharp", "request = request with { Handle = id };")
        self.fires("REWRITE", "java", "List<String> names = keys.stream().sorted().toList();")
        self.fires("REWRITE", "rust", "names.sort();")

    def test_a_first_wins_dedupe_of_routes_or_handlers_is_found_in_every_language(self):
        for lang, source in {
            "python": "for item in given:\n    handler = answer(item)\n    if handler not in routes:\n        routes[handler] = item_route(item)\n",
            "typescript": "for (const item of given) {\n  if (!routes.has(item.name)) {\n    routes.set(item.name, route(item));\n  }\n}\n",
            "go": "for _, item := range given {\n\tif _, ok := routes[item.Name]; !ok {\n\t\troutes[item.Name] = route(item)\n\t}\n}\n",
            "csharp": "foreach (var item in given)\n{\n    if (!routes.ContainsKey(item.Name))\n    {\n        routes[item.Name] = Route(item);\n    }\n}\n",
            "java": "for (Tool item : given) {\n    if (!routes.containsKey(item.getName())) {\n        routes.put(item.getName(), route(item));\n    }\n}\n",
            "rust": "for item in given {\n    if !routes.contains_key(&item.name) {\n        routes.insert(item.name.clone(), route(item));\n    }\n}\n",
        }.items():
            self.fires("REWRITE", lang, source)
        for lang, source in {
            "python": "routes.setdefault(handler, item_route(item))\n",
            "typescript": "routes[name] ??= route(item);\n",
            "csharp": "routes.TryAdd(name, Route(item));\n",
            "java": "routes.putIfAbsent(name, route(item));\n",
            "rust": "routes.entry(name).or_insert(route(item));\n",
        }.items():
            self.fires("REWRITE", lang, source)

    def test_a_test_for_absence_that_does_not_insert_is_not_a_dedupe(self):
        for lang, source in {
            "python": "if handler not in routes:\n    raise_unknown(handler)\n",
            "typescript": "if (!routes.has(name)) {\n  throw unknown(name);\n}\n",
            "go": "if _, ok := routes[name]; !ok {\n\treturn unknown(name)\n}\n",
            "csharp": "if (!routes.ContainsKey(name))\n{\n    throw Unknown(name);\n}\n",
            "java": "if (!routes.containsKey(name)) {\n    throw unknown(name);\n}\n",
            "rust": "if !routes.contains_key(&name) {\n    return Err(unknown(&name));\n}\n",
        }.items():
            self.quiet("REWRITE", lang, source)
        self.quiet("REWRITE", "python", "if handler not in routes:\n    pass\nother[handler] = 1\n" + "\n" * 4)  # another container, out of the window
        self.quiet("REWRITE", "python", "# routes.setdefault(a, b)\ntext = \"routes.update(x)\"\n")  # comments and strings are not code

    def test_merging_route_tables_and_reversing_a_list_are_found_in_every_language(self):
        for lang, source in {
            "python": "routes.update(stored_routes(owner))\n",
            "typescript": "Object.assign(routes, stored);\n",
            "go": "maps.Copy(routes, stored)\n",
            "csharp": "var all = tools.Concat(stored).ToList();\n",
            "java": "routes.putAll(stored);\n",
            "rust": "routes.extend(stored);\n",
        }.items():
            self.fires("REWRITE", lang, source)
        self.fires("REWRITE", "typescript", "const merged = { ...tools };\n")
        self.fires("REWRITE", "python", "order.reverse()\n")
        self.fires("REWRITE", "rust", "let order: Vec<_> = names.iter().rev().collect();\n")
        self.fires("REWRITE", "java", "Collections.reverse(names);\n")

    def test_a_merge_the_description_proves_disjoint_is_quiet_and_an_unproved_claim_is_a_finding(self):
        marked = {"rust": RUST_FILL}
        for lang, source in marked.items():
            self.quiet("REWRITE", lang, source)
            self.fires("REWRITE", lang, source.replace("request-keys", "no-such-proof"))
            self.fires("REWRITE", lang, source.replace("disjoint: request-keys", "same as the others"))
        # the proof is about the Rust option rows: the same marked merge of the same names in another language has no such tables
        for lang, source in {
            "python": "# disjoint: request-keys\nlayer.update(row)\n",
            "typescript": "// disjoint: request-keys\nObject.assign(layer, row);\n",
            "go": "// disjoint: request-keys\nmaps.Copy(layer, row)\n",
            "csharp": "// disjoint: request-keys\nlayer.AddRange(row);\n",
            "java": "layer.putAll(row); // disjoint: request-keys\n",
        }.items():
            self.fires("REWRITE", lang, source)
        # the proof is recomputed: when it stops holding the very same marked line is a finding again
        saved = dict(gate._PROOFS)
        try:
            gate._PROOFS.clear()
            gate._PROOFS.update({"request-keys": "2 method(s) write one key from two sources"})
            for lang, source in marked.items():
                self.fires("REWRITE", lang, source)
        finally:
            gate._PROOFS.clear()
            gate._PROOFS.update(saved)

    def test_a_disjoint_proof_binds_variables_that_come_from_the_expected_sources_in_the_same_function(self):
        # the shape of the real site is quiet; the same statements with the same names are findings when the function takes the names from elsewhere
        self.quiet("REWRITE", "rust", RUST_FILL)
        self.fires("REWRITE", "rust", RUST_FILL.replace("layer: &mut serde_json::Map<String, Json>", "layer: &mut Vec<String>"))  # layer is another collection
        self.fires("REWRITE", "rust", RUST_FILL.replace("for row in rows", "for row in other"))  # row is not the option row of the call
        self.fires("REWRITE", "rust", RUST_FILL.replace("rows: impl IntoIterator<Item = Row>", "rows: Vec<String>"))
        # a marked line outside any function names no source at all
        self.fires("REWRITE", "rust", "// disjoint: request-keys\nlayer.extend(row?.map(|(key, value)| (key.to_string(), value)));\n")
        self.quiet("REWRITE", "python", PY_STRUCT_WIRE)
        self.fires("REWRITE", "python", PY_STRUCT_WIRE.replace("wire: dict[str, Any] = {}", "wire = already_filled(obj)"))  # not an empty wire form
        self.fires("REWRITE", "python", PY_STRUCT_WIRE.replace("plan = _plan(type(obj))", "plan = foreign_plan"))  # not the type's own plan
        self.fires("REWRITE", "python", PY_STRUCT_WIRE.replace("_struct_wire(obj: Any)", "_struct_wire(value: Any)"))
        self.quiet("REWRITE", "python", PY_ENTRY_REQUEST)
        self.fires("REWRITE", "python", PY_ENTRY_REQUEST.replace("request = wire_members(", "request = other_members("))
        self.fires("REWRITE", "python", PY_ENTRY_REQUEST.replace("nested: dict[str, list[str]]", "nested: list[str]"))
        self.quiet("REWRITE", "java", JAVA_EXTRA)
        self.fires("REWRITE", "java", JAVA_EXTRA.replace("Set<String> known", "List<String> known"))
        self.fires("REWRITE", "java", JAVA_EXTRA.replace("JsonNode node", "JsonNode other").replace("node.properties", "other.properties"))
        # an emitter's fragment shows no function: it is judged in the generated code, where the function is
        self.assertNotIn("REWRITE", rules("python", "wire.update(_extra_members(obj, plan))  # disjoint: struct-keys\n", "emitter"))
        self.assertIn("REWRITE", rules("python", "wire.update(_extra_members(obj, plan))  # disjoint: struct-keys\n", "generated"))

    def test_the_proofs_hold_for_the_description_and_the_core_and_each_fails_on_an_overlap(self):
        gate._PROOFS.clear()
        proofs = gate.disjoint_proofs()
        self.assertEqual(set(proofs), {"request-keys", "nested-parents", "reserved-names", "struct-keys", "callback-args", "held-members"})
        self.assertEqual({k: v for k, v in proofs.items() if v is not None}, {}, "every proof holds on the current description and core")
        # non-vacuity: an overlap in a copy of the description is reported
        import json
        real = json.loads((gate.ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
        method = next(m for c in real["classes"].values() for m in c["methods"] if m["params"] and any(p["kind"] == "member" for p in m["params"]))
        key = next(p["key"] for p in method["params"] if p["kind"] == "member")
        method["call"].setdefault("fixed", {})[key] = 1
        original = gate.Path.read_text
        text = json.dumps(real)
        def patched(self, *a, **k):
            return text if self.name == "api.json" else original(self, *a, **k)
        gate.Path.read_text = patched
        try:
            gate._PROOFS.clear()
            self.assertIsNotNone(gate.disjoint_proofs()["request-keys"])
        finally:
            gate.Path.read_text = original
            gate._PROOFS.clear()

    def test_literal_keys_written_out_are_not_a_merge_of_two_tables(self):
        self.quiet("REWRITE", "python", "body.update(code=error.code, details=error.raw)\n")
        self.fires("REWRITE", "python", "body.update(extra)\n")
        self.quiet("REWRITE", "typescript", "Object.assign(body, { code: error.code, details: error.raw });\n")
        self.fires("REWRITE", "typescript", "Object.assign(body, { ...extra, code: error.code });\n")
        self.quiet("REWRITE", "java", "body.putAll(Map.of(\"code\", code));\n")

    def test_a_slot_made_from_nothing_is_a_lazy_resource_and_one_read_from_a_source_is_a_finding(self):
        quiet = {
            "typescript": ["registerKoffi ??= (() => {\n  return koffi.disposable(\"a\", (ptr: unknown) => free(ptr));\n})();\n",
                           "this.keeper ??= new MessageChannel().port1.on(\"m\", () => undefined);\n", "return (shared ??= new Host(native));\n",
                           "this.scratch ??= [];\n"],
            "csharp": ["return _cell ??= Create();\n", "_gate ??= new Lock();\n"],
            "python": ["if self._cell is None:\n    self._cell = HandleCell(handle)\n", "if self._scratch is None:\n    self._scratch = {}\n"],
            "go": ["if c.core == nil {\n\tc.core = &Core{}\n}\n", "if c.core == nil {\n\tc.core = NewCore()\n}\n",
                   "if out == nil {\n\tout = map[string]bool{}\n}\n", "if c.done == nil {\n\tc.done = make(chan struct{})\n}\n"],
            "java": ["if (core == null) {\n    core = new Core();\n}\n"],
            "rust": ["let pull = slot.get_or_insert_with(|| {\n    let s = this.clone();\n    Box::pin(async move { s.next_async().await })\n});\n",
                     "let rt = cell.get_or_init(|| Builder::new_multi_thread().build().unwrap());\n"],
        }
        fires = {
            "typescript": ["registerKoffi ??= (() => {\n  return pick(answer.root);\n})();\n", "this.root ??= answer.root();\n", "this.root ??= answer.root;\n", "this.root ??= new Foo(answer.root);\n", "this.root ??= pick(given, answer);\n",
                           "this.pending ??= this.createAsync!().then((id) => id);\n",
                           "this.items ??= [];\n", "this.port ??= new MessageChannel();\n"],  # a member is not the SDK's to fill
            "csharp": ["_root ??= answer.Root;\n"],
            "python": ["if self.root is None:\n    self.root = created.root\n", "if self.root is None:\n    self.root = getattr(created, name)\n",
                       "if self._items is None:\n    self._items = {}\n"],
            "go": ["if root == nil {\n\troot = answer.Root\n}\n", "if err == nil {\n\terr = encodeErr\n}\n", "if c.token == nil {\n\tc.token = other.mint()\n}\n",
                   "if c.token == nil {\n\tc.token = c.mint()\n}\n"],
            "java": ["if (root == null) {\n    root = answer.getRoot();\n}\n"],
            "rust": ["let r = slot.get_or_insert_with(|| {\n    answer.root.clone()\n});\n", "let r = slot.get_or_insert_with(|| answer.root.clone());\n"],
        }
        for lang, sources in quiet.items():
            for source in sources:
                self.quiet("REWRITE", lang, source)
        for lang, sources in fires.items():
            for source in sources:
                self.fires("REWRITE", lang, source)

    def test_a_disjoint_marker_excuses_only_the_merge_of_the_tables_its_proof_is_about(self):
        # the proof holds (request-keys), yet the marked merge is of other variables: the marker says nothing about them
        for lang, source in {
            "python": "# disjoint: request-keys\nrequest.update(wire_members(options))\n",
            "typescript": "// disjoint: request-keys\nObject.assign(request, wireMembers(options));\n",
            "go": "// disjoint: request-keys\nmaps.Copy(request, wireMembers(options))\n",
            "csharp": "// disjoint: request-keys\nrequest.AddRange(WireMembers(options));\n",
            "java": "request.putAll(wireMembers(options)); // disjoint: request-keys\n",
            "rust": "request.extend(wire_members(options)); // disjoint: request-keys\n",
        }.items():
            self.fires("REWRITE", lang, source)
        # the right target with another source, and the right source into another target, are findings too
        self.fires("REWRITE", "python", "# disjoint: request-keys\nlayer.update(other)\n")
        self.fires("REWRITE", "python", "# disjoint: request-keys\nother.update(row)\n")
        self.fires("REWRITE", "python", "# disjoint: request-keys\nrow.update(layer)\n")
        # a proof cited for the tables of another proof
        self.fires("REWRITE", "python", "# disjoint: reserved-names\nlayer.update(row)\n")
        routes = ("def compose(fields: list, members: dict) -> dict:\n    members = {f: 1 for f in fields}\n    routes = primitive_routes(fields, members)\n"
                  "    routes.update(callback_routes(fields, members))  # disjoint: reserved-names\n    return routes\n")
        self.quiet("REWRITE", "python", routes)
        self.fires("REWRITE", "python", routes.replace("routes = primitive_routes(fields, members)", "routes = {}"))
        self.quiet("REWRITE", "python", PY_STRUCT_WIRE)
        self.fires("REWRITE", "python", PY_STRUCT_WIRE.replace("_extra_members", "other_members"))
        self.fires("REWRITE", "java", "void keep(Object value, JsonNode object, Set<String> known) {\n  Beside aside = beside(value);\n  aside.extras.putAll(other(object, known)); // disjoint: struct-keys\n}\n")
        self.quiet("REWRITE", "java", "void keep(Object value, JsonNode object, Set<String> known) {\n  Beside aside = beside(value);\n  aside.extras.putAll(extra(object, known)); // disjoint: struct-keys\n}\n")
        self.quiet("REWRITE", "python", PY_ENTRY_REQUEST)
        self.fires("REWRITE", "python", PY_ENTRY_REQUEST.replace("request.update(nested_requests(members, nested))", "request.update(wire_members(members))"))

    def test_members_dropped_by_membership_in_another_collection_are_found_in_every_language(self):
        # the SDK sends every member and Rust leaves out what it does not register: a filter by a list is a decision whatever the list is called
        for lang, source in {
            "python": "names = [item.name for item in served if item.name not in unlisted]\n",
            "typescript": "request.names = namesOf(handlers).filter((name) => !skip.includes(name));\n",
            "go": "for _, name := range names {\n\tif slices.Contains(skip, name) {\n\t\tcontinue\n\t}\n\tout = append(out, name)\n}\n",
            "csharp": "body[\"names\"] = table.Keys.Where(n => !new[] { \"a\" }.Contains(n)).ToList();\n",
            "java": "names = names.stream().filter(name -> !skip.contains(name)).toList();\n",
            "rust": "let names: Vec<String> = order.into_iter().filter(|name| !unlisted.contains(&name.as_str())).collect();\n",
        }.items():
            self.fires("REWRITE", lang, source)
        # a drop of the tables a proof is about, with the proof marked, is quiet; the marker on another drop is not
        self.quiet("REWRITE", "python", PY_ENTRY_REQUEST)
        self.fires("REWRITE", "python", PY_ENTRY_REQUEST.replace("members: dict[str, Any]", "members: list"))
        self.fires("REWRITE", "python", "names = [n for n in served if n not in unlisted]  # disjoint: nested-parents\n")
        self.fires("REWRITE", "java", "names = names.stream().filter(name -> !skip.contains(name)).toList(); // disjoint: struct-keys\n")
        self.quiet("REWRITE", "java", JAVA_EXTRA)

    def test_an_indexed_get_or_create_needs_the_nested_parents_proof(self):
        source = "return ((request[parent] ??= {}) as JsonObject);\n"
        self.fires("REWRITE", "typescript", source)
        self.quiet("REWRITE", "typescript", TS_HOLDER)
        self.fires("REWRITE", "typescript", TS_HOLDER.replace("nested-parents", "request-keys"))
        # the slot's variables must be the function's own: the holder's `request` and `parent` parameters
        self.fires("REWRITE", "typescript", TS_HOLDER.replace("request: JsonObject", "request: Other"))
        self.fires("REWRITE", "typescript", TS_HOLDER.replace("parent: string | undefined", "parent: number"))
        self.fires("REWRITE", "typescript", "// disjoint: nested-parents\n" + source)
        # the proof holds, yet the slot is another table's
        self.fires("REWRITE", "typescript", TS_HOLDER.replace("(request[parent]", "(other[parent]"))
        self.quiet("REWRITE", "typescript", TS_HOLDER.replace("request[parent]", 'request["options"]'))
        saved = dict(gate._PROOFS)
        try:
            gate._PROOFS.clear()
            gate._PROOFS.update({"nested-parents": "a wire parent is also a top-level member key"})
            self.fires("REWRITE", "typescript", TS_HOLDER)
        finally:
            gate._PROOFS.clear()
            gate._PROOFS.update(saved)

    def test_concatenating_text_is_not_a_merge_of_tables_but_concatenating_sequences_is(self):
        self.quiet("REWRITE", "csharp", "var text = string.Concat(parts.Select(Escape));\n")
        self.quiet("REWRITE", "csharp", "var text = String.Concat(parts);\n")
        self.fires("REWRITE", "csharp", "var all = tools.Concat(stored).ToList();\n")

    def test_a_method_named_merge_is_not_a_merge_of_data_and_a_copy_loop_is(self):
        for lang, source in {
            "go": "func (c *Scratchpad) mergeImpl(entries any) error {\n\treturn c.call(\"scratchpad.merge\", entries)\n}\n",
            "python": "def merge(self, entries):\n    return call(self, 'scratchpad.merge', entries)\n",
            "typescript": "merge(entries: unknown) {\n  return this.call(\"scratchpad.merge\", entries);\n}\n",
            "csharp": "public void Merge(object entries) => Call(\"scratchpad.merge\", entries);\n",
            "java": "public void merge(Object entries) {\n    call(\"scratchpad.merge\", entries);\n}\n",
            "rust": "pub fn merge(&self, entries: Value) -> Result<(), Error> {\n    self.call(\"scratchpad.merge\", entries)\n}\n",
        }.items():
            self.quiet("REWRITE", lang, source)
        self.quiet("REWRITE", "csharp", "foreach (var kv in stored)\n{\n    other[kv.Value] = 1;\n}\n")  # stores under no key of the loop
        for lang, source in {
            "go": "for k, v := range stored {\n\troutes[k] = v\n}\n",
            "python": "for k, v in stored.items():\n    routes[k] = v\n",
            "typescript": "for (const [k, v] of stored) {\n  routes[k] = v;\n}\n",
            "csharp": "foreach (var kv in stored)\n{\n    routes[kv.Key] = kv.Value;\n}\n",
            "java": "for (var k : stored.keySet()) {\n    routes.put(k, stored.get(k));\n}\n",
            "rust": "for (k, v) in stored {\n    routes.insert(k, v);\n}\n",
        }.items():
            self.fires("REWRITE", lang, source)

    def test_building_one_value_without_merging_tables_is_quiet(self):
        for lang, source in {
            "python": "routes = {item.name: item_route(item) for item in given}\n",
            "typescript": "const routes = new Map(given.map((item) => [item.name, route(item)]));\n",
            "go": "routes := map[string]Route{}\nfor _, item := range given {\n\troutes[item.Name] = route(item)\n}\n",
            "csharp": "var routes = given.ToDictionary(item => item.Name, Route);\n",
            "java": "var routes = new HashMap<String, Route>();\n",
            "rust": "let routes: HashMap<String, Route> = given.into_iter().collect();\n",
        }.items():
            self.quiet("REWRITE", lang, source)

    def test_dropping_members_by_truthiness_is_found_and_naming_the_absent_member_is_quiet(self):
        for lang, source in {
            "python": "request = {key: value for key, value in members.items() if value}\n",
            "typescript": "const present = items.filter(Boolean);\n",
            "csharp": "var kept = members.Where(m => !string.IsNullOrEmpty(m.Value));\n",
            "java": "members.values().removeIf(Objects::isNull);\n",
            "rust": "let kept: Vec<_> = members.iter().filter(|(_, v)| !v.is_empty()).collect();\n",
        }.items():
            self.fires("OMIT", lang, source)
        self.fires("OMIT", "python", "present = list(filter(None, values))\n")
        for lang, source in {
            "python": "request = {key: wire_value(value) for key, value in members.items() if value is not None}\n",
            "typescript": "const present = items.filter((item) => item !== undefined);\n",
            "java": "var kept = members.stream().filter(m -> m != null).toList();\n",
            "rust": "let kept: Vec<_> = members.iter().filter(|m| m.is_some()).collect();\n",
        }.items():
            self.quiet("OMIT", lang, source)

    def test_a_number_kind_is_rusts_answer_not_the_sdks_in_typescript_and_go(self):
        # the decision itself (the magnitude, the lexeme, a rename of the merge) is a finding, whatever it is named
        self.fires("REWRITE", "typescript", "if (!Number.isInteger(value) || source.includes(\".\")) return value;")
        self.fires("REWRITE", "typescript", "return value > Number.MAX_SAFE_INTEGER ? BigInt(source) : value;")
        self.fires("REWRITE", "typescript", "const wide = value >= 2 ** 53;")
        self.fires("REWRITE", "typescript", "if (/[.eE]/.test(source)) return value;")
        self.fires("REWRITE", "typescript", "if (Math.trunc(v) === v) return BigInt(source);")
        self.fires("REWRITE", "typescript", "if (v % 1 === 0) return value;")
        self.fires("REWRITE", "typescript", "const wide = value >= 9007199254740992 || value >= (1n << 53n);")
        self.fires("REWRITE", "typescript", "function bad(source: string) { return BigInt(source); }")
        self.fires("REWRITE", "typescript", "const T = { WideInteger: (_v: unknown, s: string) => BigInt(s) };")
        self.fires("REWRITE", "typescript", 'if (s.includes(".")) return value;')
        self.fires("REWRITE", "go", "if whole.IsInt64() { return whole.Int64() }")
        self.fires("REWRITE", "go", "if strings.ContainsAny(text, \".eE\") { return float }")
        self.fires("REWRITE", "go", 'if strings.Contains(s, ".") { return float }')
        self.fires("REWRITE", "go", "if strings.ContainsRune(s, 'e') { return float }")
        self.fires("REWRITE", "go", 'if bytes.ContainsAny(b, ".eE") { return float }')
        self.fires("REWRITE", "go", "n, err := strconv.Atoi(s)")
        self.fires("REWRITE", "go", "n, err := strconv.ParseInt(s, 10, 64)")
        self.fires("REWRITE", "go", "f, err := strconv.ParseFloat(s, 64)")
        self.fires("REWRITE", "go", "func bad(s string) *big.Int { w, _ := new(big.Int).SetString(s, 10); return w }")
        self.fires("REWRITE", "go", "maps.Copy(base, extra)")
        # number-kind decisions in the other four languages
        self.fires("REWRITE", "python", "if v.is_integer():\n    return int(v)")
        self.fires("REWRITE", "python", "return Decimal(s)")
        self.fires("REWRITE", "python", "if '.' in s:\n    return float(s)")
        self.fires("REWRITE", "csharp", "if (v % 1 == 0) return (long)v;")
        self.fires("REWRITE", "csharp", "var big = BigInteger.Parse(s);")
        self.fires("REWRITE", "java", "if (node.isIntegralNumber()) return node.longValue();")
        self.fires("REWRITE", "java", "return new BigInteger(s);")
        self.fires("REWRITE", "rust", "if v.fract() == 0.0 { return v as i64; }")
        self.fires("REWRITE", "rust", "let n = s.parse::<i64>();")
        # the mapping of the kind Rust named is not a decision
        self.quiet("REWRITE", "typescript", (
            "const EXACT_NUMBER_KINDS = {\n"
            "  Integer64: (_value: unknown, source: string) => BigInt(source),\n"
            "  WideInteger: (_value: unknown, source: string) => BigInt(source),\n"
            "};\n"
            "function decodeExact(_k: string, value: unknown, context: { source: string }): unknown {\n"
            '  const answer = openEnvelope(loadNative().ish_ffi_union_variant("JsonNumber", context.source) as string | null);\n'
            "  return answer.variant;\n"
            "}\n"
        ))
        self.quiet("REWRITE", "go", (
            "var exactNumberKind = map[string]func(json.Number) (any, error){\n"
            '\t"WideInteger": func(n json.Number) (any, error) { whole, _ := new(big.Int).SetString(n.String(), 10); return whole, nil },\n'
            "}\n"
            "func exactNumber(number json.Number) (any, error) {\n"
            '\tkind, err := unionVariant("JsonNumber", []byte(number.String()))\n'
            "\treturn exactNumberKind[kind](number)\n}\n"
        ))

    def test_quiet_for_passing_data_through_unchanged(self):
        self.quiet("REWRITE", "python", "names = list(handlers)\nreturn wire(request)")
        self.quiet("REWRITE", "typescript", "return JSON.stringify(request);")
        self.quiet("REWRITE", "go", "names := make([]string, 0, len(table))")


class PolicyTests(Case):
    def test_fires_for_timing_retry_and_buffer_decisions(self):
        self.fires("POLICY", "python", "time.sleep(0.5)")
        self.fires("POLICY", "python", "pending = queue.Queue(maxsize=64)")
        self.fires("POLICY", "typescript", "setTimeout(done, 1000);")
        self.fires("POLICY", "typescript", "this.failures.size > 4096 && this.failures.delete(first);")
        self.fires("POLICY", "go", "time.Sleep(time.Second)")
        self.fires("POLICY", "go", "events := make(chan Event, 16)")
        self.fires("POLICY", "go", "for attempt := 0; attempt < 3; attempt++ {")
        self.fires("POLICY", "csharp", "await Task.Delay(100);")
        self.fires("POLICY", "csharp", "var options = new JsonDocumentOptions { MaxDepth = 1000 };")
        self.fires("POLICY", "java", "Thread.sleep(10);")
        self.fires("POLICY", "rust", "std::thread::sleep(d);")

    def test_quiet_for_zero_timeouts_and_a_handoff_channel(self):
        self.quiet("POLICY", "python", "run_entry(entry, payload, session, cancel, timeout_ms=0)")
        self.quiet("POLICY", "go", "done := make(chan string, 1)")
        self.quiet("POLICY", "java", "private final Optional<Long> retries;")


class CancellationWaitTests(Case):
    """`Cancellation.wait(timeout)` waits the milliseconds Rust answers with the language's own primitive; no SDK clamps."""

    WAITS = {
        "typescript": ("async wait(timeout?: number): Promise<boolean> {\n  const limit = unionAnswer(native, \"WaitTimeout\", timeout);\n  const timer = setTimeout(done, limit.milliseconds);\n}\n",
                       "function arm(done) {\n  return setTimeout(done, 5);\n}\n"),
        "python": ("def wait(self, timeout=None):\n    return self._event.wait(answer[\"milliseconds\"] / 1000)\n", None),
        "go": ("func (c *Cancellation) waitFor(limit time.Duration) bool {\n\tdeadline, release := context.WithTimeout(context.Background(), limit)\n\treturn true\n}\n", None),
        "csharp": ("public bool Wait(double? timeout = null)\n{\n    _signal.Wait(TimeSpan.FromMilliseconds(ms));\n    return IsCancelled();\n}\n", None),
        "java": ("public boolean wait(Double timeout) {\n  signal.copy().completeOnTimeout(null, ms, TimeUnit.MILLISECONDS).join();\n  return true;\n}\n", None),
        "rust": ("pub fn wait(&self, timeout: Option<f64>) -> bool {\n    self.cv.wait_timeout_while(state, limit, |s| !s.cancelled);\n    true\n}\n", None),
    }
    CLAMPS = {
        "typescript": "async wait(timeout?: number): Promise<boolean> {\n  return new Promise((resolve) => setTimeout(resolve, Math.min(timeout * 1000, 2147483647)));\n}\n",
        "python": "def wait(self, timeout=None):\n    return self._event.wait(min(timeout, 2147483.0))\n",
        "go": "func (c *Cancellation) Wait(timeout *float64) bool {\n\treturn wait(math.Min(*timeout, math.MaxInt32))\n}\n",
        "csharp": "public bool Wait(double? timeout = null)\n{\n    _signal.Wait(TimeSpan.FromSeconds(Math.Clamp(timeout.Value, 0, int.MaxValue / 1000.0)));\n    return true;\n}\n",
        "java": "public boolean wait(Double timeout) {\n  signal.copy().completeOnTimeout(null, Math.max(0, (long) (timeout * 1000)), TimeUnit.MILLISECONDS).join();\n  return true;\n}\n",
        "rust": "pub fn wait(&self, timeout: Option<f64>) -> bool {\n    let limit = timeout.map(|secs| Duration::from_secs_f64(secs.max(0.0)));\n    true\n}\n",
    }

    def test_the_language_wait_primitive_inside_a_wait_callable_is_quiet_in_every_sdk(self):
        for lang, (source, _) in self.WAITS.items():
            self.assertEqual(rules(lang, source) & {"POLICY"}, set(), lang)

    def test_a_timer_outside_a_wait_callable_is_still_a_policy_finding(self):
        self.fires("POLICY", "typescript", self.WAITS["typescript"][1])
        self.fires("POLICY", "typescript", "function tick(done) {\n  setTimeout(done, limit.milliseconds);\n}\n")

    def test_a_clamp_or_limit_the_sdk_adds_to_a_wait_is_a_finding_in_every_sdk(self):
        for lang, source in self.CLAMPS.items():
            self.fires("POLICY", lang, source)
        # manual comparisons, ternaries, and helpers outside wait scope called by wait
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  if (ms > 2147483646) return false;\n}\n")
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  if (timeout < 0 || timeout === Infinity) return false;\n}\n")
        self.fires("POLICY", "typescript", "async wait(timeout?: number): Promise<boolean> {\n  const clamped = ms > 2147483646 ? 2147483646 : ms;\n}\n")
        self.fires("POLICY", "typescript", "function normalizeDelay(ms: number) { return Math.min(ms, 60000); }\nasync wait(timeout?: number): Promise<boolean> {\n  const d = normalizeDelay(timeout ?? 0);\n}\n")
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tif *timeout < 0 {\n\t\treturn false\n\t}\n\treturn true\n}\n")
        self.fires("POLICY", "python", "def normalize_delay(ms):\n    return min(ms, 60000)\ndef wait(self, timeout=None):\n    return self._event.wait(normalize_delay(timeout))\n")

    def test_the_same_arithmetic_outside_a_wait_callable_is_not_a_wait_clamp(self):
        self.quiet("POLICY", "typescript", "function pad(value, width) {\n  return Math.min(value, width);\n}\n")
        self.quiet("POLICY", "go", "func pad(value float64, width float64) float64 {\n\treturn math.Min(value, width)\n}\n")

    def test_a_clamp_against_a_number_is_a_limit_the_sdk_chooses_wherever_it_stands(self):
        self.fires("POLICY", "typescript", "function pad(value) {\n  return Math.min(value, 4);\n}\n")
        self.fires("POLICY", "go", "func pad(value float64) float64 {\n\treturn math.Min(value, 4)\n}\n")


class BranchTests(Case):
    def test_fires_when_a_callable_calls_native_and_raises_its_own_error(self):
        self.fires("BRANCH", "python", 'def call(op):\n    out = native_library().ish_ffi_call(op)\n    raise ValueError("bad thing happened")\n')
        self.fires("BRANCH", "typescript", 'function call(op) {\n  const out = native.ish_ffi_call(op);\n  throw new Error("bad thing happened");\n}\n')
        self.fires("BRANCH", "go", 'func call(op string) error {\n\tout := native.Loaded().Call(op)\n\treturn errors.New("bad thing happened")\n}\n')
        self.fires("BRANCH", "csharp", 'class C {\n  void Call(string op) {\n    var o = Library.Call(op);\n    throw new InvalidOperationException("bad thing happened");\n  }\n}\n')
        self.fires("BRANCH", "java", 'class C {\n  void call(String op) {\n    lib.call(op);\n    throw new IllegalStateException("bad thing happened");\n  }\n}\n')
        self.fires("BRANCH", "rust", 'fn call(op: &str) -> Result<(), Error> {\n    unsafe { ish_core::ffi::ish_ffi_call(op) };\n    Err(Error::library("bad thing happened"))\n}\n')

    def test_quiet_for_rethrowing_rusts_error_and_for_callables_that_do_not_call_native(self):
        self.quiet("BRANCH", "python", "def call(op):\n    try:\n        out = native_library().ish_ffi_call(op)\n    except OSError:\n        raise\n")
        self.quiet("BRANCH", "python", "def call(op):\n    out = native_library().ish_ffi_call(op)\n    raise IshError._from_envelope(envelope, cause)\n")
        self.quiet("BRANCH", "python", 'def check(op):\n    raise ValueError("bad thing happened")\n')
        self.quiet("BRANCH", "typescript", "function call(op) {\n  const out = native.ish_ffi_call(op);\n  throw error;\n}\n")


def lexed(lang: str, text: str):
    return [("template", "<memory>", gate.lex(lang, textwrap.dedent(text)))]


class ForgottenCauseTests(unittest.TestCase):
    """A failure handler that drops a session's causes without Rust's disposition; one correct call elsewhere in the file excuses none."""

    def found(self, lang: str, source: str) -> bool:
        return any(f.rule == "DROPPED" for f in gate.line_findings(lang, gate.lex(lang, source), "template", "x", text=source))

    def test_a_handler_that_forgets_the_causes_is_a_finding(self):
        wrapper = ("class A {\n  *run() {\n    try { yield this.pull(); } catch (error) { this.abandon(%s); throw error; }\n  }\n"
                   "  private abandon(cleanup?: unknown) { this.session.forget(); }\n}\n")
        self.assertTrue(self.found("typescript", wrapper % ""))
        self.assertFalse(self.found("typescript", wrapper % 'streamCursor("disposition", { outcome: "iteration_error" })'))
        step = "func (s *S) step() error {\n\terr := s.advance()\n\tif err != nil {\n\t\t%s\n\t}\n\treturn err\n}\n"
        self.assertTrue(self.found("go", step % "s.session.Forget()"))
        self.assertFalse(self.found("go", step % 'core.Report(s.session.Settle("iteration_error"))'))

    def test_reading_another_member_of_the_details_answer_is_a_finding(self):
        read = 'def typed(error):\n    return error_details(error.code, error.raw)["%s"]\n'
        for member, finding in (("required", True), ("members", True), ("details", False)):
            found = gate.unruled_details("python", gate.lex("python", read % member))
            self.assertEqual(bool(found), finding, member)


class EveryCallableByItselfTests(unittest.TestCase):
    """One callable that does it right excuses no other in the same file."""

    def found(self, judge, sdk: str, *arguments: str, source: str) -> list:
        return [name for *_, name in judge([("template", "x", gate.lex(sdk, source))], *arguments, sdk)]

    SENDER = ('function checkStatus(native, status) {\n  const { failure } = open(native.ish_ffi_union_variant("HostStatus:chunk", encode(status)));\n'
              '  if (failure !== undefined) throw fromEnvelope(failure);\n}\n'
              'function send(native, id, text) {\n  const status = native.ish_ffi_callback_chunk(id, text);\n  checkStatus(native, status);\n}\n')

    def lost(self, second: str) -> list:
        return self.found(gate.lost_statuses, "typescript", "chunk_refused", source=self.SENDER + second)

    def test_a_second_sender_that_drops_the_status(self):
        self.assertEqual(self.lost(""), [])
        self.assertEqual(self.lost('function again(native, id, text) {\n  native.ish_ffi_callback_chunk(id, text);\n'
                                   '  const { failure } = open(native.ish_ffi_union_variant("HostStatus:chunk", encode(0)));\n'
                                   '  if (failure) throw fromEnvelope(failure);\n}\n'), ["again"])

    def test_a_second_sender_that_reads_accepted_and_answers_true(self):
        self.assertEqual(self.lost('function again(native, id, text) {\n  const status = native.ish_ffi_callback_chunk(id, text);\n'
                                   '  const accepted = open(native.ish_ffi_union_variant("HostStatus:chunk", encode(status))).accepted;\n'
                                   '  return true;\n}\n'), ["again"])

    def test_a_second_sender_that_returns_a_comparison_of_the_status(self):
        self.assertEqual(self.lost('function again(native, id, text) {\n  return native.ish_ffi_callback_chunk(id, text) === 0;\n}\n'), ["again"])

    def test_a_returned_status_that_is_judged_in_any_way_is_lost(self):
        call = "native.ish_ffi_callback_chunk(id, text)"
        for returned in (f"0 === {call}", f"{call} > 0", f"0 < {call}", f"!{call}", f"Boolean({call})", f'{call} ? "x" : "y"', f"{call}\n    === 0", f"{call}\n    || 0"):
            with self.subTest(returned):
                self.assertEqual(self.lost(f"function again(native, id, text) {{\n  return {returned};\n}}\n"), ["again"])
        self.assertEqual(self.lost("const again = (native, id, text) => native.ish_ffi_callback_chunk(id, text);\n"), [])

    def test_a_second_opener_without_the_normaliser(self):
        opener = 'function %s(text) {\n  const answer = %s;\n  if (!answer.ok) throw fromEnvelope(answer);\n  return answer.data;\n}\n'
        both = opener % ("openText", "JSON.parse(native.ish_ffi_envelope_normalize(text))") + opener % ("again", "JSON.parse(text)")
        self.assertEqual(self.found(gate.unnormalised_openers, "typescript", source=both), ["again"])

    def test_a_second_loader_without_the_abi_check(self):
        both = ("def load_native(path):\n    library = C.CDLL(path)\n    library.ish_ffi_abi_check(1, 0)\n    return library\n\n\n"
                "def again(path):\n    library = C.CDLL(path)\n    return library\n")
        self.assertEqual(self.found(gate.unchecked_loads, "python", source=both), ["again"])


def sources(**per_sdk: str) -> dict:
    return {sdk: lexed(sdk, text) for sdk, text in per_sdk.items()}


# The kinds Rust answers itself: each SDK asks the union function and raises the answer. Per SDK: the helper that raises the failure
# of a completion status, the one that only reads `accepted`, and a callable with one statement.
ANSWERED = {
    "python": {
        "helpers": 'def _check_status(kind, status):\n    failure = native_union_answer("HostStatus:" + kind, status).get("failure")\n    if failure is not None:\n        raise IshError._from_envelope(failure)\n'
                   'def _host_accepted(kind, status):\n    return native_union_answer("HostStatus:" + kind, status)["accepted"]\n',
        "site": "def {name}(status, data):\n    {body}\n",
        "spawn_failed": '_check_status("spawn", status)', "chunk_refused": '_check_status("chunk", status)',
        "no_handle": 'return native_union_answer("OpenedHandle", data)["handle"]',
        "accepted": '_host_accepted("{status}", status)', "discarded": 'native_union_answer("OpenedHandle", data)',
        "own": 'raise RuntimeError("refused")', "named": 'raise _host_error("{kind}")', "built": 'raise IshError("x", "{kind}")',
        "worded": 'raise RuntimeError("{text}")',
    },
    "typescript": {
        "helpers": 'function checkStatus(kind: string, status: number): void {\n  const { failure } = openEnvelope(native.ish_ffi_union_variant("HostStatus:" + kind, encode(status)));\n  if (failure !== undefined) throw fromEnvelope(failure);\n}\n'
                   'function hostAccepted(kind: string, status: number): boolean {\n  return openEnvelope(native.ish_ffi_union_variant("HostStatus:" + kind, encode(status))).accepted;\n}\n',
        "site": "function {name}(status: number, data: unknown): unknown {{\n  {body}\n}}\n",
        "spawn_failed": 'checkStatus("spawn", status);', "chunk_refused": 'checkStatus("chunk", status);',
        "no_handle": 'return unionAnswer("OpenedHandle", data).handle;',
        "accepted": 'hostAccepted("{status}", status);', "discarded": 'unionAnswer("OpenedHandle", data);',
        "own": 'throw new Error("refused");', "named": 'throw hostError("{kind}");', "built": 'throw new IshError("x", "{kind}");',
        "worded": 'throw new Error("{text}");',
    },
    "go": {
        "helpers": 'func refusedStatus(kind string, status int32) error {\n\tanswer, err := UnionAs[reply]("HostStatus:"+kind, encode(status))\n\tif err != nil || answer.Failure == nil {\n\t\treturn err\n\t}\n\treturn Raise(answer.Failure)\n}\n'
                   'func hostAccepted(kind string, status int32) (bool, error) {\n\tanswer, err := UnionAs[reply]("HostStatus:"+kind, encode(status))\n\treturn answer.Accepted, err\n}\n',
        "site": "func {name}(status int32, data []byte) error {{\n\t{body}\n\treturn nil\n}}\n",
        "spawn_failed": 'if err := refusedStatus("spawn", status); err != nil {\n\t\treturn err\n\t}', "chunk_refused": 'return refusedStatus("chunk", status)',
        "no_handle": 'opened, err := UnionAs[reply]("OpenedHandle", data)\n\tuse(opened, err)',
        "accepted": 'hostAccepted("{status}", status)', "discarded": '_, _ = UnionVariant("OpenedHandle", data)',
        "own": 'return errors.New("refused")', "named": 'return HostError("{kind}", nil, nil)', "built": 'return &IshError{{Code: "{kind}"}}',
        "worded": 'return errors.New("{text}")',
    },
    "csharp": {
        "helpers": 'class H {\n  static void CheckStatus(string kind, int status) {\n    if (Open(Library.UnionVariant("HostStatus:" + kind, Encode(status))).TryGetProperty("failure", out var failure))\n      ErrorTable.Raise<object>(failure);\n  }\n'
                   '  static bool HostAccepted(string kind, int status) {\n    return Open(Library.UnionVariant("HostStatus:" + kind, Encode(status))).GetProperty("accepted").GetBoolean();\n  }\n}\n',
        "site": "class A {{\n  static object {name}(int status, string data) {{\n    {body}\n  }}\n}}\n",
        "spawn_failed": 'Runtime.CheckStatus("spawn", status);', "chunk_refused": 'Runtime.CheckStatus("chunk", status);',
        "no_handle": 'return Open(Library.UnionVariant("OpenedHandle", data)).GetString();',
        "accepted": 'Runtime.HostAccepted("{status}", status);', "discarded": 'Library.UnionVariant("OpenedHandle", data);',
        "own": 'throw new InvalidOperationException("refused");', "named": 'HostErrors.Fail("{kind}", null);',
        "built": 'throw new IshError("x", "{kind}");', "worded": 'throw new InvalidOperationException("{text}");',
    },
    "java": {
        "helpers": 'class H {\n  static void checkStatus(String kind, int status) {\n    Wire.field(Wire.readEnvelope(library.unionVariant("HostStatus:" + kind, text(status))), "failure").ifPresent(failure -> {\n      throw Errors.fromEnvelope(failure);\n    });\n  }\n'
                   '  static boolean hostAccepted(String kind, int status) {\n    return Wire.readEnvelope(library.unionVariant("HostStatus:" + kind, text(status))).path("accepted").booleanValue();\n  }\n}\n',
        "site": "class A {{\n  static Object {name}(int status, String data) {{\n    {body}\n  }}\n}}\n",
        "spawn_failed": 'HostErrors.checkStatus("spawn", status);', "chunk_refused": 'HostErrors.checkStatus("chunk", status);',
        "no_handle": 'return Wire.readEnvelope(library.unionVariant("OpenedHandle", data)).asText();',
        "accepted": 'Wire.hostAccepted("{status}", status);', "discarded": 'library.unionVariant("OpenedHandle", data);',
        "own": 'throw new IllegalStateException("refused");', "named": 'throw HostErrors.raise("{kind}", Map.of(), null);',
        "built": 'throw new IshError("x", "{kind}", Map.of());', "worded": 'throw new IllegalStateException("{text}");',
    },
    "rust": {
        "helpers": 'fn refused(answer: &Json) -> Result<(), Error> {\n    match answer.get("failure") {\n        Some(failure) => Err(from_envelope(failure)),\n        None => Ok(()),\n    }\n}\n'
                   'fn check_status(kind: &str, status: i32) -> Result<(), Error> {\n    refused(&union_answer(&format!("HostStatus:{kind}"), status)?)\n}\n'
                   'fn host_accepted(kind: &str, status: i32) -> bool {\n    union_answer(&format!("HostStatus:{kind}"), status)["accepted"] == true\n}\n',
        "site": "fn {name}(status: i32, data: &str) -> Result<(), Error> {{\n    {body}\n    Ok(())\n}}\n",
        "spawn_failed": 'union_answer("HostStatus:spawn", status).and_then(|answer| refused(&answer))?;',
        "chunk_refused": 'refused(&union_answer("HostStatus:chunk", status)?)?;',
        "no_handle": 'let handle = union_answer("OpenedHandle", data)?;',
        "accepted": 'host_accepted("{status}", status);', "discarded": 'let _ = union_answer("OpenedHandle", data);',
        "own": 'return Err(Error::local("refused"));', "named": 'return Err(host_error("{kind}", None, None));',
        "built": 'return Err(Error::new("x", Some("{kind}")));', "worded": 'return Err(Error::local("{text}"));',
    },
}
SITE_NAMES = {"spawn_failed": ("spawn", "spawn"), "chunk_refused": ("send", "chunk"), "no_handle": ("handle_of", "")}
ANSWER_TEXTS = {"spawn_failed": "ish_ffi_spawn_completion failed with status 6", "chunk_refused": "the model stream chunk was refused",
                "no_handle": "the call answered no handle"}


def answered_site(sdk: str, kind: str, form: str) -> str:
    """The callable that meets `kind` in `sdk`, with the statement of `form` (`good`, or a fault)."""
    spec, (name, status) = ANSWERED[sdk], SITE_NAMES[kind]
    body = spec[kind] if form == "good" else spec[form]
    if form != "good":
        body = body.replace("{kind}", kind).replace("{status}", status).replace("{text}", ANSWER_TEXTS[kind]).replace("{{", "{").replace("}}", "}")
    return spec["site"].format(name=name, body=body)


RELAYED = {
    "library_abi_mismatch": {
        "python": "def _check_abi(opened, major, minor):\n    pointer = opened.ish_ffi_abi_check(major, minor)\n",
        "typescript": "export function checkAbi(native: Native, major: number, minor: number): void {\n  openText(native.ish_ffi_abi_check(major, minor) as string | null, normalize, JSON.parse);\n}\n",
        "go": "func checkAbi(lib *Lib, major, minor uint32) error {\n\tanswer, ok := lib.AbiCheck(major, minor)\n\treturn nil\n}\n",
        "csharp": "class N {\n  private static void CheckAbi() {\n    Runtime.OpenEnvelope(Take(_abi_check(4u, 0u)));\n  }\n}\n",
        "java": "class K {\n  private static Native ready(Native library) {\n    return answered((MemorySegment) invoke(abiCheck, ABI_MAJOR, ABI_MINOR));\n  }\n}\n",
    },
    "envelope_malformed": {
        "python": "def _open_envelope(raw, library):\n    pointer = library.ish_ffi_envelope_normalize(raw)\n",
        "typescript": "export function openEnvelope(text: string) {\n  return openText(text, (raw) => native.ish_ffi_envelope_normalize(raw), parseJson);\n}\n",
        "go": "func openEnvelopeOn(library *native.Lib, text string, answered bool) ([]byte, error) {\n\tnormalised, ok := library.EnvelopeNormalize(text, answered)\n\treturn nil, nil\n}\n",
        "csharp": "class R {\n  public static object OpenEnvelope(string text) {\n    var envelope = ReadEnvelope(Library.EnvelopeNormalize(text));\n    return envelope;\n  }\n}\n",
        "java": "class N {\n  String normalize(String raw) {\n    return take((MemorySegment) invoke(envelopeNormalize, cString(scope, raw)));\n  }\n}\n",
        "rust": "fn decode_envelope(raw: *const c_char) -> Result<(), Error> {\n    let answer = unsafe { take(ish_core::ffi::c_api::ish_ffi_envelope_normalize(raw)) };\n    Ok(())\n}\n",
    },
}


def answered_use(sdk: str, faults: "dict[str, str] | None" = None) -> str:
    """All three kinds as `sdk` meets them; `faults` names the form of a kind that is not met well (`absent`: no callable)."""
    forms = {kind: (faults or {}).get(kind, "good") for kind in SITE_NAMES}
    asked = "".join(answered_site(sdk, kind, form) for kind, form in forms.items() if form != "absent")
    return ANSWERED[sdk]["helpers"] + asked + "".join(per_sdk.get(sdk, "") for per_sdk in RELAYED.values())


# a kind Rust decides is not named: its entry point is called (RELAYED), or its question asked (ANSWERED)
NAMED_KINDS = [k for k in gate.HOST_KINDS if k not in gate.DECIDED_BY_RUST]
CATALOGUE_USE = {
    "python": "\n".join(f'raise host_error("{k}")' for k in NAMED_KINDS) + "\n" + answered_use("python"),
    "typescript": "\n".join(f'throw hostError("{k}");' for k in NAMED_KINDS) + "\n" + answered_use("typescript"),
    "go": "\n".join(f'return hostError("{k}")' for k in NAMED_KINDS) + "\n" + answered_use("go"),
    "csharp": "\n".join(f'HostErrors.Raise("{k}");' for k in NAMED_KINDS) + "\n" + answered_use("csharp"),
    "java": "\n".join(f'throw HostErrors.raise("{k}", Map.of(), null);' for k in NAMED_KINDS) + "\n" + answered_use("java"),
    "rust": "\n".join(f'host_error("{k}");' for k in NAMED_KINDS) + "\n" + answered_use("rust"),
}


class TighterExcuseTests(Case):
    def test_an_observed_state_is_the_two_first_arguments_of_the_question(self):
        self.fires("ERR-CODE", "rust", 'let failure = require("stream", "failed", Some("blocking task"));')
        self.quiet("ERR-CODE", "rust", 'fn run() {\n    tokio::task::spawn_blocking(work).await.map_err(|e| require("blocking task", "failed", None));\n}\n')

    def test_a_text_comparison_is_judged_whatever_the_value_was_bound_to(self):
        self.fires("VALIDATE", "java", 'class C {\n  void pick(String raw) {\n    String kind = unionVariant("Kind", raw);\n    if (kind.equals("tool")) { throw new IllegalStateException(); }\n  }\n}\n')

    def test_an_empty_value_put_into_a_member_is_a_default(self):
        self.assertFalse(gate.made_from_nothing("[]", "this.tools", None, 0))
        self.assertTrue(gate.made_from_nothing("[]", "scratch", None, 0))
        self.assertFalse(gate.made_from_nothing("new ArrayList<>()", "this.tools", None, 0))

    def test_an_empty_text_or_length_is_a_guard_of_a_lazy_slot(self):
        for guard in ('c.name == ""', "len(c.name) == 0"):
            self.fires("REWRITE", "go", "func (c *Cell) label() string {\n\tif %s {\n\t\tc.name = c.choose()\n\t}\n\treturn c.name\n}\n" % guard)

    def test_the_handler_of_a_rust_parse_of_the_answer_words_a_malformed_one(self):
        import decision_syntax

        excused = decision_syntax.parse_handler_lines
        self.assertIn(2, excused("rust", "fn read(answer: Json) {\n    serde_json::from_value(answer).map_err(|error| host_error(error))\n}\n"))
        self.assertFalse(excused("rust", "fn read(given: Json) {\n    decide(given).map_err(|error| host_error(error))\n}\n"))

    def test_a_result_the_loader_keeps_is_judged_as_any_other(self):
        source = "var handle *Lib\n\nfunc pick() *Lib {\n\tif handle != nil {\n\t\treturn handle\n\t}\n\thandle = ask()\n\treturn handle\n}\n"
        from targets import native_library

        found = gate.scan_code("go", source, "generated", native_library.LOADER_FILES["go"])
        self.assertEqual({("REWRITE", 4), ("CACHE", 7)}, {(f.rule, f.line) for f in found})

    def test_a_helper_that_answers_a_value_in_spite_of_its_error_is_a_finding(self):
        self.fires("DROPPED", "go", "func reported[T any](value T, err error) T { Report(err); return value }\n")
        self.quiet("DROPPED", "go", "func reported[T any](_ T, err error) { Report(err) }\n")

    def test_an_answer_of_rust_whose_error_is_thrown_away_is_a_finding(self):
        helper = 'func hostAccepted(kind string, status int32) (bool, error) {\n\treturn ask("HostStatus:"+kind, status)\n}\n'
        def lost(site: str) -> list:
            return gate.swallowed_answers(sources(go=helper + "func serve(id uint64) {\n\t" + site + "\n}\n")["go"], "spawn_failed", "go")
        self.assertTrue(lost('if reported(hostAccepted("spawn", 1)) { done() }'))
        self.assertTrue(lost('accepted, _ := hostAccepted("spawn", 1)'))
        self.assertEqual(lost('accepted, err := hostAccepted("spawn", 1)'), [])

    def test_only_a_subject_and_state_the_host_finds_may_be_worded_by_the_sdk(self):
        self.fires("ERR-CODE", "rust", 'let failure = require("stream", "failed", None);')
        self.fires("ERR-CODE", "csharp", 'Runtime.Require<string?>("runner", "unknown", null);')

    def test_a_local_that_was_assigned_again_is_no_longer_rusts_answer(self):
        self.fires("VALIDATE", "java", 'class C {\n  void pick(String raw) {\n    String kind = unionVariant("Kind", raw);\n    kind = raw;\n    if (kind.equals("tool")) { }\n  }\n}\n')

    def test_a_kept_value_handed_back_early_is_a_lazy_slot_too(self):
        self.fires("REWRITE", "go", "func (c *Cell) label() string {\n\tif c.name != nil { return c.name }\n\tc.name = c.choose()\n\treturn c.name\n}\n")

    def test_an_empty_container_for_an_unset_member_is_a_default(self):
        self.fires("DEFAULT", "java", "class Names {\n  static List<String> of(Map<String, ?> tools) {\n    if (tools == null) {\n      return List.of();\n    }\n    return List.copyOf(tools.keySet());\n  }\n}\n")

    def test_malformed_is_worded_only_where_the_answer_was_asked_for_or_parsed(self):
        def found(source: str) -> list:
            return [f.text for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, "go": CATALOGUE_USE["go"] + source})) if "envelope_malformed" in f.text]

        self.assertTrue(found('func failureOf(text []byte) error {\n\treturn hostError("envelope_malformed")\n}\n'))
        asked = 'func openData(library *Lib, text string) error {\n\tif _, ok := library.EnvelopeNormalize(text, true); !ok {\n\t\treturn hostError("envelope_malformed")\n\t}\n\treturn nil\n}\n'
        self.assertTrue(found(asked))  # asking excuses no line: only the handler of the parse of the answer words it

    def test_the_loader_words_no_failure_of_an_answer_once_a_library_is_loaded(self):
        def found(lang: str, source: str) -> list:
            return [f.text for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, lang: CATALOGUE_USE[lang] + source})) if "with a library loaded" in f.text]

        for lang, old in {
            "rust": 'fn words(code: &str) -> bool {\n    matches!(code, "native_null" | "envelope_malformed")\n}\n',
            "python": 'def normalized(text, library):\n    if not library.ish_ffi_envelope_normalize(text):\n        raise _loader_host_error("native_null", {})\n',
            "typescript": 'function open(answer: string | null): void {\n  if (answer === null) throw loader.hostError("native_null", {});\n}\n',
            "go": 'func openData(library *Lib, text string) error {\n\tif _, ok := library.EnvelopeNormalize(text, true); !ok {\n\t\treturn native.HostError("native_null", nil, nil)\n\t}\n\treturn nil\n}\n',
            "csharp": 'IshException Make(string code)\n{\n    return code is "native_null" or "envelope_malformed" ? Loader(code) : FromRust(code);\n}\n',
            "java": 'class Kernel {\n  private static final Set<String> UNANSWERED = Set.of("native_null", "envelope_malformed");\n}\n',
        }.items():
            with self.subTest(lang):
                self.assertTrue(found(lang, old), old)
                other = old.replace("native_null", "library_not_found").replace("envelope_malformed", "decode_failed")
                # a call of the loader's wording is a finding whatever it is given; a choice between codes only for those of an answer
                self.assertEqual(bool(found(lang, other)), lang in ("python", "typescript", "go"), other)

    def test_every_callable_that_makes_a_status_or_open_call_asks_rust(self):
        silent = 'func push(lib *Lib, id uint64, text string) int32 {\n\tstatus := lib.CallbackChunk(id, text)\n\treturn status + 1\n}\n'
        found = [f.text for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, "go": CATALOGUE_USE["go"] + silent}))]
        self.assertTrue(any(text.startswith("chunk_refused") and "push" in text for text in found), found)
        opened = 'func retain(open func(string, uintptr, uint32) (string, bool), text string, handle uintptr) {\n\tanswer, _ := open(text, handle, 0)\n\tkeep(answer)\n}\n'
        found = [f.text for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, "go": CATALOGUE_USE["go"] + opened}))]
        self.assertTrue(any(text.startswith("no_handle") and "retain" in text for text in found), found)


    def test_an_open_call_that_invokes_the_entry_it_is_given_asks_rust(self):
        opened = 'class Calls {\n  void retain(String entry, String payload) {\n    String answer = invoke(entry, payload, notifier);\n    keep(answer);\n  }\n}\n'
        found = [f.text for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, "java": CATALOGUE_USE["java"] + opened}))]
        self.assertTrue(any(text.startswith("no_handle") and "retain" in text for text in found), found)

    def test_the_status_of_work_that_answers_later_is_handed_to_rusts_await_question(self):
        bare = {"csharp": "Library.CallbackAnswersLater(id);", "java": "library.callbackAnswersLater(id);", "go": "native.Loaded().CallbackAnswersLater(id)",
                "python": "native.ish_ffi_callback_answers_later(id)", "typescript": "this.native.ish_ffi_callback_answers_later(id);",
                "rust": "ish_core::ffi::ish_ffi_callback_answers_later(id);"}
        for sdk, line in bare.items():
            with self.subTest(sdk=sdk):
                found = gate.plumbing_findings(sources(**{**CATALOGUE_USE, sdk: CATALOGUE_USE[sdk] + "\n" + line + "\n"}))
                self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in found], [(sdk, "async_handler_in_sync_call")], found)
        wrapper = CATALOGUE_USE["go"] + "\nreturn int32(C.ish_go_callback_answers_later(l.p, C.uint64_t(id)))\n"
        self.assertEqual(gate.plumbing_findings(sources(**{**CATALOGUE_USE, "go": wrapper})), [])
        judged = CATALOGUE_USE["go"] + "\nreturn int32(C.ish_go_callback_answers_later(l.p, C.uint64_t(id))) == 0\n"
        self.assertEqual([f.text.split(":")[0] for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, "go": judged}))], ["async_handler_in_sync_call"])
        read = {"java": 'return Wire.hostAccepted("await", library.callbackAnswersLater(id));', "rust": "host_completion_accepted(ish_ffi_callback_answers_later(id)).then(start)",
                "go": "return lib.CallbackAnswersLater(id)", "csharp": "return _callback_answers_later(id);",
                "typescript": 'return this.hostAccepted("await", this.native.ish_ffi_callback_answers_later(id));'}
        for sdk, line in read.items():
            with self.subTest(sdk=sdk, form="read"):
                self.assertEqual(gate.plumbing_findings(sources(**{**CATALOGUE_USE, sdk: CATALOGUE_USE[sdk] + "\n" + line + "\n"})), [])


class GeneratedSourcesTests(Case):
    def test_the_c_bridge_of_the_go_sdk_is_scanned_like_every_other_sdk_source(self):
        names = {path.name for path in gate.generated_files("go")}
        self.assertIn("bridge.c", names)
        self.assertIn("loader.go", names)


class PlumbingTests(Case):
    def test_quiet_when_all_six_read_every_kind_from_the_catalogue(self):
        self.assertEqual(gate.plumbing_findings(sources(**CATALOGUE_USE)), [])

    def test_fires_for_a_plumbing_text_the_sdk_words_and_for_a_kind_one_sdk_does_not_read(self):
        words = dict(CATALOGUE_USE)
        words["python"] += '\nraise IshError._from_envelope({"error": "native call returned NULL"})'
        found = gate.plumbing_findings(sources(**words))
        self.assertTrue(any(f.sdk == "python" and "native_null" in f.text for f in found), found)
        missing = dict(CATALOGUE_USE)
        missing["go"] = missing["go"].replace(answered_site("go", "spawn_failed", "good"), "")
        found = gate.plumbing_findings(sources(**missing))
        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in found], [("go", "spawn_failed")])

    def test_go_host_error_on_is_the_catalogue_and_a_worded_text_beside_it_is_still_a_finding(self):
        on = dict(CATALOGUE_USE)
        on["go"] = "\n".join(f'return HostErrorOn(library, "{k}", nil, nil)' for k in NAMED_KINDS) + "\n" + answered_use("go")
        self.assertEqual(gate.plumbing_findings(sources(**on)), [])
        on["go"] += '\nreturn errors.New("native call returned NULL")'
        found = gate.plumbing_findings(sources(**on))
        self.assertTrue(any(f.sdk == "go" and "native_null" in f.text for f in found), found)

    def loader_worded(self, lang: str, source: str) -> list:
        return [f for f in gate.plumbing_findings(sources(**{**CATALOGUE_USE, lang: CATALOGUE_USE[lang] + source})) if "with a library loaded" in f.text]

    def test_outside_the_loader_every_call_of_its_wording_is_a_finding_unless_it_stands_where_no_library_is_loaded(self):
        allowed = {
            "go": 'func words(code string) error {\n\tif native.Loaded() == nil {\n\t\treturn native.HostError(code, nil, nil)\n\t}\n\treturn ofRust(code)\n}\n',
            "python": 'def words(code):\n    library = loaded()\n    if library is None:\n        return _loader_host_error(code, {})\n    return _of_rust(library, code)\n',
            "typescript": 'function words(code: string): Error {\n  if (loader.loaded() === undefined) {\n    return loader.hostError(code, {});\n  }\n  return ofRust(code);\n}\n',
        }
        for lang, source in allowed.items():
            with self.subTest(lang):
                self.assertEqual(self.loader_worded(lang, source), [])
        self.assertEqual(self.loader_worded("go", 'func words(code string) error {\n\tif library := native.Loaded(); library == nil {\n\t\treturn native.HostError(code, nil, nil)\n\t}\n\treturn nil\n}\n'), [])
        refused = {
            "the test goes the wrong way, inside its block": 'if native.Loaded() != nil {\n\t\treturn native.HostError(code, nil, nil)\n\t}\n\treturn ofRust(code)',
            "the test goes the wrong way, after its block": 'if native.Loaded() == nil {\n\t\treturn ofRust(code)\n\t}\n\treturn native.HostError(code, nil, nil)',
            "only a nested branch leaves": 'if native.Loaded() != nil {\n\t\tif code == "" {\n\t\t\treturn nil\n\t\t}\n\t}\n\treturn native.HostError(code, nil, nil)',
            "the other branch of the test": 'if native.Loaded() == nil {\n\t\tnote()\n\t} else {\n\t\treturn native.HostError(code, nil, nil)\n\t}\n\treturn nil',
            "a code of a map": 'return native.HostError(kinds["a"], nil, nil)',
            "a code a function answers": 'return native.HostError(kind(), nil, nil)',
            "a code of a member": 'failure.Code = "native_null"\n\treturn native.HostError(failure.Code, nil, nil)',
            "a code that is a literal": 'return native.HostError("library_not_found", nil, nil)',
            "no call, the wording handed on": 'word := native.HostError\n\treturn word(code, nil, nil)',
        }
        for name, body in refused.items():
            with self.subTest(name):
                self.assertTrue(self.loader_worded("go", f"func words(code string) error {{\n\t{body}\n}}\n"), body)
        plain = {
            "python": ['def words(code):\n    if not loaded():\n        return _loader_host_error(code, {})\n    return of_rust(code)\n',
                       'def words(code):\n    return _loader_host_error(code, {}) if loaded() is None else of_rust(code)\n',
                       'def words(code):\n    return of_rust(code) if loaded() is not None else _loader_host_error(code, {})\n'],
            "typescript": ['function words(code: string): Error {\n  if (loader.loadedNative() === undefined) {\n    return loader.hostError(code, {});\n  }\n  return ofRust(code);\n}\n',
                           'function words(code: string): Error {\n  return loaded() === undefined ? loader.hostError(code, {}) : ofRust(code);\n}\n',
                           'function words(code: string): Error {\n  return loaded() !== undefined ? ofRust(code) : loader.hostError(code, {});\n}\n'],
        }
        for lang, samples in plain.items():
            for source in samples:
                with self.subTest(source):
                    self.assertEqual(self.loader_worded(lang, source), [])
        for lang, source in (("python", 'def words(code):\n    return of_rust(code) if loaded() is None else _loader_host_error(code, {})\n'),
                             ("typescript", 'function words(code: string): Error {\n  return loaded() === undefined ? ofRust(code) : loader.hostError(code, {});\n}\n')):
            with self.subTest("the loaded side", lang=lang):
                self.assertTrue(self.loader_worded(lang, source), source)

    def test_the_wording_under_another_name_or_by_a_string_key_is_a_finding(self):
        for lang, source in (("python", 'from ._loader import _host_error as other\n'),
                             ("python", 'from ._loader import _host_error\n'),
                             ("python", 'def words():\n    return _loader._host_error("native_null", {}, None)\n'),
                             ("python", 'def words():\n    return getattr(_loader, "_host_error")\n'),
                             ("typescript", 'import { hostError as word } from "./native.js";\n'),
                             ("typescript", 'function words(): Error {\n  return loader["hostError"]("native_null");\n}\n'),
                             ("go", 'import other "example.com/ish/internal/native"\n')):
            with self.subTest(source):
                self.assertTrue(self.loader_worded(lang, source), source)
        self.assertEqual(self.loader_worded("python", 'from ._loader import _host_error as _loader_host_error\n'), [])
        self.assertEqual(self.loader_worded("go", 'import "example.com/ish/internal/native"\n'), [])

    def test_a_function_of_the_loaders_own_file_that_hands_any_code_to_the_wording_is_the_wording(self):
        def found(own: str) -> list:
            loader = ("template", gate.loader_template("go"), gate.lex("go", own))
            caller = ("file", "sdks/go/internal/core/words.go", gate.lex("go", 'func words() error {\n\treturn native.Words("native_null")\n}\n'))
            return gate.unguarded_wordings("go", caller[0], caller[1], caller[2], gate.loader_wrappers("go", [loader, caller]))

        self.assertTrue(found('func Words(code string) *Failure {\n\treturn HostError(code, nil, nil)\n}\n'))
        twice = 'func inner(code string) *Failure {\n\treturn HostError(code, nil, nil)\n}\n\nfunc Words(code string) *Failure {\n\treturn inner(code)\n}\n'
        self.assertTrue(found(twice))
        self.assertTrue(found('func Words(code string) *Failure { return HostError(code, nil, nil) }\n'))
        self.assertEqual(found('func Words(code string) *Failure {\n\tif Loaded() == nil {\n\t\treturn HostError(code, nil, nil)\n\t}\n\treturn ofRust(code)\n}\n'), [])

    def test_the_emitter_of_the_loader_is_judged_as_the_loader_is(self):
        line = gate.lex("go", 'return HostError("native_null", nil, nil)')[0]
        self.assertEqual(gate.loader_wording("go", "emitter", "sdks/generator/emit/go_native_loader.py", line), "native_null")
        self.assertIsNone(gate.loader_wording("go", "emitter", "sdks/generator/emit/go_classes.py", line))
        self.assertTrue(gate.own_loader_file("go", "emitter", "sdks/generator/emit/go_native_loader.py"))
        self.assertFalse(gate.own_loader_file("go", "emitter", "sdks/generator/emit/go_classes.py"))
        self.assertFalse(gate.own_loader_file("go", "emitter", "sdks/generator/emit/go_native.py"))
        self.assertTrue(gate.own_loader_file("typescript", "emitter", "sdks/generator/emit/typescript_native.py"))

    def test_an_observed_state_is_asked_only_where_its_failure_is_handled(self):
        ask = 'let failure = require("blocking task", "failed", None);'
        handled = "async fn run() {\n    tokio::task::spawn_blocking(work).await.map_err(|e| {\n        %s\n    });\n}\n" % ask
        helper = "fn unfinished() {\n    %s\n}\nasync fn run() {\n    tokio::task::spawn_blocking(work).await.map_err(|e| unfinished());\n}\n" % ask
        self.quiet("ERR-CODE", "rust", handled)
        self.quiet("ERR-CODE", "rust", helper)
        self.fires("ERR-CODE", "rust", "fn run() {\n    %s\n}\n" % ask)
        self.fires("ERR-CODE", "rust", helper + "fn other() {\n    unfinished();\n}\n")
        lookup = 'class C {\n  string Open(string entry) => Entries.TryGetValue(entry, out var open) ? %s : %s;\n}\n'
        asked = 'Require<string>("open_entry", "unknown", null)'
        self.quiet("ERR-CODE", "csharp", lookup % ("open(entry)", asked))
        self.fires("ERR-CODE", "csharp", lookup % (asked, "null"))
        self.fires("ERR-CODE", "csharp", "class C {\n  string Open() => %s;\n}\n" % asked)

    def test_the_rust_crate_has_no_loader_so_every_library_kind_does_not_apply_to_it(self):
        library = {k for k in gate.HOST_KINDS if k.startswith("library_")}
        self.assertTrue(library, "the catalogue has library_* kinds")
        self.assertEqual(gate.NOT_APPLICABLE["rust"], library)
        rust = {**CATALOGUE_USE, "rust": "\n".join(f'host_error("{k}");' for k in NAMED_KINDS if k not in library) + "\n" + answered_use("rust")}
        self.assertEqual(gate.plumbing_findings(sources(**rust)), [])
        # the exemption is for the loader kinds only: a kind the crate has to raise is still required of it
        rust["rust"] = rust["rust"].replace(answered_site("rust", "spawn_failed", "good"), "")
        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in gate.plumbing_findings(sources(**rust))], [("rust", "spawn_failed")])

    # a kind Rust decides (its entry point answers the envelope): the SDK must really call the entry point on the error path
    CALLS = RELAYED
    NOT_CALLS = {
        "python": ['PROTOTYPES = {"ish_ffi_envelope_normalize": (C.c_void_p, [C.c_char_p])}', 'NAME = "ish_ffi_envelope_normalize"', "# pointer = library.ish_ffi_envelope_normalize(raw)",
                   "def ish_ffi_envelope_normalize(raw):", "def dead_helper(raw):\n    return library.ish_ffi_envelope_normalize(raw)\n", "def open_envelope(raw):\n    library.ish_ffi_envelope_normalize(raw)\n"],
        "typescript": ['const symbols = ["ish_ffi_envelope_normalize"];', "// native.ish_ffi_envelope_normalize(raw)", 'const name = "native.ish_ffi_envelope_normalize(raw)";',
                       "function deadHelper(raw: string) { return native.ish_ffi_envelope_normalize(raw); }", "function openEnvelope(raw: string) {\n  native.ish_ffi_envelope_normalize(raw);\n}"],
        "go": ['var symbol = "ish_ffi_envelope_normalize"', "func (l *Lib) EnvelopeNormalize(raw string, given bool) (string, bool) {",
               "func deadHelper(l *Lib, raw string) (string, bool) {\n\treturn l.EnvelopeNormalize(raw, true)\n}", "func openEnvelope(l *Lib, raw string) {\n\tl.EnvelopeNormalize(raw, true)\n}"],
        "csharp": ['const string Symbol = "ish_ffi_envelope_normalize";', "public static string? EnvelopeNormalize(string? raw)",
                   "class R {\n  static string DeadHelper(string raw) { return Library.EnvelopeNormalize(raw); }\n}", "class R {\n  static void OpenEnvelope(string raw) {\n    Library.EnvelopeNormalize(raw);\n  }\n}"],
        "java": ['envelopeNormalize = bind("ish_ffi_envelope_normalize");', "String envelopeNormalize(String raw) {",
                 "class N {\n  String deadHelper(String raw) { return take((MemorySegment) invoke(envelopeNormalize, raw)); }\n}", "class N {\n  void normalize(String raw) {\n    invoke(envelopeNormalize, raw);\n  }\n}"],
        "rust": ['const SYMBOL: &str = "ish_ffi_envelope_normalize";', "pub fn ish_ffi_envelope_normalize(raw: *const c_char) -> *mut c_char {",
                 "fn dead_helper(raw: *const c_char) { let a = ish_ffi_envelope_normalize(raw); }", "fn decode_envelope(raw: *const c_char) {\n    ish_ffi_envelope_normalize(raw);\n}"],
    }

    @staticmethod
    def without(sdk: str, kind: str) -> dict:
        """The catalogue use of all six, except that `sdk` does not read `kind` from the catalogue."""
        use = dict(CATALOGUE_USE)
        kept = use[sdk].replace(RELAYED.get(kind, {}).get(sdk, "\0"), "")
        use[sdk] = "\n".join(line for line in kept.splitlines() if f'"{kind}"' not in line)
        return use

    def test_a_kind_rust_decides_is_satisfied_by_a_real_call_of_its_entry_point(self):
        for kind, per_sdk in self.CALLS.items():
            for sdk, call in per_sdk.items():
                with self.subTest(kind=kind, sdk=sdk):
                    use = self.without(sdk, kind)
                    use[sdk] += "\n" + call
                    self.assertEqual(gate.plumbing_findings(sources(**use)), [])

    def test_a_kind_rust_decides_is_not_satisfied_by_a_string_a_table_a_comment_or_a_declaration(self):
        for kind in self.CALLS:
            for sdk, texts in self.NOT_CALLS.items():
                if sdk == "rust" and kind.startswith("library_"):
                    continue
                for text in texts:
                    with self.subTest(kind=kind, sdk=sdk, text=text):
                        use = self.without(sdk, kind)
                        use[sdk] += "\n" + text
                        found = gate.plumbing_findings(sources(**use))
                        self.assertEqual([(f.sdk, f.text.split(":")[0]) for f in found], [(sdk, kind)])

    def test_no_handle_is_named_by_no_generated_source_and_asked_by_every_sdk(self):
        def generated(**per_sdk: str) -> dict:
            return {sdk: [("generated", "<memory>", gate.lex(sdk, textwrap.dedent(text)))] for sdk, text in per_sdk.items()}

        one = dict(CATALOGUE_USE)
        self.assertEqual(gate.plumbing_findings(generated(**one)), [])
        many = dict(one)
        many["csharp"] += answered_site("csharp", "no_handle", "named")  # a second raising site (an inline `?? Raise`)
        none = dict(one)
        none["python"] = none["python"].replace(answered_site("python", "no_handle", "good"), "")
        found = gate.plumbing_findings(generated(**many)) + gate.plumbing_findings(generated(**none))
        self.assertEqual({(f.sdk, f.text.split(":")[0]) for f in found}, {("csharp", "no_handle"), ("python", "no_handle")})

    def test_a_code_compared_returned_or_raised_outside_the_class_table_is_a_finding(self):
        # the C# code -> class table is the one line that may write the code: it picks the type of what Rust answered
        entry = '["{k}"] = (code, message, details, cause) => new SpawnFailedError(code, message, details, cause),'
        outside = {
            "compared": 'void F(string code) {{\n    if (code == "{k}") G();\n  }}',
            "compared by method": 'bool F(string code) => code.Equals("{k}");',
            "matched": 'void F(string code) {{\n    switch (code) {{ case "{k}": G(); break; }}\n  }}',
            "returned": 'string F() {{\n    return "{k}";\n  }}',
            "given by an arrow": 'string F() => "{k}";',
            "raised": 'void F() {{\n    throw new IshError("{k}", "x");\n  }}',
            "thrown in a table": '["{k}"] = (code, message, details, cause) => throw new SpawnFailedError(code, message, details, cause),',
            "written in a table": '["{k}"] = (code, message, details, cause) => new SpawnFailedError("{k}", message, details, cause),',
            "beside a table entry": entry + ' ["x"] = Raise(),',
        }
        for kind in gate.UNION_QUESTIONS:
            for body, wanted in [(entry, set())] + [(body, {("csharp", kind)}) for body in outside.values()]:
                body = body.format(k=kind)
                with self.subTest(kind=kind, body=body):
                    use = dict(CATALOGUE_USE)
                    use["csharp"] += "class Z {\n  " + body + "\n}\n"
                    found = gate.plumbing_findings(sources(**use))
                    self.assertEqual({(f.sdk, f.text.split(":")[0]) for f in found}, wanted, found)

    def test_an_sdk_that_names_rust_answers_raises_without_asking_or_does_not_relay_is_a_finding(self):
        # per fault: the forms of it, and what the gate must say
        faults = {
            "names the code or the text": (("named", "built", "worded"), ("names a code Rust answers", "answered", "ish_ffi", "chunk was")),
            "raises without asking": (("own",), ("does not ask Rust",)),
            "does not relay": (("absent", "unread"), ("does not ask Rust", "thrown away")),
        }
        for sdk in ANSWERED:
            self.assertEqual(gate.plumbing_findings(sources(**CATALOGUE_USE)), [])
            for kind in gate.UNION_QUESTIONS:
                for fault, (forms, said) in faults.items():
                    for form in forms:
                        form = ("discarded" if kind == "no_handle" else "accepted") if form == "unread" else form
                        with self.subTest(sdk=sdk, kind=kind, fault=fault, form=form):
                            use = dict(CATALOGUE_USE)
                            faulty = answered_use(sdk, {kind: form})
                            if form in ("named", "built", "worded"):  # beside a site that does ask: the naming alone is the fault
                                faulty = answered_use(sdk) + answered_site(sdk, kind, form)
                            use[sdk] = use[sdk].replace(answered_use(sdk), faulty)
                            found = gate.plumbing_findings(sources(**use))
                            self.assertEqual({(f.sdk, f.text.split(":")[0]) for f in found}, {(sdk, kind)}, found)
                            self.assertTrue(all(any(word in f.text for word in said) for f in found), found)

    def test_the_six_texts_of_one_kind_must_be_the_catalogues(self):
        # the same kind worded differently in two SDKs is two findings, whatever the wording
        words = dict(CATALOGUE_USE)
        words["java"] += '\nbody.put("error", "could not load libish_core from " + a);\nthrow Errors.fromEnvelope(body);'
        words["go"] += '\nreturn fromEnvelope("", "could not load the library", nil)'
        found = gate.plumbing_findings(sources(**words))
        self.assertEqual({f.sdk for f in found if f.rule == "PLUMBING"}, {"java", "go"})


def write(root: Path, rel: str, text: str) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(text), encoding="utf-8")


def surface(files: dict[str, str], dirs: tuple = ()) -> list:
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        for rel, text in files.items():
            write(root, rel, text)
        for rel in dirs:
            (root / rel).mkdir(parents=True, exist_ok=True)
        return gate.surface_findings(root)


def rule_names(found) -> list[str]:
    return [f.rule for f in found]


class SurfaceTests(Case):
    def test_internal_reachable_from_the_public_package(self):
        found = surface({"sdks/go/native/native.go": "package native\n", "sdks/typescript/src/agent.ts": "/** @internal */\nexport function composeInput() {}\n"})
        self.assertEqual(sorted(set(rule_names(found))), ["SURF-INTERNAL"])
        self.assertEqual(len(found), 2)
        self.assertEqual(surface({"sdks/go/internal/native/native.go": "package native\n", "sdks/typescript/src/agent.ts": "export function composeInput() {}\n"}), [])

    def test_go_package_functions_other_than_constructors_of_declared_types(self):
        src = "package ish\ntype Error struct{}\nfunc NewError(m string) *Error { return nil }\nfunc OpenThing(o int) {}\nfunc CreateThing() {}\nfunc (c Thing) Run() {}\nfunc helper() {}\n"
        found = surface({"sdks/go/ish/client.go": src})
        self.assertEqual([f.rule for f in found], ["SURF-FUNC", "SURF-FUNC"])
        self.assertEqual(surface({"sdks/go/ish/client.go": "package ish\ntype Error struct{}\nfunc NewError(m string) *Error { return nil }\n"}), [])
        # Negative: New<Type>Async on a type without an async open in the description is still flagged.
        neg = surface({"sdks/go/ish/client.go": "package ish\ntype Error struct{}\nfunc NewErrorAsync(m string) {}\n"})
        self.assertEqual([f.rule for f in neg], ["SURF-FUNC"])

    def test_a_native_type_that_is_only_in_some_sdks(self):
        only = {"sdks/python/src/ish/cancellation.py": "class Cancellation:\n    pass\n", "crates/ish-harness/src/b.rs": "pub type BoxFuture<T> = Pin<Box<T>>;\n"}
        found = surface(only)
        self.assertEqual(sorted(f.text.split(":")[0] for f in found), ["BoxFuture", "Cancellation"])
        # Go has no language future: its exported Future is the async primitive of the language, not an SDK-only type
        self.assertEqual(surface({"sdks/go/ish/f.go": "package ish\ntype Future[T any] struct{}\n"}), [])
        every = {
            "sdks/python/src/ish/c.py": "class Cancellation:\n    pass\n", "sdks/typescript/src/c.ts": "export class Cancellation {}\n",
            "sdks/go/ish/c.go": "package ish\ntype Cancellation struct{}\n", "sdks/csharp/ish/C.g.cs": "public sealed class Cancellation {}\n",
            "sdks/java/src/main/java/io/github/ishharness/Cancellation.java": "public final class Cancellation {}\n", "crates/ish-harness/src/c.rs": "pub struct Cancellation;\n"}
        self.assertEqual(surface(every), [])

    def test_a_language_cancellation_type_in_a_public_signature(self):
        found = surface({
            "sdks/go/ish/a.go": "package ish\nfunc (c IshClient) Run(ctx context.Context, request R) (X, error) {\n}\nfunc (c IshClient) run(ctx context.Context) {\n}\n",
            "sdks/typescript/src/a.ts": "export class A {\n  run(request: R, signal?: AbortSignal): X {}\n  private go(signal?: AbortSignal) {}\n}\n",
            "sdks/csharp/ish/A.g.cs": "public sealed class A {\n  public X Run(R request, CancellationToken cancellationToken = default) { }\n  internal X Go(CancellationToken t) { }\n}\n",
            "crates/ish-harness/src/a.rs": "impl A {\n    pub fn run(&self, cancel: Option<CancellationToken>) {}\n    fn go(cancel: CancellationToken) {}\n}\n"})
        self.assertEqual(sorted(f.sdk for f in found if f.rule == "SURF-CANCEL"), ["csharp", "go", "rust", "typescript"])
        quiet = surface({"sdks/go/ish/a.go": "package ish\nfunc (c IshClient) Run(request R, cancellation *Cancellation) (X, error) {\n}\n"})
        self.assertNotIn("SURF-CANCEL", rule_names(quiet))

    def test_an_open_struct_written_as_an_index_signature(self):
        found = surface({"sdks/typescript/src/types.ts": "export interface Open {\n  name?: string;\n  [extra: string]: unknown;\n}\n"})
        self.assertEqual(rule_names(found), ["SURF-EXTRA"])
        self.assertEqual(surface({"sdks/typescript/src/types.ts": "export interface Open {\n  name?: string;\n  extra?: { [key: string]: unknown };\n}\n"}), [])

    def test_immutable_value_types(self):
        found = surface({"sdks/csharp/ish/T.g.cs": "public sealed record R {\n  public string? A { get; init; }\n  public string? B { get; init; }\n}\n",
                         "sdks/java/src/main/java/io/github/ishharness/R.java": "public final class R {\n  public R withA(String value) { return new R(value, b); }\n  public R withB(String value) { return new R(a, value); }\n}\n",
                         "sdks/java/src/main/java/io/github/ishharness/M.java": "public final class M {\n  private String a;\n  public M withA(String value) {\n    this.a = value;\n    return this;\n  }\n}\n"})
        self.assertEqual(sorted((f.sdk, f.rule) for f in found), [("csharp", "SURF-MUTABLE"), ("java", "SURF-MUTABLE")])
        self.assertEqual(surface({"sdks/csharp/ish/T.g.cs": "public sealed class R {\n  public string? A { get; set; }\n}\n"}), [])

    def test_typescript_members_that_are_not_the_schema_key(self):
        found = surface({"sdks/typescript/src/h.ts": "export interface AgentHandlers {\n  hostPersistence: { [name: string]: ToolHandler };\n  model_provider?: ModelHandler;\n  run(request: R): X;\n}\n"})
        self.assertEqual([(f.rule, f.text) for f in found], [("SURF-CASING", "AgentHandlers.hostPersistence")])


class HandlerContainerTests(Case):
    """The Agent emitter's empty initialisers are exempt only for the string that spells one runtime-described member."""

    SOURCE = textwrap.dedent('''
        def agent_py(self):
            ah = self.d["runtime"]["agent"]
            fields = []
            for f in ah["members"]:
                fields.append(f"    {f['name']}: list[X] = field(default_factory=list)\\n")
            other = f"    {self.unrelated}: list[X] = field(default_factory=list)\\n"
            outside = "    cache: dict = field(default_factory=dict)"
            return fields, other, outside
        ''')

    def test_only_the_string_that_spells_a_member_name_is_a_handler_member(self):
        import ast
        lines = gate.handler_member_lines(ast.parse(self.SOURCE))
        self.assertEqual(len(lines), 1)
        text = self.SOURCE.splitlines()
        self.assertIn("f['name']", text[next(iter(lines)) - 1])

    def test_another_member_of_the_same_emitter_function_is_checked(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write(root, "sdks/generator/emit/python_sdk.py", self.SOURCE)
            found, _ = gate.scan_tree(root, ("python",))
            emitter = [f for f in found if f.origin == "emitter" and f.rule == "DEFAULT"]
            self.assertEqual(len(emitter), 2, [f.text for f in emitter])
            self.assertTrue(all("f['name']" not in f.text for f in emitter))


class TreeTests(Case):
    def test_the_gate_reads_templates_emitters_and_generated_sources_of_a_tree(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            write(root, "sdks/generator/emit/python/runtime.py.txt", "def f():\n    return sorted(x)\n")
            write(root, "sdks/generator/emit/python_x.py", 'def emit():\n    return "    names = sorted(handlers)\\n"\n')
            write(root, "sdks/python/src/ish/agent.py", "def g(x):\n    return x or []\n")
            found, missing = gate.scan_tree(root, ("python",))
            by_origin = {(f.rule, f.origin) for f in found}
            self.assertIn(("REWRITE", "template"), by_origin)
            self.assertIn(("REWRITE", "emitter"), by_origin)
            self.assertIn(("DEFAULT", "generated"), by_origin)
            self.assertEqual(missing, [])
            self.assertEqual(gate.scan_tree(root, ("go",))[1], ["go templates", "go emitters", "go"])


class FailClosedTests(Case):
    def test_a_language_without_templates_emitters_or_generated_sources_is_missing_not_passed(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            # directories exist but hold none of the expected inputs
            for sub in ("sdks/generator/emit/python", "sdks/python/src/ish"):
                (root / sub).mkdir(parents=True)
            write(root, "sdks/generator/emit/python/notes.txt", "x\n")
            write(root, "sdks/python/src/ish/readme.md", "x\n")
            self.assertEqual(gate.scan_tree(root, ("python",))[1], ["python templates", "python emitters", "python"])
            write(root, "sdks/generator/emit/python/runtime.py.txt", "x = 1\n")
            self.assertEqual(gate.scan_tree(root, ("python",))[1], ["python emitters", "python"])
            write(root, "sdks/generator/emit/python_x.py", 'def emit():\n    return "x = 1\\n"\n')
            write(root, "sdks/python/src/ish/agent.py", "x = 1\n")
            self.assertEqual(gate.scan_tree(root, ("python",))[1], [])


class RustFindingsRulingTests(Case):
    def found(self, rule: str, origin: str, source: str) -> bool:
        return any(f.rule == rule for f in gate.line_findings("rust", gate.lex("rust", source), origin, "x.rs"))

    def test_a_filter_next_to_its_complement_is_a_partition_not_a_drop(self):
        both = "let a: Vec<_> = rows.iter().filter(|row| row.0).collect();\nlet b: Vec<_> = rows.iter().filter(|row| !row.0).collect();\n"
        self.assertFalse(self.found("OMIT", "emitter", both))
        self.assertTrue(self.found("OMIT", "emitter", "let a: Vec<_> = rows.iter().filter(|row| row.0).collect();\n"))
        # complement of ANOTHER expression is no partition
        self.assertTrue(self.found("OMIT", "emitter", "let a = rows.iter().filter(|row| row.0).collect();\nlet b = rows.iter().filter(|row| !row.1).collect();\n"))

    def test_a_struct_update_zero_is_absent_only_in_a_class_without_a_required_member(self):
        safe = next(iter(sorted(gate.zero_safe_classes())))
        required = next(n for n in __import__("json").loads((gate.ROOT / "sdks/generator/describe/api.json").read_text())["classes"] if n not in gate.zero_safe_classes())
        text = "impl {} {{\n    fn opened(handle: String) -> Self {{\n        Self {{ lazy: 1, ..Default::default() }}\n    }}\n}}\n"
        self.assertFalse(self.found("DEFAULT", "generated", text.format(safe)))
        self.assertTrue(self.found("DEFAULT", "generated", text.format(required)))
        self.assertTrue(self.found("DEFAULT", "generated", text.format("NotAClass")))

    def test_an_emitters_zero_value_is_judged_in_the_generated_code(self):
        line = "Self { lazy: 1, ..Default::default() }\n"
        self.assertFalse(self.found("DEFAULT", "emitter", line))

    def test_filling_the_value_a_deserialize_impl_builds_is_the_decoders_step_and_nothing_else_is(self):
        body = "impl<'de> Deserialize<'de> for T {\n    fn deserialize<D>(d: D) -> Result<Self, D::Error> {\n        let mut value = W::deserialize(raw)?;\n        value.extra.extend(raw.as_object().into_iter().flatten());\n        Ok(value)\n    }\n}\n"
        self.assertFalse(self.found("REWRITE", "generated", body))
        # the same statement outside a Deserialize impl, in a Serialize impl, or on another receiver is still a merge
        self.assertTrue(self.found("REWRITE", "generated", body.replace("impl<'de> Deserialize<'de> for T", "impl Serialize for T")))
        self.assertTrue(self.found("REWRITE", "generated", body.replace("impl<'de> Deserialize<'de> for T", "impl T")))
        self.assertTrue(self.found("REWRITE", "generated", body.replace("value.extra.extend(", "routes.extend(")))
        # the impl ends: a statement after its closing brace is outside
        self.assertTrue(self.found("REWRITE", "generated", body + "fn later() {\n    value.extra.extend(other);\n}\n"))

    def test_a_filter_and_its_complement_in_one_function_are_a_partition_however_far_apart(self):
        far = "fn split(rows: &[R]) {\n    let a: Vec<_> = rows.iter().filter(|row| row.0).collect();\n" + "    let pad = 1;\n" * 8 + "    let b: Vec<_> = rows.iter().filter(|row| !row.0).collect();\n}\n"
        self.assertFalse(self.found("OMIT", "generated", far))
        other_fn = "fn one(rows: &[R]) {\n    let a: Vec<_> = rows.iter().filter(|row| row.0).collect();\n}\n" + "fn two(rows: &[R]) {\n    let b: Vec<_> = rows.iter().filter(|row| !row.0).collect();\n}\n"
        self.assertTrue(self.found("OMIT", "generated", other_fn))

    def test_a_marker_above_a_statement_split_over_lines_covers_all_its_lines(self):
        split = "fn read(args: &str) {\n    // proven: callback-args\n    let id = parse(args)\n        .ok()\n        .and_then(|v| v[\"id\"].as_u64());\n}\n"
        self.assertFalse(self.found("VALIDATE", "generated", split))
        # a marker on an EARLIER statement does not carry over
        earlier = "fn read(args: &str) {\n    // proven: callback-args\n    let a = 1;\n    let id = parse(args)\n        .ok()\n        .and_then(|v| v[\"id\"].as_u64());\n}\n"
        self.assertTrue(self.found("VALIDATE", "generated", earlier))

    def test_writing_a_null_into_a_slot_that_holds_none_is_not_a_first_wins_pick(self):
        self.assertFalse(self.found("REWRITE", "template", "members.entry(*key).or_insert(Json::Null);\n"))
        self.assertTrue(self.found("REWRITE", "template", "members.entry(*key).or_insert(other);\n"))

    def test_the_blank_is_none_step_is_the_loaders_in_the_loaders_own_template_and_a_truthiness_filter_elsewhere_is_not(self):
        line = "return Optional.ofNullable(value).map(String::strip).filter(stripped -> !stripped.isBlank());\n"
        loader = gate.loader_template("java")
        self.assertTrue(loader and loader.endswith("Kernel.java"))
        def omit(path):
            return any(f.rule == "OMIT" for f in gate.line_findings("java", gate.lex("java", "private static Optional<String> text(String value) {\n" + line + "}\n"), "template", path))
        self.assertTrue(omit("sdks/generator/emit/java/Other.java"))
        # the loader's template: `text` is a lookup callable, so the lambda inside it is lookup code too
        self.assertFalse(omit(loader))

    def test_a_filter_that_selects_nulls_is_not_a_truthiness_drop_but_one_on_the_value_is(self):
        def omit(source):
            return any(f.rule == "OMIT" for f in gate.line_findings("java", gate.lex("java", source), "template", "x.java"))
        self.assertFalse(omit("entries.filter(e -> e.getValue().isNull() && known.contains(e.getKey()));\n"))
        self.assertTrue(omit("entries.filter(e -> e.getValue());\n"))
        self.assertTrue(omit("entries.filter(e -> !e.getValue().isEmpty());\n"))
        self.assertTrue(omit("entries.filter(e -> !e.getValue().isBlank());\n"))

    def test_a_callback_args_marker_excuses_only_the_members_the_contract_defines(self):
        def wrap(body: str) -> str:
            return "fn read(args: &str) -> Option<u64> {\n    // proven: callback-args\n    " + body + "\n}\n"
        for field in ("id", "subagent_name", "hook"):
            self.assertFalse(self.found("VALIDATE", "template", wrap(f"let v = parse(args).and_then(|v| v[\"{field}\"].as_u64());")))
        self.assertFalse(self.found("VALIDATE", "template", wrap('let v = args["hook"].as_str();')))
        # a member the contract does not define for a Rust-sent message is judged on its own, marked or not
        self.assertTrue(self.found("VALIDATE", "template", wrap('let v = parse(args).and_then(|v| v["model"].as_u64());')))
        # one unlisted member among listed ones is enough to keep the finding
        self.assertTrue(self.found("VALIDATE", "template", wrap('let v = parse(args).and_then(|v| v["id"].as_u64().or(v["limit"].as_u64()));')))
        # members of two different callbacks in one statement are not the members of one callback
        self.assertTrue(self.found("VALIDATE", "template", wrap('let v = parse(args).and_then(|v| v["hook"].as_u64().or(v["subagent_name"].as_u64()));')))
        # a computed member name (the generic helper) names no literal: not excused
        self.assertTrue(self.found("VALIDATE", "template", wrap("let v = args[field].as_str().map(str::to_string);")))

    def test_a_callback_args_marker_needs_the_callback_arguments_as_the_receiver(self):
        def wrap(body: str, header: str = "fn read(args: &str, config: &Json) -> Option<String>") -> str:
            return header + " {\n    // proven: callback-args\n    " + body + "\n}\n"
        ok = 'args["hook"].as_str().map(str::to_string)'
        self.assertFalse(self.found("VALIDATE", "template", wrap(ok)))
        # an unrelated object that carries the same key, on a marked line
        self.assertTrue(self.found("VALIDATE", "template", wrap('config["hook"].as_str().map(str::to_string)')))
        self.assertTrue(self.found("VALIDATE", "template", wrap('config["hook"].as_str().or(args["hook"].as_str()).map(str::to_string)')))
        self.assertTrue(self.found("VALIDATE", "template", wrap('let v = parse(config).and_then(|v| v["id"].as_u64());')))
        # `args` is not a parameter of the function (a local or a global of that name is another object)
        self.assertTrue(self.found("VALIDATE", "template", wrap(ok, "fn read(input: &Json) -> Option<String>")))
        # a marked line outside every function reads nothing the proof can bind
        self.assertTrue(self.found("VALIDATE", "template", "// proven: callback-args\n" + ok + ";\n"))
        # the closure variable counts only when it is bound from the arguments
        self.assertTrue(self.found("VALIDATE", "template", wrap('config.get("k").and_then(|v| v["id"].as_u64())')))

    def test_a_read_of_a_member_the_contract_defines_for_a_message_rust_sends_is_excused_only_while_the_contract_says_so(self):
        read = "fn read_cancel(args: &str) {\n    let id = parse(args).and_then(|v| v[\"id\"].as_u64());\n}\n"
        self.assertTrue(self.found("VALIDATE", "template", read))
        self.assertFalse(self.found("VALIDATE", "template", read.replace("    let id", "    // proven: callback-args\n    let id")))
        self.assertTrue(self.found("VALIDATE", "template", read.replace("    let id", "    // proven: no-such-proof\n    let id")))
        saved = dict(gate._PROOFS)
        try:
            gate._PROOFS.clear()
            gate._PROOFS.update({"callback-args": "host-callbacks.json does not define these members"})
            self.assertTrue(self.found("VALIDATE", "template", read.replace("    let id", "    // proven: callback-args\n    let id")))
        finally:
            gate._PROOFS.clear()
            gate._PROOFS.update(saved)

    def test_the_callback_args_proof_holds_on_the_contract(self):
        gate._PROOFS.clear()
        self.assertIsNone(gate.disjoint_proofs()["callback-args"])

    def test_what_a_conformance_runner_target_emits_is_not_sdk_code(self):
        entries = gate.runner_entries()
        self.assertIn(("rust", "Emitter.dispatch_rs"), entries)
        self.assertIn(("python_sdk", "dispatch_py"), entries)
        self.assertNotIn(("rust", "class_rs"), entries)
        # exactly the functions the runner targets call, in the modules they import: nothing identified by a bare name
        self.assertTrue(all(isinstance(entry, tuple) and len(entry) == 2 for entry in entries))

    def test_a_function_of_the_runner_s_name_in_another_emitter_is_not_exempt(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "sdks/generator/targets").mkdir(parents=True)
            emit = root / "sdks/generator/emit"
            emit.mkdir(parents=True)
            (root / "sdks/generator/targets/py_runner.py").write_text(
                "import python_sdk as emitter\nOUT = ROOT / 'sdks/conformance/runners'\n\ndef render(spec):\n    return {'d.py': emitter.dispatch_py(spec)}\n")
            body = 'def dispatch_py(description):\n    return "raise ValueError(\'bad value\')\\n"\n\ndef other(description):\n    return "x = 1\\n"\n'
            (emit / "python_sdk.py").write_text(body)  # the emission the runner target calls
            (emit / "typescript.py").write_text(body)  # same name, same body, an SDK emitter the runner never calls
            (emit / "rust.py").write_text("class Emitter:\n    def dispatch_py(self):\n        return 'raise ValueError(1)\\n'\n")  # same name, other module and a method
            self.assertEqual(gate.runner_entries(root), {("python_sdk", "dispatch_py")})
            self.assertEqual(gate.emitted_strings(emit / "python_sdk.py"), [(5, "x = 1\n")])
            self.assertTrue(any("bad value" in text for _, text in gate.emitted_strings(emit / "typescript.py")))
            self.assertTrue(any("raise" in text for _, text in gate.emitted_strings(emit / "rust.py")))

    def test_a_runner_method_is_exempt_only_in_the_class_the_target_constructs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "sdks/generator/targets").mkdir(parents=True)
            emit = root / "sdks/generator/emit"
            emit.mkdir(parents=True)
            (root / "sdks/generator/targets/rs_runner.py").write_text(
                "import rust as emitter\nOUT = ROOT / 'sdks/conformance/rust/src'\n\ndef render(spec):\n    return emitter.Emitter(spec).dispatch_rs()\n")
            (emit / "rust.py").write_text(
                "class Emitter:\n    def dispatch_rs(self):\n        return 'a(1)\\n'\n\nclass Other:\n    def dispatch_rs(self):\n        return 'b(2)\\n'\n")
            self.assertEqual(gate.runner_entries(root), {("rust", "Emitter.dispatch_rs")})
            self.assertEqual([text for _, text in gate.emitted_strings(emit / "rust.py")], ["b(2)\n"])


class DeclaredExceptionTests(Case):
    """Every declared exception of the gate: it hides what it names (positive) and nothing else (negative)."""

    def test_handler_container_default_hides_only_an_empty_container_of_a_handler_member(self):
        for lang, source in {
            "python": "class Agent:\n    tools: list = field(default_factory=list)\n",
            "typescript": "export class Agent {\n  tools?: HostTool[] = [];\n}\n",
            "csharp": "public sealed class Agent {\n  public IList<HostTool> Tools { get; set; } = [];\n}\n",
            "java": "class Agent {\n  private List<HostTool> tools = new ArrayList<>();\n}\n",
        }.items():
            self.quiet("DEFAULT", lang, source)
        # negative: a host-member-named field OUTSIDE Agent, a non-handler container, and a handler member given a value
        self.fires("DEFAULT", "python", "class Options:\n    tools: list = field(default_factory=list)\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  tools?: HostTool[] = [];\n}\n")
        self.fires("DEFAULT", "csharp", "public sealed class Options {\n  public IList<HostTool> Tools { get; set; } = [];\n}\n")
        self.fires("DEFAULT", "java", "class Options {\n  private List<HostTool> tools = new ArrayList<>();\n}\n")
        self.fires("DEFAULT", "typescript", "export class Options {\n  names?: string[] = [];\n}\n")
        self.fires("DEFAULT", "typescript", "export class Agent {\n  tools?: number = 5;\n}\n")
        self.fires("DEFAULT", "java", "class Agent {\n  private int tools = 5;\n}\n")
        self.fires("DEFAULT", "csharp", "public IList<string> Names { get; set; } = [];")
        self.fires("DEFAULT", "python", "names: list = field(default_factory=list)")

    def test_operation_names_hide_only_a_method_that_calls_that_rust_operation(self):
        facade = {
            "python": 'def retry_policy(self, request):\n    return self._client._call("workflow.retry_policy", request, R)\n',
            "typescript": 'class F {\n  retryPolicy(request: Q): R {\n    return this.client.call("workflow.retry_policy", request);\n  }\n}\n',
            "go": 'func (f *F) RetryPolicy(request Q) (R, error) {\n\treturn callOp[R](f.client, "workflow.retry_policy", request)\n}\n',
            "csharp": 'class F {\n    public R RetryPolicy(Q request)\n    {\n        return _client.Call<R>("workflow.retry_policy", request);\n    }\n}\n',
            "java": 'class F {\n  public R retryPolicy(Q request) {\n    return client.call("workflow.retry_policy", request);\n  }\n}\n',
            "rust": 'impl F {\n    pub fn retry_policy(&self, request: Q) -> R {\n        self.client.call("workflow.retry_policy", &request)\n    }\n}\n',
        }
        for lang, source in facade.items():
            self.quiet("POLICY", lang, source)
        # the async twin delegates to the method above it (including C# expression-bodied twin)
        self.quiet("POLICY", "python", facade["python"] + "\nasync def retry_policy_async(self, request):\n    return await in_thread(self.retry_policy, request)\n")
        self.quiet("POLICY", "csharp", facade["csharp"].replace("class F {", "class F {\n    public Task<R> RetryPolicyAsync(Q request) =>\n        Task.Run(() => RetryPolicy(request));"))
        # negative: the same name with no call of that operation, with another operation named, or with the literal in an adjacent unrelated function (even 2 lines away)
        helpers = {  # the same name with no call of that operation AND a body that chooses between values: a decision (a bare forwarder is not)
            "python": "def retry_policy(self, request):\n    if request:\n        return 3\n    return request\n",
            "typescript": "class F {\n  retryPolicy(request: Q): R {\n    if (request) { return 3; }\n    return request;\n  }\n}\n",
            "go": "func (f *F) RetryPolicy(request Q) (R, error) {\n\tif request != nil {\n\t\treturn 3, nil\n\t}\n\treturn request, nil\n}\n",
            "csharp": "class F {\n    public R RetryPolicy(Q request)\n    {\n        if (request != null) { return 3; }\n        return request;\n    }\n}\n",
            "java": "class F {\n  public R retryPolicy(Q request) {\n    if (request != null) { return 3; }\n    return request;\n  }\n}\n",
            "rust": "impl F {\n    pub fn retry_policy(&self, request: Q) -> R {\n        if request.is_some() { return 3; }\n        request\n    }\n}\n",
        }
        for lang, source in helpers.items():
            self.fires("POLICY", lang, source)
        self.fires("POLICY", "python", 'def retry_policy(self, request):\n    if request:\n        return self._client._call("workflow.create", request, R)\n    return None\n')

    def test_a_declaration_that_only_stores_or_forwards_is_not_a_policy_but_one_that_chooses_is(self):
        stores = {
            "python": "def retry_attempts(self, n):\n    self._retry = n\n    return self\n",
            "typescript": "class B {\n  retryAttempts(n: number): B {\n    this.retry = n;\n    return this;\n  }\n}\n",
            "go": "func (b *B) RetryAttempts(n int) *B {\n\tb.retry = n\n\treturn b\n}\n",
            "rust": "impl B {\n    pub fn retry_attempts(mut self, n: u32) -> Self { self.retry = n; self }\n}\n",
        }
        for lang, source in stores.items():
            self.quiet("POLICY", lang, source)
        chooses = {  # the same position (a setter of the same name) whose body decides: clamps, branches or selects
            "python": "def retry_attempts(self, n):\n    self._retry = min(n, 3)\n    return self\n",
            "typescript": "class B {\n  retryAttempts(n: number): B {\n    this.retry = n > 3 ? 3 : n;\n    return this;\n  }\n}\n",
            "go": "func (b *B) RetryAttempts(n int) *B {\n\tif n > 3 {\n\t\tn = 3\n\t}\n\tb.retry = n\n\treturn b\n}\n",
            "rust": "impl B {\n    pub fn retry_attempts(mut self, n: u32) -> Self { self.retry = if n > 3 { 3 } else { n }; self }\n}\n",
        }
        for lang, source in chooses.items():
            self.fires("POLICY", lang, source)
        # a CALL of a retry helper is still a decision wherever it is
        self.fires("POLICY", "python", "def go(self):\n    return retry_with_backoff(self.run)\n")

    def test_a_zero_value_of_a_plain_member_is_not_a_default_but_the_same_line_for_any_other_member_is(self):
        import json
        api = json.loads((gate.ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))
        kind, plain, other = next((n, [f["name"] for f in t["fields"] if f.get("render") == "plain"][0], [f["name"] for f in t["fields"] if f.get("render") == "optional"][0])
                                  for n, t in api["types"].items()
                                  if any(f.get("render") == "plain" for f in t["fields"]) and any(f.get("render") == "optional" for f in t["fields"]))
        self.assertIn(plain, gate.plain_members()[kind])
        self.assertNotIn(other, gate.plain_members()[kind])
        def source(member: str, value: str) -> str:
            return f"impl {kind} {{\n    pub fn new() -> Self {{\n        Self {{\n            {member}: {value},\n        }}\n    }}\n}}\n"
        self.quiet("DEFAULT", "rust", source(plain, "Default::default()"))   # zero means absent for a `plain` member: decides nothing
        self.fires("DEFAULT", "rust", source(other, "Default::default()"))  # an `optional` member carries a real default: a decision
        self.fires("DEFAULT", "rust", "impl Elsewhere {\n    pub fn new() -> Self {\n        Self {\n            %s: Default::default(),\n        }\n    }\n}\n" % plain)  # the type does not describe it as plain
        def default_impl(member: str, value: str, type_name: str = kind) -> str:
            return f"impl Default for {type_name} {{\n    fn default() -> Self {{\n        Self {{\n            {member}: {value},\n        }}\n    }}\n}}\n"
        self.quiet("DEFAULT", "rust", default_impl(plain, "Default::default()"))  # `impl Default for <Type>` is read as the Type
        self.quiet("DEFAULT", "rust", default_impl(plain, "String::new()"))
        self.fires("DEFAULT", "rust", default_impl(other, "Default::default()"))  # a member that is not plain still carries a real default
        self.fires("DEFAULT", "rust", default_impl(plain, "Default::default()", "Elsewhere"))  # a type that does not describe it as plain
        self.fires("DEFAULT", "rust", "fn f(x: Option<u32>) -> u32 { x.unwrap_or(3) }\n")  # a real default in the same file position
        self.fires("POLICY", "python", 'x = self._call("workflow.retry_policy", r)\ndef retry_policy(self, request):\n    if request:\n        return 3\n    return request\n')

    def test_doc_only_hides_a_rust_doc_attribute_and_no_other_text(self):
        text = "could not load the library"
        kind = next(k for k, pattern in gate.PLUMBING_SITES.items() if re.search(pattern, text))
        base = dict(CATALOGUE_USE)

        def found(rust_line: str) -> list:
            return [f for f in gate.plumbing_findings(sources(**{**base, "rust": base["rust"] + "\n" + rust_line})) if f.text.startswith(kind)]

        self.assertEqual(found(f'#[doc = "{text}"]'), [])
        self.assertTrue(found(f'let message = "{text}";'))
        self.assertTrue(found(f'#[doc = "{text}"] let message = "{text}";'))

    def test_the_cancellation_wait_scope_allows_only_the_languages_wait_primitive_with_no_clamp(self):
        wait = ("class Cancellation {\n  wait(timeout?: number): Promise<boolean> {\n"
                "    const timer = setTimeout(() => settle(), limit.milliseconds);\n  }\n}\n")
        self.quiet("POLICY", "typescript", wait)
        # negative: the same timer outside a wait callable, a clamp inside one, and a sleep inside one
        self.fires("POLICY", "typescript", wait.replace("wait(timeout", "poll(timeout"))
        self.fires("POLICY", "typescript", wait.replace("limit.milliseconds", "Math.min(limit.milliseconds, 60000)"))
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\ttime.Sleep(time.Second)\n\treturn false\n}\n")
        self.fires("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tlimit := math.Min(*timeout, 60)\n\treturn false\n}\n")
        self.quiet("POLICY", "go", "func (c *Cancellation) Wait(timeout *float64) bool {\n\tctx, release := context.WithTimeout(context.Background(), limit)\n\treturn false\n}\n")
        self.fires("POLICY", "go", "func poll(timeout *float64) bool {\n\ttime.Sleep(time.Second)\n\treturn false\n}\n")

    def test_surface_casing_reads_the_members_own_schema_keys(self):
        api = json.loads((gate.ROOT / "sdks/generator/describe/api.json").read_text(encoding="utf-8"))["types"]
        owner, other = next((n, m) for n, t in api.items() for m, u in api.items()
                            if n != m and t["fields"] and u["fields"] and t["fields"][0]["key"] not in {f["key"] for f in u["fields"]})
        key = next(f["key"] for f in api[owner]["fields"])
        camel = key.split("_")[0] + "".join(w.title() for w in key.split("_")[1:]) + "X"

        def casing(text: str) -> list:
            return [f for f in surface({"sdks/typescript/src/types.ts": text}, ()) if f.rule == "SURF-CASING"]

        # a camelCase member that is not a key of its own type is a finding, even if another schema has a member of that name
        gate.OWN_KEYS[other] = set(gate.OWN_KEYS[other]) | {camel}
        try:
            self.assertEqual(len(casing(f"export interface {owner} {{\n  {camel}: string;\n}}\n")), 1)
            self.assertEqual(casing(f"export interface {other} {{\n  {camel}: string;\n}}\n"), [])
        finally:
            gate.OWN_KEYS[other] = {f["key"] for f in api[other]["fields"]}
        self.assertEqual(casing(f"export interface NotASchemaType {{\n  {camel}: string;\n}}\n").__len__(), 1)



class OperationNameTests(Case):
    def test_single_word_operation_method_is_not_a_policy_decision(self):
        # `scratchpad.merge` has a single-word name; a method that names its operation in a literal is the operation's facade
        source = """
            func (s *Scratchpad) Retry() error {
                return call("scratchpad.retry", nil)
            }
        """
        self.quiet("POLICY", "go", source)

    def test_impl_and_with_forms_inherit_the_operation_literal(self):
        source = """
            func (w *Workflow) RetryPolicy() error { return w.retryPolicyImpl() }
            func (w *Workflow) retryPolicyImpl() error { return call("workflow.retry_policy", nil) }
        """
        self.quiet("POLICY", "go", source)

    def test_a_retry_helper_without_an_operation_literal_is_still_policy(self):
        self.fires("POLICY", "go", "func work() {\n\tfor attempt := 0; attempt < retries; attempt++ {\n\t}\n}\n")


class LookupByFileTests(Case):
    def test_loader_file_callables_not_calling_native_are_lookup_code(self):
        names = gate.lookup_callables("go")
        for name in ("readPath", "Locate"):
            self.assertIn(name, names, f"{name} is pre-load lookup code of the Go loader file")
        for lang in ("python", "typescript", "csharp", "java"):
            self.assertTrue(gate.lookup_callables(lang), lang)



# Non-vacuity: every per-SDK pattern table must match a known construct of that SDK's real error code, on the LEXED (string-blanked) line the gate
# reads, so a renamed error class or a pattern that looks inside a blanked string can never silently disable a rule again.
PATTERN_FIXTURES = {
    "ERR_CALL": {
        "python": 'raise IshError._from_envelope(envelope)', "typescript": 'throw fromEnvelope(envelope, cause);', "go": 'return fromEnvelope(code, text, nil)',
        "csharp": 'return Errors.Fail(code, message);', "java": 'throw Ish.require(subject, "closed", label);', "rust": 'Err(Error::library("x"))',
    },
    "ENVELOPE_TEXT": {
        "python": 'x = {"error": "native call returned NULL"}', "typescript": 'const x = { error: "native call returned NULL" };',
        "go": 'return nil, fromEnvelope("", "text", nil)', "csharp": 'body["error"] = "native call returned NULL";',
        "java": 'body.put("error", "native call returned NULL");', "rust": 'json!({"error": "native call returned NULL"})',
    },
    "CODE_COMPARE": {
        "python": 'if error.code == "approval_required":', "typescript": 'if (error.code === "approval_required") {}', "go": 'if e.code == "approval_required" {}',
        "csharp": 'if (error.Code == "approval_required") {}', "java": 'if (error.code().equals("approval_required")) {}', "rust": 'if error.code == "approval_required" {}',
    },
    "EMPTY_CODE_ARG": {
        "python": '_from_envelope({"error": "text"})', "typescript": 'fromEnvelope({ error: "text" })', "go": 'fromEnvelope("", "text", nil)',
        "csharp": 'Errors.Fail<string>(null, "text");', "java": 'throw HostErrors.raise(null, Map.of(), null);', "rust": 'Error::library("text")',
    },
    "NEW_ERROR": {
        "python": 'raise IshError("x")', "typescript": 'throw new IshError("x");', "go": 'return errors.New("x")', "csharp": 'throw new IshException("x");',
        "java": 'throw new IllegalStateException("x");', "rust": 'return Err(Error::library("x"));',
    },
}


class NonVacuityTests(Case):
    def matches(self, table: dict, lang: str, fixture: str) -> bool:
        pattern = table[lang]
        patterns = pattern if isinstance(pattern, list) else [pattern]
        patterns = [p if isinstance(p, str) else p.pattern for p in patterns]
        return any(re.search(p, line.code) for line in gate.lex(lang, fixture) for p in patterns)

    def test_every_pattern_table_matches_a_real_construct_in_every_sdk(self):
        for name, per_lang in PATTERN_FIXTURES.items():
            table = getattr(gate, name)
            self.assertEqual(set(per_lang), set(gate.SDK_ROOTS), f"{name}: a fixture for every SDK")
            for lang, fixture in per_lang.items():
                self.assertTrue(self.matches(table, lang, fixture), f"{name}[{lang}] matches nothing in a real construct: {fixture!r}")

    def test_no_pattern_names_a_class_that_no_sdk_defines(self):
        # a pattern naming an error class by name must name one the SDK defines (the Java IshException rename disabled four rules silently)
        sources = {lang: "\n".join(p.read_text(errors="replace") for p in (gate.ROOT / gate.SDK_ROOTS[lang]).rglob("*")
                                   if p.suffix in gate.SOURCE_SUFFIXES[lang] and not gate.build_output(lang, p.relative_to(gate.ROOT / gate.SDK_ROOTS[lang]))) for lang in ("java", "csharp")}
        for name in PATTERN_FIXTURES:
            for lang in ("java", "csharp"):
                for cls in set(re.findall(r"\b([A-Z]\w*(?:Exception|Error)s?)\b", str(getattr(gate, name)[lang]))):
                    self.assertRegex(sources[lang], rf"\b(?:class|record|interface|enum)\s+{cls}\b", f"{name}[{lang}] names {cls}, which the SDK does not define")

    def test_every_rule_fires_on_a_real_construct_in_every_sdk(self):
        fires = {
            "ERR-TEXT": {"python": 'raise IshError._from_envelope({"error": "native call returned NULL"})', "typescript": 'throw fromEnvelope({ error: "native call returned NULL" });',
                         "go": 'return nil, fromEnvelope("", "native call returned NULL", nil)', "csharp": 'return Errors.Host<string>(null, "native call returned NULL");',
                         "java": 'body.put("error", "native call returned NULL");\nthrow Errors.fromEnvelope(body);', "rust": 'Err(Error::library("native call returned NULL"))'},
            "ERR-CODE": {"python": 'if error.code == "approval_required":\n    pass', "typescript": 'if (error.code === "approval_required") {}',
                         "go": 'return fromEnvelope("invalid_argument", text, nil)', "csharp": 'return Errors.Host<T>("invalid_argument", error.Message);',
                         "java": 'if (error.code().equals("approval_required")) {}', "rust": 'if error.code == "approval_required" {}'},
        }
        for rule, per_lang in fires.items():
            self.assertEqual(set(per_lang), set(gate.SDK_ROOTS), rule)
            for lang, fixture in per_lang.items():
                self.fires(rule, lang, fixture)



# Non-vacuity of the list-valued tables: fixtures[table][sdk] are index-aligned with the table's patterns; each fixture is a construct of that SDK
# that its pattern must match on the lexed (string-blanked) line, so no pattern can silently match nothing.
LIST_FIXTURES = {
    "DEFAULT": {
        "python": ['x = options or {}', 'v = d.get("k", 0)', 'd.setdefault("k", [])', 'items: list = field(default_factory=list)'],
        "typescript": ['const v = a ?? 0;', 'const v = a || "x";', 'function f(x: number = 5) {}', '  retries: number = 3;'],
        "go": ['v := cmp.Or(a, b)', 'v := orElse(a, b)', 'v := coalesceInt(a, b)'],
        "csharp": ['var v = a ?? 0;', 'public Dictionary<string, object> Extra { get; set; } = new Dictionary<string, object>();', 'var v = d.GetValueOrDefault("k");', 'var v = o.OrElse(1);'],
        "java": ['var v = m.getOrDefault("k", 1);', 'var v = o.orElse(5);', 'var v = o.orElseGet(() -> 1);', 'var v = n.asText("x");', '  public int limit = 10;'],
        "rust": ['let v = x.unwrap_or(0);', 'let v = x.unwrap_or_default();', 'let v = x.unwrap_or_else(|| 1);', '#[serde(rename = "a", default)]', 'let v = Default::default();'],
    },
    "VALIDATE": {
        "python": ['if isinstance(x, str):', 'if len(x) == 0:', 'if x == "":', 'if not x.strip():'],
        "typescript": ['if (typeof x === "string") {}', 'if (x instanceof Foo) {}', 'if (Array.isArray(x)) {}', 'if (x === "") {}', 'if (x.length === 0) {}'],
        "go": ['switch v := x.(type) {', 'n := x.(string)', 'if x == "" {}', 'if len(x) == 0 {}'],
        "csharp": ['if (x is string) {}', 'if (e.ValueKind == JsonValueKind.Null) {}', 'if (x == "") {}', 'if (string.IsNullOrEmpty(x)) {}', 'if (x.Length == 0) {}', 'if (x.Count == 0) {}'],
        "java": ['if (x instanceof String) {}', 'if (n.isTextual()) {}', 'if (x.isEmpty()) {}', 'if (x.equals("a")) {}', 'if (x.length() == 0) {}'],
        "rust": ['let v = x.as_str();', 'if x.is_string() {}', 'if x.is_empty() {}', 'if x == "" {}', 'if x.len() == 0 {}'],
    },
    "DEDUPE_REORDER": {
        "python": ['d.setdefault(k, v)', 'x.reverse()'],
        "typescript": ['const t = x.toSorted();'],
        "go": ['slices.Reverse(x)'],
        "csharp": ['d.TryAdd(k, v);', 'x.Reverse();', 'd.GetOrAdd(k, f);', 'd.AddOrUpdate(k, a, f);'],
        "java": ['m.putIfAbsent(k, v);', 'm.computeIfAbsent(k, f);', 'Collections.reverse(x);', 'm.merge(k, v, f);'],
        "rust": ['m.entry(k).or_insert(v);', 'x.iter().rev()', 'm.entry(k)'],
    },
    "SLOT_INIT": {
        "python": [], "go": [], "java": [],
        "typescript": ['x ??= v;'],
        "csharp": ['x ??= v;'],
        "rust": ['x.get_or_insert_with(f)', 'x.get_or_init(f)'],
    },
    "MERGE": {
        "python": ['d.update(a)', 'd |= a', 'c = ChainMap(a, b)', 'd = dict(**a)', 'd = {**a, **b}'],
        "typescript": ['Object.assign(d, a);', 'const m = { ...a };', 'const m = { ...a, b: 1 };', 'const l = [...a, ...b];', 'const m = new Map([...a, ...b]);', 'x.flatMap(f)'],
        "go": ['maps.Copy(a, b)', 'x = append(a, b...)', 'x = slices.Concat(a, b)'],
        "csharp": ['a.Concat(b)', 'a.Union(b)', 'a.UnionWith(b);', 'a.AddRange(b);', 'var c = a with { B = 1 };'],
        "java": ['m.putAll(a);', 'l.addAll(a);', 'Stream.concat(a, b)'],
        "rust": ['m.extend(a);', 'v.append(&mut w);'],
    },
    "REWRITE": {
        "python": ['y = sorted(x)', 'x.sort()', 'for a in zip(x, y):', 'dict.fromkeys(x)', 'y = reversed(x)', 'x.is_integer()', 'math.floor(x)',
                   'if int(x) == x:', 'if x == int(x):', 'if x % 1 == 0:', 'Decimal(x)', 'if n > 9007199254740991:'],
        "typescript": ['x.sort()', 'x.slice(1)', 'x.splice(0, 1)', 'const u = [...new Set(x)];', 'x.reverse()', 'Number.isInteger(x)', 'isFraction(x)',
                       'source.includes("e")', 'Math.floor(x)', 'if (x % 1 === 0) {}', 'if (/[eE]/.test(t)) {}', 'if (n > Number.MAX_SAFE_INTEGER) {}'],
        "go": ['sort.Strings(x)', 'slices.Sort(x)', 'k := sortedKeys(m)', 'ok := n.IsInt64()', 'strings.ContainsAny(s, "eE")',
               "strings.ContainsRune(s, 'c')", 'math.Trunc(x)', 'big.NewInt(1)', 'float64(int64(x))', 'if int64(x) == x {}', 'if n > 9007199254740991 {}'],
        "csharp": ['var s = x.OrderBy(a => a);', 'x.Distinct()', 'x.Zip(y)', 'x.Sort();', 'x.Take(2)', 'x.Skip(1)', 'WriteFinite(w, x);',
                   'Math.Floor(x)', 'if (x % 1 == 0) {}', 'e.TryGetInt64(out var v)', 'BigInteger.Parse(s)', 'if (n > 9007199254740991) {}'],
        "java": ['x.stream().sorted()', 'Collections.sort(x);', 'x.stream().distinct()', 'x.stream().limit(2)', 'x.sort(null);', 'Math.floor(v)', 'n.isIntegralNumber()',
                 'if (x % 1 == 0) {}', 'new BigInteger(s)', 'if (n > 9007199254740991L) {}'],
        "rust": ['x.sort();', 'x.dedup();', 'x.truncate(2);', 'x.iter().zip(y)', 'x.retain(|a| a);', 'x.reverse()', 'x.fract()', 'n.is_i64()', 'i128::from_str(s)',
                 'let v = s.parse::<i64>();', 'if n > 9007199254740991 {}'],
    },
}
GLOBAL_LIST_FIXTURES = {
    "VARIANT": [("python", "guards = []"), ("python", "x = FOO_GUARD"), ("python", "guarded = True"), ("typescript", "holdsGuards(x)"), ("typescript", "decodeVariant(x)"),
                ("typescript", "decodeUnion(x)"), ("java", 'Json.firstOf("A", n, B::decode)'), ("typescript", "variantDecoder(x)"), ("rust", "pick::<A>(x)"),
                ("rust", "try_variants(x)"), ("rust", "#[serde(untagged)]"), ("typescript", "onlyKnown(x)")],
    "POLICY": [("python", "time.sleep(1)"), ("python", "for attempt in range(retries):"), ("python", "run(timeout=30)"), ("python", "Queue(maxsize=8)"),
               ("go", "ch := make(chan int, 4)"), ("java", "new ArrayBlockingQueue<>(8);"), ("csharp", "Channel.CreateBounded<int>(8);"), ("rust", "let (a, b) = sync_channel(4);"),
               ("java", "if (queue.size > 100) {}"), ("python", "if len(buffer) > 100:"), ("csharp", "var MaxDepth = 64;"), ("python", "max_depth = 64")],
}


class ListTableNonVacuityTests(Case):
    def lexed(self, lang: str, fixture: str) -> list:
        return [line.code for line in gate.lex(lang, fixture)]

    def test_every_pattern_of_every_list_table_matches_its_fixture(self):
        for table, per_lang in LIST_FIXTURES.items():
            patterns_by_lang = getattr(gate, table)
            self.assertEqual(set(per_lang), set(gate.SDK_ROOTS), f"{table}: a fixture list for every SDK")
            for lang, fixtures in per_lang.items():
                patterns = [p if isinstance(p, str) else p.pattern for p in patterns_by_lang[lang]]
                self.assertEqual(len(fixtures), len(patterns), f"{table}[{lang}]: one fixture per pattern ({len(patterns)})")
                for index, (pattern, fixture) in enumerate(zip(patterns, fixtures)):
                    self.assertTrue(any(re.search(pattern, code) for code in self.lexed(lang, fixture)),
                                    f"{table}[{lang}][{index}] {pattern!r} matches nothing in {fixture!r}")

    def test_every_global_pattern_matches_a_construct_of_an_sdk(self):
        for table, fixtures in GLOBAL_LIST_FIXTURES.items():
            patterns = [p if isinstance(p, str) else p.pattern for p in getattr(gate, table)]
            self.assertEqual(len(fixtures), len(patterns), f"{table}: one fixture per pattern")
            for index, (pattern, (lang, fixture)) in enumerate(zip(patterns, fixtures)):
                self.assertTrue(any(re.search(pattern, code) for code in self.lexed(lang, fixture)), f"{table}[{index}] {pattern!r} matches nothing in {lang}: {fixture!r}")

if __name__ == "__main__":
    unittest.main()
