"""The SDK feature parity gate: one feature set, in the same forms and with the same options, in every SDK."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]

# One feature set spelled the way each language spells it: a Widget object with a constructor taking the client and a
# request object, a blocking and an async `send` with the native cancellation, a handler registration accepting a
# blocking and an async handler, a release, a value type with two fields and an error.
LOCKS = {
    "python": [
        "ish.widgets: class Widget()",
        "ish.widgets: def Widget.__init__(self, client: IshClient, *, max_items: int | None=None) -> None",
        "ish.widgets: def Widget.send(self, message: Mapping[str, Any], cancellation: CancellationToken | None=None) -> dict[str, Any]",
        "ish.widgets: async def Widget.send_async(self, message: Mapping[str, Any], cancellation: CancellationToken | None=None) -> dict[str, Any]",
        "ish.widgets: def Widget.register_handler(self, name: str, handler: Callable[..., Any]) -> None",
        "ish.widgets: def Widget.close(self) -> None",
        "ish.widgets: def Widget.__enter__(self) -> Widget",
        "ish.widgets: def Widget.__exit__(self, *exc: object) -> None",
        "ish.widgets: def Widget.__repr__(self) -> str",
        "ish.client: class IshClient()",
        "ish.dto: class WidgetCreateRequest(_Dto)",
        "ish.dto: field WidgetCreateRequest.max_items: int | None",
        "ish.dto: class WidgetLimits(_Dto)",
        "ish.dto: field WidgetLimits.max_items: int | None",
        "ish.dto: field WidgetLimits.max_bytes: int | None",
        "ish.errors: class WidgetFullError(IshError)",
        "ish.errors: class IshError(Exception)",
        "ish: export Widget from .widgets.Widget",
    ],
    "typescript": [
        "index: export declare class Widget",
        "index: Widget.constructor(client: IshClient, options?: { maxItems?: number; })",
        "index: Widget.send(message: JsonObject, token?: bigint): JsonObject",
        "index: Widget.sendAsync(message: JsonObject, signal?: AbortSignal): Promise<JsonObject>",
        "index: Widget.registerHandler(name: string, handler: (request: JsonValue) => JsonValue | Promise<JsonValue>): void",
        "index: Widget.close(): void",
        "index: export declare class IshClient",
        "index: export interface WidgetCreateRequest",
        "index: WidgetCreateRequest.max_items?: number | null",
        "index: export interface WidgetLimits",
        "index: WidgetLimits.max_items?: number | null",
        "index: WidgetLimits.max_bytes?: number | null",
        "index: export declare class WidgetFullError extends IshError",
        "index: export declare class IshError extends Error",
    ],
    "go": [
        "type ish.Widget struct",
        "func ish.NewWidget(c *Client, req WidgetCreateRequest) (*Widget, error)",
        "func ish.(*Widget) Send(ctx context.Context, message map[string]any) (map[string]any, error)",
        "func ish.(*Widget) SendAsync(ctx context.Context, message map[string]any) *Future[map[string]any]",
        "func ish.(*Widget) RegisterHandler(name string, handler Handler) error",
        "func ish.(*Widget) RegisterHandlerAsync(name string, handler AsyncHandler) error",
        "func ish.(*Widget) Close() error",
        "func ish.(*Widget) String() string",
        "type ish.Client struct{ k *kernel.Client }",
        "type ish.Handler func(ctx context.Context, request json.RawMessage) (any, error)",
        "type ish.AsyncHandler func(ctx context.Context, request json.RawMessage) *Future[any]",
        "type ish.Future[T any] struct",
        "type ish.WidgetCreateRequest struct",
        'field ish.WidgetCreateRequest.MaxItems *int64 `json:"max_items,omitzero"`',
        "type ish.WidgetLimits struct",
        'field ish.WidgetLimits.MaxItems *int64 `json:"max_items,omitzero"`',
        'field ish.WidgetLimits.MaxBytes *int64 `json:"max_bytes,omitzero"`',
        "type ish.WidgetFullError struct",
        "func ish.(*WidgetFullError) Error() string",
        "type ish.Error struct",
        'var ish.ErrWidgetFull = errors.New("ish: widget_full")',
    ],
    "csharp": [
        "Widget.g: public sealed class Widget : IDisposable",
        "Widget.g/Widget: public Widget(IshClient client, long? maxItems = default)",
        "Widget.g/Widget: public JsonElement Send(object message, CancellationToken cancellationToken = default)",
        "Widget.g/Widget: public Task<JsonElement> SendAsync(object message, CancellationToken cancellationToken = default)",
        "Widget.g/Widget: public void RegisterHandler(string name, HostHandler handler)",
        "Widget.g/Widget: public void RegisterHandler(string name, Func<JsonElement, CancellationToken, ValueTask<object?>> handler)",
        "Widget.g/Widget: public void Dispose()",
        "Client.g: public sealed partial class IshClient : IDisposable",
        "Host.g: public delegate object? HostHandler(JsonElement request, CancellationToken cancellationToken)",
        "Types.g: public sealed record WidgetCreateRequest",
        "Types.g/WidgetCreateRequest: public long? MaxItems { get; init; }",
        "Types.g: public sealed record WidgetLimits",
        "Types.g/WidgetLimits: public long? MaxItems { get; init; }",
        "Types.g/WidgetLimits: public long? MaxBytes { get; init; }",
        "Types.g/WidgetLimits: public override string ToString()",
        "Errors.g: public sealed class WidgetFullException : IshException",
        "Errors.g: public class IshException : Exception",
    ],
    "java": [
        "Widget: public final class Widget implements AutoCloseable",
        "Widget: public Widget(IshClient client)",
        "Widget: public Widget(IshClient client, WidgetCreateRequest options)",
        "Widget: public Map<String, Object> send(Map<String, Object> message)",
        "Widget: public Map<String, Object> send(Map<String, Object> message, Cancellation cancellation)",
        "Widget: public CompletableFuture<Map<String, Object>> sendAsync(Map<String, Object> message, Cancellation cancellation)",
        "Widget: public void registerHandler(String name, HostHandler handler)",
        "Widget: public void registerHandlerAsync(String name, HostHandler.Async handler)",
        "Widget: public void close()",
        "IshClient: public final class IshClient implements AutoCloseable",
        "HostHandler: public interface HostHandler",
        "HostHandler: interface-member Object handle(JsonNode request)",
        "HostHandler: interface-member interface Async",
        "HostHandler.Async: interface-member CompletableFuture<Object> handle(JsonNode request)",
        "WidgetCreateRequest: public record WidgetCreateRequest",
        "WidgetCreateRequest: record-component WidgetCreateRequest: Long maxItems",
        "WidgetCreateRequest: public static Builder builder()",
        "WidgetCreateRequest: public static final class Builder",
        "WidgetCreateRequest.Builder: public Builder maxItems(Long value)",
        "WidgetCreateRequest.Builder: public WidgetCreateRequest build()",
        "WidgetLimits: public record WidgetLimits",
        "WidgetLimits: record-component WidgetLimits: Long maxItems",
        "WidgetLimits: record-component WidgetLimits: Long maxBytes",
        "WidgetFullException: public final class WidgetFullException extends IshException",
        "IshException: public class IshException extends RuntimeException",
    ],
}


def gate():
    spec = importlib.util.spec_from_file_location("check_sdk_feature_parity", HERE / "check_sdk_feature_parity.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_sdk_feature_parity"] = module
    spec.loader.exec_module(module)
    return module


def write_locks(tmp_path: Path, locks: dict[str, list[str]]) -> Path:
    directory = tmp_path / "api"
    directory.mkdir(exist_ok=True)
    for sdk, lines in locks.items():
        (directory / f"{sdk}.txt").write_text("\n".join(sorted(lines)) + "\n", encoding="utf-8")
    return directory


def run(tmp_path: Path, locks: dict[str, list[str]], capsys, features: Path | None = None) -> tuple[int, list[str]]:
    module = gate()
    directory = write_locks(tmp_path, locks)
    features = features or tmp_path / "features.json"
    if not features.exists():
        assert module.main(["--locks", str(directory), "--features", str(features), "--update"]) in (0, 1)
        capsys.readouterr()
    code = module.main(["--locks", str(directory), "--features", str(features)])
    return code, [line for line in capsys.readouterr().out.splitlines() if line]


def test_gate_passes_on_the_sdks() -> None:
    assert gate().main([]) == 0


def test_language_spellings_of_one_feature_set_have_no_gaps(tmp_path: Path, capsys) -> None:
    code, gaps = run(tmp_path, LOCKS, capsys)
    assert gaps == [] and code == 0


def test_feature_list_names_forms_and_options(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    import json

    features = {f["id"]: f for f in json.loads((tmp_path / "features.json").read_text())["features"]}
    assert features["widget.send"]["forms"] == {"async": {"options": ["message"]}, "blocking": {"options": ["message"]}}
    assert sorted(features["widget.registerhandler"]["forms"]) == ["blocking/async-handler", "blocking/blocking-handler"]
    assert features["widget.new"]["forms"]["blocking"]["options"] == ["client", "maxitems"]
    assert features["widgetlimits"]["forms"]["blocking"]["options"] == ["maxbytes", "maxitems"]
    assert "error:widgetfull" in features and "widget.close" in features


def test_a_feature_missing_in_one_sdk_is_a_gap(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "go": [line for line in LOCKS["go"] if "Close()" not in line]}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and "widget.close / go / missing" in gaps


def test_a_missing_async_form_is_a_gap(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "java": [line for line in LOCKS["java"] if "sendAsync" not in line]}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and "widget.send / java / async form" in gaps


def test_a_missing_handler_form_is_a_gap(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "go": [line for line in LOCKS["go"] if "RegisterHandlerAsync" not in line]}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and "widget.registerhandler / go / blocking/async-handler form" in gaps


def test_a_different_option_set_is_a_gap(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "csharp": [line.replace("object message,", "object message, string? topic = default,") for line in LOCKS["csharp"]]}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1
    assert "widget.send / csharp / blocking options not in surface.json: topic" in gaps
    assert "widget.send / csharp / async options not in surface.json: topic" in gaps


def test_an_option_the_surface_lists_is_required_everywhere(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "csharp": [line.replace("object message,", "object message, string? topic = default,") for line in LOCKS["csharp"]]}
    (tmp_path / "u").mkdir()
    run(tmp_path / "u", locks, capsys)  # the surface (here: the union) now lists topic
    code, gaps = run(tmp_path, LOCKS, capsys, tmp_path / "u" / "features.json")
    assert code == 1
    assert "widget.send / python / blocking option topic" in gaps and "widget.send / go / async option topic" in gaps


def test_an_unmapped_declaration_fails(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {sdk: lines + ([("ish.widgets: def Widget.flush(self) -> None")] if sdk == "python" else []) for sdk, lines in LOCKS.items()}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and gaps == ["widget.flush / python / unmapped (not in surface.json)"]


def test_an_unparsable_declaration_fails(tmp_path: Path, capsys) -> None:
    run(tmp_path, LOCKS, capsys)
    locks = {**LOCKS, "go": LOCKS["go"] + ["func kernel.Open(path string) (*Client, error)"]}
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and "unparsed / go / func kernel.Open(path string) (*Client, error)" in gaps


def swap(sdk: str, old: str, new: list[str]) -> dict:
    lines = [line for line in LOCKS[sdk] if line != old]
    assert len(lines) == len(LOCKS[sdk]) - 1, old
    return {**LOCKS, sdk: lines + new}


def test_options_in_a_request_object_equal_separate_arguments(tmp_path: Path, capsys) -> None:
    # TypeScript takes the request object, C# takes the option as an argument: one option set
    locks = swap("typescript", "index: Widget.constructor(client: IshClient, options?: { maxItems?: number; })",
                 ["index: Widget.constructor(client: IshClient, request?: WidgetCreateRequest)"])
    assert run(tmp_path, locks, capsys) == (0, [])


def test_cancellation_inside_an_options_object_is_not_an_option(tmp_path: Path, capsys) -> None:
    locks = swap("typescript", "index: Widget.constructor(client: IshClient, options?: { maxItems?: number; })",
                 ["index: Widget.constructor(client: IshClient, options?: { maxItems?: number; signal?: AbortSignal; })"])
    assert run(tmp_path, locks, capsys) == (0, [])


def test_java_functional_types_and_nested_async_variants_are_callbacks(tmp_path: Path, capsys) -> None:
    # one Java method whose parameter type covers both handler forms (HostHandler and its nested Async variant)
    locks = {**LOCKS, "java": [line for line in LOCKS["java"] if "registerHandlerAsync" not in line]
             + ["HostHandler.Async: public interface Async extends HostHandler"]}
    assert run(tmp_path, locks, capsys) == (0, [])
    module = gate()
    lang = module.Language("java", [module.parse_brace("java", line) for line in LOCKS["java"]])
    assert lang.callback("UnaryOperator<JsonNode>") == frozenset({"blocking"})
    assert lang.callback("java.util.function.Function<JsonNode, CompletableFuture<Object>>") == frozenset({"async"})


def test_a_value_type_named_error_is_not_an_error(tmp_path: Path, capsys) -> None:
    locks = {sdk: lines + extra for (sdk, lines), extra in zip(LOCKS.items(), (
        ["ish.dto: class WidgetSendResponseError(_Dto)", "ish.dto: field WidgetSendResponseError.code: int"],
        ["index: export interface WidgetSendResponseError", "index: WidgetSendResponseError.code: number"],
        ["type ish.WidgetSendResponseError struct", 'field ish.WidgetSendResponseError.Code int64 `json:"code"`'],
        ["Types.g: public sealed record WidgetSendResponseError", "Types.g/WidgetSendResponseError: public long Code { get; init; }"],
        ["WidgetSendResponseError: public record WidgetSendResponseError", "WidgetSendResponseError: record-component WidgetSendResponseError: long code"],
    ))}
    assert run(tmp_path, locks, capsys) == (0, [])
    features = {f["id"]: f for f in json.loads((tmp_path / "features.json").read_text())["features"]}
    assert "widgetsendresponseerror" in features and "error:widgetsendresponse" not in features


def test_an_untyped_map_carries_every_option(tmp_path: Path, capsys) -> None:
    locks = swap("python", "ish.widgets: def Widget.__init__(self, client: IshClient, *, max_items: int | None=None) -> None",
                 ["ish.widgets: def Widget.__init__(self, client: IshClient, request: Mapping[str, Any] | None=None) -> None"])
    assert run(tmp_path, locks, capsys) == (0, [])


def test_an_interface_parameter_covers_the_handler_forms_of_its_implementers(tmp_path: Path, capsys) -> None:
    # one Go method whose parameter is an interface implemented by a blocking and an asynchronous func type
    go = [line for line in LOCKS["go"] if "RegisterHandler" not in line and "type ish.Handler" not in line and "type ish.AsyncHandler" not in line]
    locks = {**LOCKS, "go": go + [
        "func ish.(*Widget) RegisterHandler(name string, handler HandlerLike) error",
        "type ish.HandlerLike interface",
        "method ish.HandlerLike.Handle(ctx context.Context, request json.RawMessage) *Future[any]",
        "type ish.HandlerFunc func(ctx context.Context, request json.RawMessage) (any, error)",
        "type ish.AsyncHandlerFunc func(ctx context.Context, request json.RawMessage) *Future[any]",
        "func ish.(HandlerFunc) Handle(ctx context.Context, request json.RawMessage) *Future[any]",
        "func ish.(AsyncHandlerFunc) Handle(ctx context.Context, request json.RawMessage) *Future[any]"]}
    assert run(tmp_path, locks, capsys) == (0, [])


def test_a_python_one_method_protocol_and_a_callable_alias_are_callbacks(tmp_path: Path, capsys) -> None:
    # A Python Protocol with exactly one method (whatever its name, not only `__call__`) is a callback type, as a
    # one-method interface is in TypeScript, Go, C# and Java; so is a module-level Callable alias. Neither is a feature
    # of its own, and a parameter of either type takes the blocking and the async handler.
    old = "ish.widgets: def Widget.register_handler(self, name: str, handler: Callable[..., Any]) -> None"
    for spelling in (["ish.widgets: class Handler(Protocol)",
                      "ish.widgets: def Handler.handle(self, request: Mapping[str, Any]) -> Any",
                      "ish.widgets: def Widget.register_handler(self, name: str, handler: Handler) -> None"],
                     ["ish.widgets: name Handler = Callable[[Mapping[str, Any]], Union[Any, Awaitable[Any]]]",
                      "ish.widgets: def Widget.register_handler(self, name: str, handler: Handler) -> None"]):
        assert run(tmp_path, swap("python", old, spelling), capsys) == (0, [])
        features = {f["id"] for f in json.loads((tmp_path / "features.json").read_text())["features"]}
        assert not {"handler", "handler.handle"} & features


def test_a_go_constructor_is_the_module_function_of_its_type_name(tmp_path: Path, capsys) -> None:
    # the Go collision rule: module function `widget` next to type Widget is spelled NewWidget in Go
    locks = {sdk: list(lines) for sdk, lines in LOCKS.items()}
    locks["python"].append("ish.widgets: def widget(client: IshClient, *, max_items: int | None=None) -> Widget")
    locks["typescript"].append("index: export declare function widget(client: IshClient, options?: { maxItems?: number; }): Widget")
    locks["csharp"] += ["Functions.g: public static class Functions",
                        "Functions.g/Functions: public static Widget Widget(IshClient client, WidgetCreateRequest? req = default)"]
    locks["java"] += ["Functions: public final class Functions", "Functions: public static Widget widget(IshClient client, WidgetCreateRequest req)"]
    assert run(tmp_path, locks, capsys) == (0, [])
    locks["go"] = [line for line in locks["go"] if "NewWidget" not in line]
    code, gaps = run(tmp_path, locks, capsys, tmp_path / "features.json")
    assert code == 1 and ".widget / go / missing" in gaps and "widget.new / go / missing" in gaps
