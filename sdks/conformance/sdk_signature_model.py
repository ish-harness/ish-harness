"""Canonical signature model of the five SDKs, read from the public API locks (sdks/generator/api/<sdk>.txt).

This module turns every lock line into a language-neutral signature so the parity gate (check_sdk_signature_parity.py)
can compare *signatures*, not names. The only differences it erases are the ones the goal allows, and each is an entry of
ALLOWED below, kept small and explicit:

  casing       every name compares by its lower-case alphanumerics (snake_case, camelCase, PascalCase and UPPER_SNAKE of one
               name are one name); Go drops the package name; Go/Rust `Error` is `IshError`; a C# interface
               has an `I` prefix; `...Error` (Python, TypeScript, Go) and `...Exception` (C#, Java) are one error.
  async        a call's async form is `<name>Async` (`<name>_async`) returning the language's future (coroutine, Promise,
               *Future, Task/ValueTask, CompletableFuture); the future is unwrapped, the result type is what is compared.
  cancellation a cancellation parameter (Python `cancellation`, TypeScript `signal`, Go `context.Context`, C#
               `CancellationToken`, Java `Cancellation`) is the language's primitive, not an option.
  numbers      TypeScript has one `number` type, which stands for int and float.
  go-errors    Go returns `(T, error)`; the `error` result is Go's way to raise, the value type is what is compared.
  java-default Java has no default parameters: a method declared with a trailing-parameter prefix overload
               (`f()` and `f(request)`) is one method whose trailing parameters are optional.
  construction a type is built by `__init__` / `constructor` / `NewX` / constructors / Rust `X::new`; a value type by the language's
               literal syntax; a Go/Rust/Java/TypeScript eager handle by its constructor (`NewX`, `X::new`, `new X`) taking the required members then its
               `<Type>Options` (Python and C# take the members directly); a Java value class (and a Java options class) is built by mutation: its one public no-argument constructor, then `with<Member>(T)` (the getter's
               own type) returning the class for every member; every member is nullable and read by `get<Member>()` (java_construction in
               sdk_signature_model.py verifies the constructor, the getters and the setters against each other). A `withX` of any other
               shape is not construction and stays a finding.
  protocol     the language's own object protocol is not a feature: Python dunders other than the mapped ones, Java
               `equals`/`hashCode`/`toString`, Go `Error/Unwrap/Is/As/MarshalJSON/UnmarshalJSON`, C# operators and
               `Equals/GetHashCode/ToString/Deconstruct/PrintMembers`. Iteration, async iteration and release are mapped to
               the canonical `__iter__` / `__aiter__` / `close` / `closeAsync` (see PROTOCOL_MAP).

Nothing else is normalised. In particular nothing is removed because it is "SDK-filled", "open" or "name-only".
"""

from __future__ import annotations

import json
import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import lock_parsers as base  # noqa: E402  (only the lock parsers are used; none of the checkers' normalisations)

ROOT = base.ROOT
# 0.2.0 has no client and no handler table: every class is a value built from its members, so the only type Go builds with a
# bare `NewX()` is the language's cancellation primitive.
GO_DEFAULT_CTORS = {"cancellation"}
# Rust is the sixth SDK: the crate `ish-harness`, generated from the same surface as the other five.
SDKS = (*base.SDKS, "rust")
LOCKS = base.LOCKS

ALLOWED = {
    "casing": "names compare by lower-case alphanumerics; Go drops its package prefix; Go/Rust Error is IshError; "
              "C# interfaces drop the I prefix; Error (Python, TypeScript, Go) and Exception (C#, Java) are one error suffix",
    "async": "<name>Async returns the language future; the future is unwrapped before comparison",
    "cancellation": "the cancellation parameter of each language is not an option",
    "numbers": "TypeScript number stands for int and float",
    "go-errors": "Go (T, error) is T; a bare error result is void",
    "java-default": "Java trailing-parameter prefix overloads are one method with optional trailing parameters",
    "construction": "__init__/constructor/NewX/constructors/Rust X::new are construction, not API; so is a Java value class's with<Member>(T) -> the class "
                    "and its public no-argument constructor, verified against the class's real getters (java_construction)",
    "protocol": "language object protocol members (PROTOCOL_MAP, INTRINSIC) are not features",
}

CANCELLATION_NAMES = {"cancellation", "signal", "token", "cancellationtoken", "ctx", "cancel"}
CANCELLATION_TYPES = re.compile(r"\b(CancellationToken|Cancellation|AbortSignal|context\.Context)\b")

# Members of the language's own object protocol that map to one canonical member of every SDK.
PROTOCOL_MAP = {
    "python": {"__iter__": "__iter__", "__aiter__": "__aiter__", "__enter__": "__enter__", "__exit__": "__exit__",
               "__aenter__": "__aenter__", "__aexit__": "__aexit__"},
    "typescript": {"[Symbol.iterator]": "__iter__", "[Symbol.asyncIterator]": "__aiter__",
                   "[Symbol.dispose]": "__exit__", "[Symbol.asyncDispose]": "__aexit__"},
    "go": {},
    "csharp": {"GetEnumerator": "__iter__", "GetAsyncEnumerator": "__aiter__", "Dispose": "__exit__", "DisposeAsync": "__aexit__"},
    "java": {"iterator": "__iter__"},
    "rust": {"__iter__": "__iter__", "__aiter__": "__aiter__"},
}
INTRINSIC = {
    "python": re.compile(r"^__(?!iter__|aiter__|enter__|exit__|aenter__|aexit__|init__)\w+__$"),
    "typescript": re.compile(r"^(toString|toJSON|valueOf|\[Symbol\.(toPrimitive|toStringTag)\])$"),
    "go": re.compile(r"^(Error|Unwrap|Is|As|MarshalJSON|UnmarshalJSON|String)$"),
    "csharp": re.compile(r"^(Equals|GetHashCode|ToString|Deconstruct|PrintMembers|operator|EqualityContract|<Clone>\$)$"),
    "java": re.compile(r"^(equals|hashCode|toString)$"),
    "rust": re.compile(r"^$"),
}
# Go's own formatting hook, told by its signature and not by its name: `Trace.Format(context)` is a compared member.
GO_FORMATTER = re.compile(r"^func (?:ish|types|errors)\.\(\*?\w+(?:\[[^\]]*\])?\) Format\(\w+ fmt\.State, \w+ rune\)$")
# Scope protocols (`with`/`using`/try-with-resources/`Symbol.dispose`) are language syntax around close(), which is the compared member:
# Go and Rust have no such hook, so entering and exiting a scope is not a feature.
SCOPE_PROTOCOL = {"enter", "aenter", "exit", "aexit"}
# Go has no static methods: the package function `<Kind><Type>[Async]` is the static member `Type.<kind>[Async]` (as `New<Type>` is the
# constructor). Kinds: the facade constructors (create/attach/borrow/open) and the handler constructors (blocking/asynchronous).
GO_FACTORY = re.compile(r"^(Create|Attach|Borrow|Open|Blocking|Asynchronous)([A-Z]\w*?)(Async)?$")

FUTURE = re.compile(r"^(?:java\.util\.concurrent\.)?(Promise|Task|ValueTask|CompletableFuture|Future|Awaitable|Coroutine|CompletionStage)\b\s*[<\[]?")

JSON_NAMES = {"any", "jsonvalue", "jsonelement", "jsonnode", "object", "interface{}", "unknown", "json.rawmessage", "jsondocument"}
MAP_HEADS = re.compile(r"^(HashMap|BTreeMap|IndexMap|dict|Dict|Mapping|MutableMapping|IReadOnlyDictionary|IDictionary|Dictionary|Map|HashMap|"
                       r"Record|ReadOnlyDictionary)\b")
LIST_HEADS = re.compile(r"^(Vec|VecDeque|HashSet|BTreeSet|list|List|Sequence|Iterable|IReadOnlyList|IList|IEnumerable|ICollection|Collection|Array|"
                        r"ReadOnlyCollection|Set|set|tuple|Tuple|IReadOnlyCollection|Iterator|AsyncIterable|IAsyncEnumerable|Stream)\b")
PRIMS = {
    "string": {"str", "string", "String", "CharSequence", "char"},
    "int": {"i8", "i16", "i32", "u8", "u16", "u32", "isize", "int", "integer", "Integer", "long", "Long", "int32", "int64", "uint", "uint32", "uint64", "uint16", "int16",
            "byte", "short", "ulong", "uint8", "bigint", "BigInteger", "i64", "u64", "usize", "ushort", "sbyte", "nint"},
    "float": {"f32", "f64", "float", "double", "Double", "float32", "float64", "Float", "decimal", "Decimal"},
    "bool": {"bool", "boolean", "Boolean"},
    "bytes": {"bytes", "bytearray", "Uint8Array", "[]byte", "byte[]", "ReadOnlyMemory<byte>", "memoryview"},
    "void": {"None", "void", "Void", "undefined", "null", "Unit", "()", ""},
}
PRIM_LOOKUP = {name.lower(): cat for cat, names in PRIMS.items() for name in names}
# TypeScript `number` is both int and float
NUMBER = "number"


@dataclass
class Sig:
    """One callable's canonical signature: [(param key, type category, optional)], result category, async?"""

    params: tuple
    ret: str
    is_async: bool = False
    cancellable: bool = False
    raw: str = ""


@dataclass
class Member:
    key: str
    kind: str  # method | field | ctor | const
    name: str
    sigs: list = field(default_factory=list)  # method/ctor: [Sig]; field: [Sig(params=(), ret=cat)]
    optional: bool = False  # a field's optionality
    static: bool = False
    raw: list = field(default_factory=list)


@dataclass
class TypeInfo:
    key: str
    name: str
    kind: str = ""  # class | interface | record | enum | alias | func | delegate
    decl: object = None
    members: dict = field(default_factory=dict)  # (kind, async?, key) -> Member
    bases: list = field(default_factory=list)
    constants: list = field(default_factory=list)  # enum members / constants
    has_default: bool = False
    raw: list = field(default_factory=list)


def key(name: str) -> str:
    return re.sub(r"[^0-9a-z]", "", name.lower())




def strip_async_name(sdk: str, name: str) -> tuple[str, bool]:
    m = re.match(r"^(.*?)(?:_async|Async)$", name)
    if m and m.group(1):
        return m.group(1), True
    return name, False


API_CLASSES = json.loads((Path(__file__).resolve().parents[1] / "generator/describe/api.json").read_text(encoding="utf-8"))["classes"]
GO_CLASS_NAMES = set(API_CLASSES)
_API_TYPES = json.loads((Path(__file__).resolve().parents[1] / "generator/describe/api.json").read_text(encoding="utf-8"))["types"]


def eager_options_names() -> set[str]:
    """The options classes of the eager handles (0.2.1): `<Type>Options` (`<Type>OptionsInit` where that is a schema type) for each handle a caller
    constructs directly that has an optional member. Java builds each like a value class: its no-argument constructor, then `with<Member>(T)`."""
    names = set()
    for n, c in API_CLASSES.items():
        if c.get("kind") == "handle" and c.get("constructible") and (c.get("creator") or {}).get("kind") in ("operation", "entry") and not c.get("internal") \
                and any(not m.get("positional") for m in c.get("members", [])):
            names.add(n + ("OptionsInit" if n + "Options" in _API_TYPES else "Options"))
    return names


JAVA_OPTION_CLASSES = eager_options_names()


class Canon:
    """Per-SDK canonicalisation context: which names are interfaces, errors, type aliases."""

    def __init__(self, sdk: str, decls: list):
        self.sdk = sdk
        self.interfaces = {d.name for d in decls if d.kind == "type" and d.type_kind == "interface"} if sdk == "csharp" else set()
        self.type_names = {d.name for d in decls if d.kind == "type"}
        # Python's open enum (host-ergonomics table, "Open enums"): a `str` subclass whose constants are the values
        self.open_enums = {d.name for d in decls if sdk == "python" and d.kind == "type" and any(b.split(".")[-1] == "str" for b in d.bases)}
        # Rust names a handler type in public declarations (`Option<ModelHandler>`) and the lock says what it stands for, `callback ish.X = Arc<dyn Fn..>`
        # (a handler is an enum `Blocking` / `Async` over a function, Java's nested interfaces): the other SDKs write the callback as their function type
        self.callable_enums = {d.name for d in decls if sdk == "rust" and d.kind == "callback"}

    def type_key(self, name: str) -> str:
        name = name.strip().lstrip("*&").strip()
        name = re.sub(r"^(?:[A-Za-z_][\w]*\.)+", "", name)  # dto.X, ops.X, ish.X, java.util.X
        if self.sdk in ("go", "rust") and name == "Error":  # the host language's idiomatic name of the one error base (IshError elsewhere)
            name = "Ish" + name
        if self.sdk == "csharp" and re.match(r"^I[A-Z]", name) and name in self.interfaces:
            name = name[1:]
        for suffix in ("Exception", "Error"):
            if name.endswith(suffix) and len(name) > len(suffix):
                return "error:" + key(name[: -len(suffix)])
        return key(name)

    # -- type categories ------------------------------------------------------------------------------------------

    def cat(self, text: str) -> tuple[str, bool]:
        """(category, optional) of a declared type. Unions with None/null and trailing `?` make it optional."""
        t = (text or "").strip()
        if not t:
            return "void", False
        optional = False
        if self.sdk == "python":  # a TypedDict key's `Required[X]` / `NotRequired[X]` wrapper is the key's requiredness, not part of its type
            t = re.sub(r"^(?:typing\.)?(?:Not)?Required\[(.*)\]$", r"\1", t)
            t = re.sub(r"^(?:typing\.)?ClassVar\[(.*)\]$", r"\1", t)  # a class-level attribute is how Python stores a constant member, not a type
        if self.sdk == "rust":
            t = re.sub(r"^&(?:mut\s+)?(?:'\w+\s+)?", "", t)
            t = re.sub(r"^(?:std::)?(?:sync::|rc::|boxed::|borrow::)?(?:Arc|Box|Rc|Cow)<(.*)>$", r"\1", t)
            m = re.match(r"^Option<(.*)>$", t)
            if m:
                inner, _ = self.cat(m.group(1))
                return inner, True
            t = re.sub(r"^(?:impl|dyn) ", "", t)
            if re.match(r"^(?:Fn|FnMut|FnOnce)\(", t) or re.sub(r"^(?:\w+::)+", "", t) in self.callable_enums:
                return "callable", False
            m = re.match(r"^(?:BoxFuture|(?:std::future::)?Future<Output =)\s*<?(.*?)>?$", t)
            if t.startswith(("BoxFuture<", "std::future::Future<Output = ")) and m:
                return self.cat(m.group(1))
            if re.match(r"^Into<(.*)>$", t):
                return self.cat(t[5:-1])
            m = re.match(r"^(?:Into)?(?:Iterator|Iterable)?(?:IntoIterator)<Item\s*=\s*(.*)>$", t)
            if m:  # `impl IntoIterator<Item = impl Into<T>>` takes the list the other languages take (the design's `impl Into<T>` setters)
                pair = rust_split(m.group(1).strip()[1:-1]) if m.group(1).strip().startswith("(") and m.group(1).strip().endswith(")") else []
                if len(pair) == 2:  # `Item = (K, V)`: the pairs of a map (`persistence_hooks` takes the hooks by name)
                    return f"map<{self.cat(pair[0])[0]},{self.cat(pair[1])[0]}>", False
                return "list<" + self.cat(m.group(1))[0] + ">", False
            if t.startswith("serde_json::"):
                t = t[len("serde_json::"):]
            if t in ("Value", "Json"):
                return "json", False
            if t == "serde_json::Map<String, Value>" or re.match(r"^Map<String,\s*Value>$", t):
                return "map<string,json>", False
        if self.sdk == "go":
            t = t.split("`")[0].strip()  # struct tag
            if t.startswith("..."):
                t = t[3:]
            if t.startswith("*Future"):
                t = t[1:]
            elif t.startswith("*"):
                # a pointer is "may be absent" (design table, nullability), except a class value: a handle holder is always a pointer in Go
                optional = not (self.sdk == "go" and t[1:].split("[")[0] in GO_CLASS_NAMES)
                t = t[1:]
        # unions
        parts = base.split_top(t, "|")
        if len(parts) > 1:
            keep = []
            for p in parts:
                if p.strip() in ("None", "null", "undefined"):
                    optional = True
                else:
                    keep.append(p.strip())
            if len(keep) == 1:
                inner, inner_opt = self.cat(keep[0])
                return inner, optional or inner_opt
            literals = [p for p in keep if re.match(r"^(?:typing\.)?Literal\[", p)]
            named = [p for p in keep if p not in literals]
            if self.sdk == "python" and literals and len(named) == 1 and named[0].split(".")[-1] in self.open_enums:
                # `Literal['a', 'b'] | Kind` of an open enum `Kind(str)`: the type checker's way to take the plain strings the open enum stands for
                inner, inner_opt = self.cat(named[0])
                return inner, optional or inner_opt
            if self.sdk == "typescript" and {p.lower() for p in keep} == {"number", "bigint"}:
                return "int", optional
            return "union(" + "|".join(sorted(self.cat(p)[0] for p in keep)) + ")", optional
        if t.endswith("?") and not t.endswith("??"):
            inner, _ = self.cat(t[:-1])
            return inner, True
        m = re.match(r"^(?:java\.util\.)?Optional<(.*)>$", t)
        if m:
            inner, _ = self.cat(m.group(1))
            return inner, True
        m = re.match(r"^Optional\[(.*)\]$", t)
        if m:
            inner, _ = self.cat(m.group(1))
            return inner, True
        t = re.sub(r"^(?:java\.util\.|java\.lang\.|System\.Collections\.Generic\.|System\.Text\.Json\.Nodes\.|System\.Text\.Json\.|"
                   r"typing\.|collections\.abc\.)", "", t)
        if t == "byte[]":
            return "bytes", optional
        if self.sdk == "rust" and t == "[u8]":
            return "bytes", optional
        # TypeScript arrays / tuples
        if t.endswith("[]") and not t.startswith("[]"):
            inner = t[:-2].strip()
            if self.sdk == "typescript" and inner.startswith("(") and inner.endswith(")") and "=>" not in inner:
                inner = inner[1:-1]
            return "list<" + self.cat(inner)[0] + ">", optional
        # TypeScript inline object / index signature
        if t.startswith("{"):
            m = re.match(r"^\{\s*\[\w+:\s*string\]:\s*(.*?);?\s*\}$", t, re.S)
            if m:
                return "map<string," + self.cat(m.group(1))[0] + ">", optional
            return "inline-object", optional
        if t.startswith("[]"):  # Go slice
            inner = t[2:]
            if inner == "byte":
                return "bytes", optional
            return "list<" + self.cat(inner)[0] + ">", optional
        m = re.match(r"^map\[(\w+)\](.*)$", t)  # Go map
        if m:
            return "map<" + self.cat(m.group(1))[0] + "," + self.cat(m.group(2))[0] + ">", optional
        # callables (Java's nested functional interfaces of a handler type, `Blocking` and `Async`, are its callbacks)
        if self.sdk == "java" and t in ("Blocking", "Async", "Function"):
            return "callable", optional
        if re.match(r"^(Callable|Func|Action|Function|java\.util\.function\.\w+|BiFunction|Supplier|Consumer|Predicate|Runnable)\b", t) \
                or re.match(r"^\(.*\)\s*=>", t) or t.startswith("func("):
            return "callable", optional
        # generics: Head<...> or Head[...]
        m = re.match(r"^([\w.]+)\s*[\[<](.*)[\]>]$", t, re.S)
        if m:
            head, inner = m.group(1), m.group(2)
            args = base.split_top(inner)
            if MAP_HEADS.match(head):
                k = self.cat(args[0])[0] if len(args) > 1 else "string"
                v = self.cat(args[-1])[0]
                return f"map<{k},{v}>", optional
            if LIST_HEADS.match(head):
                if self.sdk == "rust" and head == "Vec" and len(args) == 1 and args[0].strip() == "u8":
                    return "bytes", optional
                return "list<" + self.cat(args[0])[0] + ">", optional
            if re.match(r"^(Literal)$", head):
                return "string", optional
            if head in ("Promise", "Task", "ValueTask", "CompletableFuture", "Future", "Awaitable", "Coroutine", "CompletionStage"):
                return self.cat(args[-1] if head == "Coroutine" else args[0])
            return self.type_key(head) + "<" + ",".join(self.cat(a)[0] for a in args) + ">", optional
        # string/number literal types: "append"
        if re.match(r'^"[^"]*"$', t) or re.match(r"^'[^']*'$", t):
            return "string", optional
        low = t.lower()
        if low in JSON_NAMES or low == "jsonobject" and False:
            return "json", optional
        if low in ("jsonobject", "jsonarray", "objectnode", "arraynode"):
            low = {"objectnode": "jsonobject", "arraynode": "jsonarray"}.get(low, low)
            return "map<string,json>" if low == "jsonobject" else "list<json>", optional
        if low == NUMBER:
            return NUMBER, optional
        if low in PRIM_LOOKUP:
            return PRIM_LOOKUP[low], optional
        if low in ("t", "tresult", "tvalue", "tresponse", "trequest"):
            return "generic", optional
        return self.type_key(t), optional


def is_cancellation(sdk: str, p) -> bool:
    n = key(p.name.lstrip("*"))
    # The parameter IS the primitive: its whole type is the cancellation type, not a callback type that merely mentions it.
    primitive = CANCELLATION_TYPES.fullmatch(re.sub(r"^&|^\*|^Option<(?:&)?(.*)>$", r"\1", p.type.strip()).strip().rstrip("?"))
    if n in CANCELLATION_NAMES and (primitive or sdk in ("python", "typescript") and n in ("cancellation", "signal")):
        return True
    return bool(primitive) and sdk in ("go", "csharp", "java")


def unwrap_result(canon: Canon, ret: str) -> tuple[str, bool, bool]:
    """(category, returns a future, bare Go error) for a declared result type."""
    sdk = canon.sdk
    r = (ret or "").strip()
    if sdk == "rust":
        m = re.match(r"^(?:BoxFuture|std::future::Future<Output =)\s*<?(.*?)>?$", r, re.S)
        if m and r.startswith(("BoxFuture<", "std::future::Future<Output = ")):
            return unwrap_result(canon, m.group(1).strip())[0], True, False
        m = re.match(r"^Result<(.*),\s*[^,]*>$", r, re.S)
        if m:
            return (canon.cat(m.group(1))[0] if m.group(1).strip() != "()" else "void"), False, True
        return canon.cat(r)[0], False, False
    if sdk == "go":
        if r == "error":
            return "void", False, True
        if r.startswith("(") and r.endswith(")"):
            parts = base.split_top(r[1:-1])
            if parts and re.fullmatch(r"(?:\w+\s+)?error", parts[-1].strip()):  # `(T, error)` and the named form `(result T, err error)`
                r = re.sub(r"^\w+\s+(?!\*|\[|map\b|chan\b|func\b|interface\b|struct\b)(?=\S)", "", parts[0].strip()) if len(parts) == 2 else ""
                if len(parts) == 2 and re.match(r"^result\s+", parts[0].strip()):
                    r = re.sub(r"^result\s+", "", parts[0].strip())
                return (canon.cat(r)[0] if r else "void"), False, True
        m = re.match(r"^\*?Future\[(.*)\]$", r)
        if m:
            inner = m.group(1).strip()
            return (canon.cat(inner)[0] if inner not in ("struct{}", "") else "void"), True, False
    m = re.match(r"^(?:java\.util\.concurrent\.)?(Promise|Task|ValueTask|CompletableFuture|Awaitable|CompletionStage)(?:[<\[](.*)[>\]])?$", r, re.S)
    if m:
        inner = m.group(2)
        if inner is None or inner.strip() in ("Void", "void", "None", "object", ""):
            return ("void" if inner is None or inner.strip() in ("Void", "void", "None", "") else canon.cat(inner)[0]), True, False
        return canon.cat(inner)[0], True, False
    cat, _opt = canon.cat(r)
    return cat, False, False


def signature(canon: Canon, d, force_async: bool = False) -> Sig:
    params = []
    cancellable = False
    for p in d.params:
        if is_cancellation(canon.sdk, p):
            cancellable = True
            continue
        cat, optional = canon.cat(p.type)
        optional = optional or bool(p.optional)
        name = p.name.lstrip("*")
        if canon.sdk == "go" and p.type.startswith("*") and p.type[1:].split("[")[0] not in GO_CLASS_NAMES:
            optional = True  # a pointer is "may be absent" (design table, nullability); a class value (a handle holder) is always a pointer in Go and is not
        params.append((key(name) if name else "", cat, optional, p.name.startswith("*")))
    ret, is_future, _ = unwrap_result(canon, d.ret)
    return Sig(tuple(params), ret, is_future or d.is_async or force_async, cancellable, d.raw)


JAVA_PRIMITIVES = {"boolean", "byte", "short", "int", "long", "float", "double", "char"}


def java_nullable_type(ret: str) -> bool:
    """A Java member can be unset exactly when its type is a reference (a primitive can never be null)."""
    return ret.strip() not in JAVA_PRIMITIVES


def python_has_default(default: str) -> bool:
    """A dataclass field has a default unless its value is `field(...)` without `default=` / `default_factory=` (`field(metadata={'key': 'spanId'})`
    only renames the wire key of a required member)."""
    if not default:
        return False
    call = re.match(r"^(?:dataclasses\.)?field\((.*)\)$", default.strip(), re.S)
    return not call or bool(re.search(r"\bdefault(?:_factory)?\s*=", call.group(1)))


def field_optional(sdk: str, d) -> bool:
    """Whether the member can be left unset, read from its declared type only: an optional/nullable type, a pointer, an omit tag."""
    raw = d.raw
    if sdk == "typescript":
        return bool(re.match(r"^\w+\.(?:(?:static|readonly|get|set|abstract|protected|async|override) )*(?:\[[^\]]*\]|\"[^\"]*\"|\w+)\?", raw.split(": ", 1)[1]))
    if sdk == "go":  # a pointer, or a member tagged to be left out when unset, or a nil-able slice/map
        shape = d.ret.split("`")[0].strip()
        host_only = 'json:"-"' in raw and bool(re.match(r"^(?:func\(|\[\]|map\[|any$|interface\b|core\.[A-Z]\w*$)", shape))  # a member never sent (a host function or host list): nil is its absence
        return "omitzero" in raw or "omitempty" in raw or shape.startswith("*") or host_only
    if sdk == "python":  # `| None` / Optional[...] or a defaulted field
        return bool(re.search(r"\|\s*None\b|Optional\[", d.ret)) or python_has_default(d.default)
    if sdk == "csharp":  # `T?` or a property initialiser (`= ...`)
        return d.ret.strip().endswith("?") or bool(re.search(r"\{\s*get;\s*(?:set|init);\s*\}\s*=", raw))
    if sdk == "rust":  # `Option<T>`
        return bool(re.match(r"^\s*Option<", d.ret))
    return bool(re.search(r"Optional<|@Nullable", d.ret)) or d.ret.strip().endswith("?")


def typeddict_optional(sdk: str, owner, d) -> bool:
    """A Python TypedDict key is optional when its class is `total=False` and the key is not wrapped in `Required[...]`, or is wrapped in
    `NotRequired[...]` (the generated request and data types are `total=False` with `Required[...]` on the described required members)."""
    if sdk != "python":
        return False
    ret = d.ret.strip()
    if ret.startswith("NotRequired["):
        return True
    decl = getattr(owner, "decl", None)
    return bool(decl is not None and "total=False" in getattr(decl, "raw", "") and not ret.startswith("Required["))


class Model:
    """The canonical model of one SDK."""

    def __init__(self, sdk: str, decls: list):
        self.sdk = sdk
        self.decls = decls
        self.canon = Canon(sdk, decls)
        self.types: dict[str, TypeInfo] = {}
        self.module: TypeInfo = TypeInfo("", "<module>")
        self.problems: list[str] = []
        self.construction: list[str] = []
        self.java_nullable: set[str] = set()  # raw lock lines of Java getters: every member of a value class is nullable (null = unset)
        self.build()

    def type_for(self, name: str) -> TypeInfo:
        k = self.canon.type_key(name)
        return self.types.setdefault(k, TypeInfo(k, name))

    def is_with(self, d, components: dict[str, dict[str, str]]) -> bool:
        """Java construction by name: `with<Field>` on a value class whose accessor `<field>()` it sets (see ALLOWED["construction"])."""
        m = re.match(r"^with([A-Z]\w*)$", d.name) if d.kind == "method" and d.owner and not d.static else None
        if not m or len(d.params) != 1:
            return False
        owner = self.canon.type_key(d.owner)
        field_type = components.get(owner, {}).get(key(m.group(1)))
        return field_type is not None and self.canon.cat(d.params[0].type)[0] == field_type \
            and self.canon.type_key(d.ret.strip()) == owner

    def java_construction(self) -> tuple[dict[str, dict[str, str]], set[int]]:
        """Java builds a generated value class by mutation, every member nullable (null = unset, not sent):

          * the class has exactly one public constructor, with no parameter, and nothing else that constructs it (no static `with`, no
            nested step type);
          * every member `x` is read by the getter `getX()` and set by the instance method `withX(T)`, which returns the class itself
            and takes the getter's own type. A getter is the field `x` of the class (it is renamed here to that field and read as optional);
            a `with` method without its getter, or a getter without its `with`, is a construction finding.

        A value class is a class that declares a public `equals` (every generated one does), or the options class of an eager handle
        (`<Type>Options`, JAVA_OPTION_CLASSES: the handle's constructor takes it, the handle itself has no `with<Member>`). The declarations that are construction (the
        constructor and the `with` methods) are returned as consumed: they are not API the other SDKs have to mirror (see
        ALLOWED["construction"]). Returns (components, consumed): components is {class: {member key: canonical type}}."""
        canon = self.canon
        by_path: dict[str, list] = {}
        for d in self.decls:
            by_path.setdefault(d.path, []).append(d)
        classes = [d for d in self.decls if d.kind == "type" and d.type_kind == "class" and d.path == ""
                   and (d.name in JAVA_OPTION_CLASSES or any(m.kind == "method" and m.name == "equals" and not m.static for m in by_path.get(d.name, [])))]
        components: dict[str, dict[str, str]] = {}
        consumed: set[int] = set()
        for cls in classes:
            name = cls.name
            own = by_path.get(name, [])
            getters = {key(m.name[3:]): m for m in own if m.kind == "method" and not m.static and not m.params and re.match(r"^get[A-Z]\w*$", m.name)
                       and m.ret.strip() not in ("void", "")}
            all_withs = [m for m in own if m.kind == "method" and not m.static and re.match(r"^with[A-Z]\w*$", m.name)]
            # a member may have several setters: the one that takes its type, and the string overload an enum member takes besides
            # (design rule 18: enums take their strings); the one that takes the member's type is the one compared
            getter_type = {key(m.name[3:]): canon.cat(m.ret)[0] for m in own if m.kind == "method" and not m.static and not m.params and re.match(r"^get[A-Z]\w*$", m.name)}
            withs = {}
            for m in all_withs:
                k = key(m.name[4:])
                if k not in withs or (len(m.params) == 1 and canon.cat(m.params[0].type)[0] == getter_type.get(k)):
                    withs[k] = m
            statics = [m for m in own if m.kind == "method" and m.static and re.match(r"^with[A-Z]\w*$", m.name)]
            nested = [m for m in own if m.kind == "type"]
            ctors = [m for m in own if m.kind == "ctor"]
            cls_spec = API_CLASSES.get(name)
            pos_members = [m for m in cls_spec.get("members", []) if m.get("positional")] if cls_spec else []
            pos_keys = {key(m["name"]) for m in pos_members}
            components[canon.type_key(name)] = {k: canon.cat(m.ret)[0] for k, m in getters.items()}
            # API classes construct across all SDKs and keep their ctor for cross-SDK comparison; DTO ctors are Java-only builder entries.
            consumed.update(id(x) for x in (*( () if cls_spec else ctors ), *all_withs, *statics, *nested))
            if pos_members:
                want_names = [key(m["name"]) for m in pos_members]
                # a function the class may do without has a second constructor, without it
                omissible = [key(m["name"]) for m in pos_members if (m.get("host") or {}).get("kind") == "function" and not m.get("required")]
                wanted = [want_names, *([k for k in want_names if k != out] for out in omissible)]
                if sorted([key(p.name) for p in c.params] for c in ctors) != sorted(wanted):
                    expected = f"the constructors with positional members {wanted}" if omissible else f"one constructor with positional members {want_names}"
                    self.construction.append(f"{name}: must have {expected}, has {[c.raw for c in ctors]}")
                else:
                    for p in max(ctors, key=lambda c: len(c.params)).params:
                        pk = key(p.name)
                        if pk in getters and canon.cat(p.type)[0] != canon.cat(getters[pk].ret)[0]:
                            self.construction.append(f"{name}: constructor parameter {p.name} type {p.type} does not match getter {getters[pk].ret}")
            elif len(ctors) != 1 or ctors[0].params:
                self.construction.append(f"{name}: must have exactly one public no-argument constructor, has {[c.raw for c in ctors]}")
            if statics or nested:
                self.construction.append(f"{name}: declares staged construction {[x.raw for x in (*statics, *nested)]}: every member is set by with<Member>(T)")
            for k, g in getters.items():
                if k in pos_keys:
                    continue
                w = withs.get(k)
                if w is None:
                    self.construction.append(f"{name}: member {k} ({g.raw!r}) has no with<Member>(T) setter")
                elif len(w.params) != 1 or canon.cat(w.params[0].type)[0] != canon.cat(g.ret)[0] or w.ret.strip() != name:
                    self.construction.append(f"{name}: setter {w.raw!r} must take the member's type {g.ret} and return {name}")
            for k, w in withs.items():
                if k not in getters:
                    self.construction.append(f"{name}: setter {w.raw!r} sets no member of the class (no getter get{w.name[4:]}())")
            for g in getters.values():  # the getter is the field: nullable when its type is a reference
                if java_nullable_type(g.ret):
                    self.java_nullable.add(g.raw)
                g.name = g.name[3].lower() + g.name[4:]
        return components, consumed

    def build(self) -> None:
        sdk = self.sdk
        canon = self.canon
        components: dict[str, dict[str, str]] = {}  # Java: value class -> {component key: its canonical type}
        consumed: set[int] = set()
        if sdk == "java":
            components, consumed = self.java_construction()
            for d in self.decls:  # a facade's property is read by its getter `getX()`: the field x
                if d.kind == "method" and d.owner and not d.static and not d.params and re.match(r"^get[A-Z]\w*$", d.name) and d.ret.strip() not in ("void", ""):
                    d.name = d.name[3].lower() + d.name[4:]
                    if java_nullable_type(d.ret):
                        self.java_nullable.add(d.raw)  # a reference: null when this class did not create the handle
        for d in self.decls:
            if d.kind == "type" and id(d) not in consumed:
                t = self.type_for(d.name)
                t.kind, t.decl = d.type_kind, d
                t.bases = [canon.type_key(b) for b in d.bases]
                if sdk == "go" and re.match(r"^struct\{\s*root\s+\*Error\s*\}$", d.ret.strip()):
                    t.bases.append(canon.type_key("Error"))
                t.raw.append(d.raw)
            elif sdk == "python" and d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret):
                t = self.type_for(d.name)  # a Python handler type is a Callable alias
                t.kind, t.decl = "func", d
                t.raw.append(d.raw)
            elif d.kind == "default" and d.owner:
                self.type_for(d.owner).has_default = True
        for d in self.decls:
            if id(d) in consumed or (sdk == "java" and self.is_with(d, components)):
                continue
            if d.kind == "default":
                continue
            if d.kind in ("type", "skip", "?", "embedded", "callback") or (sdk == "python" and d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret)):
                if d.kind == "embedded" and d.owner:
                    self.type_for(d.owner).bases.append(canon.type_key(d.name))
                continue
            owner = self.module if not d.owner else self.type_for(d.owner)
            if d.kind == "ctor" and sdk == "go" and d.owner:
                owner = self.type_for(d.owner)
            if d.kind == "enum-member":
                if sdk == "rust" and d.ret:  # a Rust variant that carries data is a case of a sum type, not an enum value
                    owner.raw.append(d.raw)
                else:
                    owner.constants.append(key(d.name))
                continue
            if d.kind == "field" and (
                    (sdk == "python" and d.ret in ("", f"ClassVar[{d.owner}]") and owner.decl is not None
                     and (owner.decl.type_kind == "enum" or any(b.split(".")[-1] == "str" for b in owner.decl.bases)))
                    or (sdk == "typescript" and re.match(r'^"[^"]*"$', d.ret.strip()) and "readonly" in d.raw)
                    or (sdk in ("java", "csharp") and d.static and d.ret.strip() == d.owner)):
                owner.constants.append(key(d.name))  # an enum constant
                continue
            if d.kind == "const":
                typed = re.match(r"^(\w+)\s*=", d.ret) if sdk == "go" else None  # `const ish.XValue X = "v"`: a constant of enum X
                if typed and d.name.startswith(typed.group(1)):
                    self.type_for(typed.group(1)).constants.append(key(d.name[len(typed.group(1)):]))
                elif d.owner:
                    owner.constants.append(key(d.name))
                else:
                    self.module.constants.append(key(d.name))
                continue
            name = d.name
            factory = GO_FACTORY.match(name) if sdk == "go" and d.kind in ("method", "function") and not d.owner else None
            if factory and key(factory.group(2)) in self.types:  # Go has no static methods: CreateX(client, request) is X.create(client, request)
                owner, name = self.types[key(factory.group(2))], factory.group(1).lower() + (factory.group(3) or "")
            elif sdk == "go" and d.kind in ("method", "function") and not d.owner:
                # likewise any package function named after a type, `<Type><Name>` (ModelConfigFromName), is the static member Type.<name>
                named = [t for t in self.types.values() if t.name and len(name) > len(t.name) and name.startswith(t.name) and name[len(t.name)].isupper()
                         and t.decl is not None and t.decl.type_kind not in ("func",)] if len(name) > 1 else []
                if named:
                    t = max(named, key=lambda t: len(t.name))
                    owner, name = t, name[len(t.name)].lower() + name[len(t.name) + 1:]
            if sdk == "typescript" and d.kind == "field" and d.name == "extra":
                owner.members[("field", False, "extra")] = Member("extra", "field", "extra", sigs=[Sig((), "map<string,json>", False, False, d.raw)], optional=field_optional(sdk, d), raw=[d.raw])
                continue
            # protocol and intrinsic members
            if sdk == "go" and d.kind == "method" and not d.static and not d.params and d.ret.strip().startswith(("iter.Seq[", "iter.Seq2[")):
                name = "__iter__"  # Go's range-over-func iterator (`for event := range stream.Events()`) is its language iteration protocol
                mk = ("method", False, key(name))
                m = owner.members.setdefault(mk, Member(key(name), "method", name))
                m.sigs.append(signature(canon, d))
                m.raw.append(d.raw)
                continue
            if sdk in PROTOCOL_MAP and name in PROTOCOL_MAP[sdk] and d.kind == "method":
                name = PROTOCOL_MAP[sdk][name]
                if key(name) in SCOPE_PROTOCOL:
                    continue
                mk = ("method", False, key(name))
                m = owner.members.setdefault(mk, Member(key(name), "method", name))
                m.sigs.append(signature(canon, d))
                m.raw.append(d.raw)
                continue
            if INTRINSIC[sdk].match(name) and d.kind != "field":
                continue
            if sdk == "go" and GO_FORMATTER.match(d.raw):
                continue  # `fmt.Formatter`: Go's debug text, as `__repr__` and `toString` are; a `Format` of any other shape is a feature
            if d.kind == "ctor" and sdk == "go" and not d.params and key(d.owner) in GO_DEFAULT_CTORS:
                continue  # Go's `NewX()` for types with a default constructor in the description (`AgentHandlers`, `Cancellation`)
            if d.kind == "ctor":
                mk = ("ctor", False, "new")
                m = owner.members.setdefault(mk, Member("new", "ctor", "new"))
                m.sigs.append(signature(canon, d))
                m.raw.append(d.raw)
                continue
            if d.kind == "field":
                stripped, _ = strip_async_name(sdk, name)
                mk = ("field", False, key(name))
                cat, opt = canon.cat(d.ret)
                m = owner.members.setdefault(mk, Member(key(name), "field", name, optional=False))
                m.sigs.append(Sig((), cat, False, False, d.raw))
                defaulted_container = False  # a Rust `Vec`/map is a plain value (an empty collection), not an optional member
                m.optional = m.optional or opt or defaulted_container or field_optional(sdk, d) or typeddict_optional(sdk, owner, d)
                m.static = d.static
                m.raw.append(d.raw)
                continue
            if d.kind in ("method", "function"):
                # A parameterless `isAsync()` / `is_async()` returning `bool` (not a future) is the field `is_async`, not an async method `is`.
                if d.kind == "method" and not d.static and not d.params and name in ("isAsync", "is_async") \
                        and not unwrap_result(canon, d.ret)[1] and canon.cat(d.ret)[0] == "bool":
                    base_name, has_suffix = name, False
                else:
                    base_name, has_suffix = strip_async_name(sdk, name)
                sig = signature(canon, d)
                is_async_form = has_suffix
                mk = ("method", is_async_form, key(base_name if has_suffix else name))
                m = owner.members.setdefault(mk, Member(key(base_name if has_suffix else name), "method", name))
                m.sigs.append(sig)
                m.static = d.static
                m.raw.append(d.raw)
                continue
            self.problems.append(f"{sdk}: unparsed lock line {d.raw!r}")
        self.merge_identical_signatures()
        self.collapse_java_overloads()
        self.go_future_type()
        self.csharp_interface_iteration()
        self.accessors_are_fields()
        self.java_getter_fields()
        self.normalise_protocol_results()

    def merge_identical_signatures(self) -> None:
        """Two declarations of one member whose canonical signatures are the same are one signature (Rust declares the root `Error`'s
        `code()` and the typed `IshError`'s `code()` separately; the model reads both as the one root error)."""
        for t in [*self.types.values(), self.module]:
            for m in t.members.values():
                seen: list = []
                for sig in m.sigs:
                    if not any((sig.params, sig.ret, sig.is_async, sig.cancellable) == (o.params, o.ret, o.is_async, o.cancellable) for o in seen):
                        seen.append(sig)
                m.sigs = seen

    def go_future_type(self) -> None:
        """Map Go's exported `Future[T any]` explicitly as Go's async type (must declare only `Wait() (T, error)`)."""
        if self.sdk != "go":
            return
        fut = self.types.get("future")
        if fut is None or fut.decl is None or fut.decl.type_kind not in ("record", "alias") or "[T any]" not in fut.decl.raw:
            return
        wait = fut.members.get(("method", False, "wait"))
        if set(fut.members) == {("method", False, "wait")} and wait is not None and len(wait.sigs) == 1 \
                and not wait.sigs[0].params and wait.sigs[0].ret == "generic" and not fut.constants:
            self.types.pop("future")

    def csharp_interface_iteration(self) -> None:
        """C# declares iteration by implementing IEnumerable<T> / IAsyncEnumerable<T> (the async one explicitly, because its
        GetAsyncEnumerator takes the language's CancellationToken, which no public signature may): the interface is the member."""
        if self.sdk != "csharp":
            return
        for t in self.types.values():
            bases = [b.split("<")[0].strip() for b in (t.decl.generic_bases or t.decl.bases)] if t.decl is not None else []
            for iface, name in (("IEnumerable", "__iter__"), ("IAsyncEnumerable", "__aiter__")):
                if iface in bases and ("method", False, key(name)) not in t.members:
                    t.members[("method", False, key(name))] = Member(key(name), "method", name, sigs=[Sig((), "iteration", False, False, t.decl.raw)], raw=[t.decl.raw])

    def java_getter_fields(self) -> None:
        """A Java class's `getFoo()` that the parser kept as a field named `getfoo` is the field `foo`."""
        if self.sdk != "java":
            return
        for t in [*self.types.values(), self.module]:
            for mk in [k for k in t.members if k[0] == "field" and re.match(r"^get[a-z]", k[2]) and len(k[2]) > 3
                       and re.search(r"\bget[A-Z]\w*\(\)", t.members[k].raw[0] if t.members[k].raw else "")]:
                m = t.members.pop(mk)
                fk = ("field", False, mk[2][3:])
                if fk not in t.members:
                    m.key = fk[2]
                    t.members[fk] = m

    def accessors_are_fields(self) -> None:
        """A parameterless blocking method returning a value (Go `Code()`, Java `value()`) is the accessor of the field of that name."""
        for t in [*self.types.values(), self.module]:
            for mk in [k for k, m in t.members.items() if k[0] == "method" and not k[1] and ("method", True, k[2]) not in t.members and len(m.sigs) == 1
                       and not m.sigs[0].params and m.sigs[0].ret not in ("void", "generic") and not m.sigs[0].is_async]:
                m = t.members.pop(mk)
                # Go and Rust cannot give a struct field and a method one name (Go: field `RootDir` and method `GetRootDir()`; Rust: field and
                # `get_root_dir()` beside the by-value setter `root_dir()`): `Get<X>` / `get_<x>` is then the accessor of the field `x` the same
                # type holds, and is that one property, not a second member
                shared = {"go": r"^Get[A-Z]\w*$", "rust": r"^get_\w+$"}.get(self.sdk)
                if shared and re.match(shared, m.name) and ("field", False, key(re.sub(r"^[Gg]et_?", "", m.name))) in t.members:
                    continue
                java_getter = self.sdk == "java" and re.match(r"^get[A-Z]", m.name)  # Java's `getFoo()` is the accessor of the field `foo`
                fk = ("field", False, key(m.name[3:]) if java_getter else mk[2])
                if fk not in t.members:
                    # the accessor's own result type says whether the property is optional (Java `Optional<T>`, Rust `Option<T>`, Go `*T`, Python `T | None`, TypeScript `T | undefined`, C# `T?`)
                    optional = m.raw[0] in self.java_nullable or bool(re.search(r"(?:->\s*(?:Result<\s*)?Option<|\bOptional<)", m.raw[0])) or (self.sdk == "go" and bool(re.search(r"\(\)\s+\*", m.raw[0]))) \
                        or bool({"python": re.search(r"->\s*[^>]*\|\s*None\s*$", m.raw[0]), "typescript": re.search(r"\)\s*:\s*[^:]*\|\s*undefined\s*$", m.raw[0]),
                                 "csharp": re.search(r"\S\?\s+\w+\(\)\s*$", m.raw[0])}.get(self.sdk))
                    t.members[fk] = Member(m.key, "field", m.name, sigs=[Sig((), m.sigs[0].ret, False, False, m.raw[0])], optional=optional, raw=m.raw)

    def normalise_protocol_results(self) -> None:
        """A constructor has no result (Go/Rust spell it as a function returning the object); iteration returns the language's own
        iterator type (the stream itself, a generator, an iterator): the protocol member is compared, not its iterator type."""
        if self.sdk == "go":
            # Go has no omitted parameters: the root error's `cause?` is its zero value (nil); `code?` is a pointer, nil when absent; `details` is required, as in Rust.
            # Only the root error's constructor is read this way; every other parameter keeps the optionality it declares.
            for m in self.types.get("error:ish", TypeInfo("", "")).members.values():
                if m.kind == "ctor":
                    for sig in m.sigs:
                        sig.params = tuple((n, c, o or n == "cause", v) for n, c, o, v in sig.params)
        for t in [*self.types.values(), self.module]:
            for mk, m in t.members.items():
                if m.kind == "ctor" or mk[2] in ("iter", "aiter"):
                    for sig in m.sigs:
                        sig.ret = "void" if m.kind == "ctor" else "iteration"

    def collapse_java_overloads(self) -> None:
        """Java has no default parameters: `f()` and `f(request)` are one method with an optional trailing parameter."""
        if self.sdk != "java":
            return
        for t in [*self.types.values(), self.module]:
            for m in t.members.values():
                if m.kind not in ("method", "ctor") or len(m.sigs) < 2:
                    continue
                sigs = sorted(m.sigs, key=lambda s: len(s.params))
                longest = sigs[-1]
                if all(longest.params[: len(s.params)] == s.params and s.ret == longest.ret and s.is_async == longest.is_async for s in sigs[:-1]):
                    shortest = len(sigs[0].params)
                    params = tuple((n, c, o or i >= shortest, r) for i, (n, c, o, r) in enumerate(longest.params))
                    m.sigs = [Sig(params, longest.ret, longest.is_async, longest.cancellable, longest.raw)]


def rust_split(text: str, sep: str = ",") -> list[str]:
    """`base.split_top` for Rust types: `->` is an arrow, not a closing angle bracket."""
    return [p.replace("\0", "->") for p in base.split_top(text.replace("->", "\0"), sep)]


def rust_close(text: str, start: int) -> int:
    """`base.close_paren` for Rust types (`->` is not a bracket)."""
    return base.close_paren(text.replace("->", "\0\0"), start)


def rust_params(text: str) -> list:
    out = []
    for part in rust_split(text):
        name, _, typ = part.partition(":")
        if re.match(r"^&?(?:'\w+ )?(?:mut )?self$", part.strip()):
            continue
        out.append(base.Param(name.strip(), typ.strip(), typ.strip().startswith("Option<")))
    return out


def parse_rust(line: str):
    """One line of the Rust lock (sdks/generator/api_lock.py `rust_api`):

      [async ]fn ish.[Owner::]name(params) [-> R]   a free function, or a method/associated function of Owner
      struct ish.Name | struct ish.Name(T, ...)     a struct (a tuple struct with its public fields)
      enum ish.Name / variant ish.Name::V[(T)]      an enum and each of its variants
      trait ish.Name                                a trait (its methods are `fn ish.Name::m`)
      type ish.Name[<T>] = T                        a type alias or a re-export
      field ish.Owner.name: T                       a public struct field
      const ish.Owner::NAME: T | const ish.NAME: T  an associated constant (the value of an open enum) or a module constant
      impl ish.Owner: Iterator<Item = T>            the std protocol trait a type implements (iteration)
    """
    d = base.Decl("rust", line)
    # the `types` and `errors` modules of the crate are one namespace with the crate root for the comparison
    line = re.sub(r"\bish\.(?:types|errors)\.", "ish.", line)
    line = re.sub(r"\b(?:types|errors)\.(?=[A-Z])", "", line)
    m = re.match(r"^(async )?fn ish\.(?:(\w+)::)?(\w+)\(", line)
    if m:  # `Owner::name` is a method of a type; no owner: a free function
        j = rust_close(line, m.end() - 1)
        d.owner = m.group(2) or ""
        d.kind, d.name, d.is_async = ("method" if d.owner else "function"), m.group(3), bool(m.group(1))
        d.static = bool(d.owner) and not re.match(r"^&?(?:'\w+ )?(?:mut )?self\b", line[m.end():j].strip())
        d.params = rust_params(line[m.end():j])
        d.ret = line[j + 1:].strip()[2:].strip() if line[j + 1:].strip().startswith("->") else ""
        parent = API_CLASSES.get(d.owner, {}).get("extends") or d.owner  # `AsyncTool::new` returns the `Tool` it extends (host-ergonomics table, "Tool kinds")
        if d.name == "new" and d.static and re.match(rf"^(?:Result<)?(?:{d.owner}|{parent})\b", d.ret):
            d.kind = "ctor"  # Rust's constructor: the associated function `new` that returns the type
        return d
    m = re.match(r"^callback ish\.(\w+) = (.*)$", line)
    if m:  # the name of a handler type the crate does not export: a callback (see `Canon.callable_enums`), not a type of the API
        d.kind, d.name, d.ret = "callback", m.group(1), m.group(2)
        return d
    m = re.match(r"^(struct|enum|trait|type) ish\.(\w+)(?:<[^>]*>)?(.*)$", line)
    if m:
        d.kind, d.name = "type", m.group(2)
        d.type_kind = {"struct": "record", "enum": "enum", "trait": "interface", "type": "alias"}[m.group(1)]
        tail = m.group(3).strip()
        d.ret = tail[1:-1] if tail.startswith("(") else tail.lstrip("= ").strip()
        if m.group(1) == "struct" and d.ret == "Error":  # a newtype over the one root error is Rust's way to extend it
            d.bases = ["Error"]
        return d
    m = re.match(r"^field ish\.(\w+)\.(\w+): (.*)$", line)
    if m:
        d.kind, d.owner, d.name, d.ret = "field", m.group(1), m.group(2), m.group(3)
        return d
    m = re.match(r"^variant ish\.(\w+)::(\w+)(.*)$", line)
    if m:
        d.kind, d.owner, d.name, d.ret = "enum-member", m.group(1), m.group(2), m.group(3).strip()
        return d
    m = re.match(r"^const ish\.(?:(\w+)::)?(\w+): (.*)$", line)
    if m:
        d.kind, d.owner, d.name, d.ret, d.static = "const", m.group(1) or "", m.group(2), m.group(3), True
        return d
    m = re.match(r"^impl ish\.(\w+): Default$", line)
    if m:
        d.kind, d.owner, d.name = "default", m.group(1), "Default"
        return d
    m = re.match(r"^impl ish\.(\w+): Iterator<Item = (.*)>$", line)
    if m:  # std iteration is the canonical `__iter__`
        d.kind, d.owner, d.name, d.ret = "method", m.group(1), "__iter__", "Iterator<" + m.group(2) + ">"
        return d
    m = re.match(r"^impl ish\.(\w+): Stream<Item = (.*)>$", line)
    if m:  # std async iteration (futures::Stream) is the canonical `__aiter__`
        d.kind, d.owner, d.name, d.ret = "method", m.group(1), "__aiter__", "Stream<" + m.group(2) + ">"
        return d
    d.kind = "?"
    return d


def load_models(locks: Path | None = None) -> dict[str, Model]:
    locks = locks or LOCKS
    decls = base.load_decls(locks)
    rust = locks / "rust.txt"
    if not rust.is_file():  # a missing lock is not an empty declaration list
        raise FileNotFoundError(f"the Rust API lock is missing: {rust}")
    decls["rust"] = [parse_rust(line) for line in rust.read_text(encoding="utf-8").splitlines() if line.strip()]
    if not decls["rust"]:
        raise ValueError(f"the Rust API lock holds no declaration: {rust}")
    # Rust builds a request or option type with `X::new()` and one by-value setter per member (`fn X::member(mut self, value) -> X`):
    # the setter is construction (ALLOWED["construction"]) and stands for the member it sets: a member the type holds as a field, or a
    # host function it holds privately (a model function, a tool stage), is the field of that name.
    fields = {(d.owner, d.name) for d in decls["rust"] if d.kind == "field"}
    setters = {(d.owner, d.name) for d in decls["rust"] if d.kind == "method" and not d.static and len(d.params) == 1 and d.ret.strip() == d.owner
               and re.search(r"\(mut self, \w+:", d.raw)}
    for d in decls["rust"]:
        if d.kind == "method" and not d.static and not d.is_async and len(d.params) == 1 and d.ret.strip() == d.owner \
                and re.search(r"\(mut self, \w+:", d.raw) and not d.name.startswith("with_"):
            # `x_async(function returning a Future)` beside the setter `x(function)` of the same type is the async form of the one host
            # function member `x` (Rust types a blocking and an async function differently; the other languages take either as one value)
            twin = d.name.removesuffix("_async") if d.name.endswith("_async") else None
            async_form = twin is not None and "Future" in d.params[0].type and (d.owner, twin) in setters
            d.kind, d.ret = ("skip", "") if (d.owner, d.name) in fields or async_form else ("field", d.params[0].type)
            d.params = []
    return {sdk: Model(sdk, decls[sdk]) for sdk in SDKS}


def verified_private_options(lock_text: str, description: dict) -> tuple[set[str], list[str]]:
    """The Python private `_<Request>Options` TypedDicts that are verified to be a method's (or constructor's) options value, and the problems
    with the ones that are not. A private type qualifies when it is used only as the `**options: Unpack[types._X]` of described methods or
    constructors, and its keys equal what api.json says those take: `options.names` (plus `extra` where the request type is `extra: "send"`),
    for a constructor the request type's caller-facing members that are not positional. The name alone proves nothing."""
    keys: dict[str, set[str]] = {}
    for m in re.finditer(r"^[\w.]+: field (_\w+Options)\.(\w+):", lock_text, re.M):
        keys.setdefault(m.group(1), set()).add(m.group(2))
    classes = {m.group(1) for m in re.finditer(r"^[\w.]+: class (_\w+Options)\(", lock_text, re.M)}
    ok: set[str] = set()
    problems: list[str] = []
    for name in sorted(classes):
        uses = re.findall(rf"^[\w.]+: (?:@\w+ )*(?:async )?def (\w+)\.(\w+)\([^\n]*\*\*\w+: Unpack\[(?:types\.)?{name}\]", lock_text, re.M)
        elsewhere = [l for l in lock_text.split("\n") if name in l and f"Unpack[types.{name}]" not in l and f"Unpack[{name}]" not in l
                     and not re.match(rf"^[\w.]+: (?:class|field|__all__) {name}\b", l)]
        if not uses:
            problems.append(f"{name}: no described method or constructor takes it as its options")
            continue
        if elsewhere:
            problems.append(f"{name}: used other than as an options value ({elsewhere[0].strip()[:80]})")
            continue
        wrong = []
        for cls, member in uses:
            want = expected_option_keys(description, cls, member)
            if want is None:
                wrong.append(f"{cls}.{member} is not a described method or constructor")
            elif want != keys.get(name, set()):
                wrong.append(f"{cls}.{member}: keys {sorted(keys.get(name, set()))} differ from api.json {sorted(want)}")
        if wrong:
            problems.append(f"{name}: " + "; ".join(wrong))
        else:
            ok.add(name)
    return ok, problems


def expected_option_keys(description: dict, cls: str, member: str) -> set[str] | None:
    """The keys of the options value of the described `cls.member` (a constructor is `__init__`): api.json `options.names` plus `extra` for a
    `send` request; a constructor's are the class's members that are not positional."""
    base = member[: -len("_async")] if member.endswith("_async") else member
    c = description["classes"].get(cls)
    if c is None:
        return None
    if member == "__init__":
        # the constructor's options are the class's own members that are not positional (api.json classes.<C>.members)
        names = {m["name"] for m in c.get("members", []) if not m.get("positional")}
        t = description["types"].get((c.get("creator") or {}).get("request") or "", {})
    else:
        me = next((m for m in c.get("methods", []) if m["name"] == base), None)
        if me is None:
            return None
        names = set(me["options"]["names"])
        t = description["types"].get(me.get("request") or "", {})
    if t.get("extra") == "send":
        names.add("extra")
    return names
