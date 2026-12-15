"""Canonical signature model of the five SDKs, read from the public API locks (sdks/generator/api/<sdk>.txt).

This module turns every lock line into a language-neutral signature so the parity gate (check_sdk_signature_parity.py)
can compare *signatures*, not names. The only differences it erases are the ones the goal allows, and each is an entry of
ALLOWED below, kept small and explicit:

  casing       every name compares by its lower-case alphanumerics (snake_case, camelCase, PascalCase and UPPER_SNAKE of one
               name are one name); Go drops the package name; Go/Rust `Error` is `IshError` (the client is `IshClient` in every SDK); a C# interface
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
               literal syntax; a Java record sets a member by name with `with<Field>`: a method of the record whose `<Field>` is one of
               the record's own components, that takes exactly that component's type (an Optional<T> component takes a T) and returns
               the record, is construction by name (Python keyword arguments, C# object initializers). A `withX` of any other shape
               (another name, another type, another result) is not construction and stays a finding.
  protocol     the language's own object protocol is not a feature: Python dunders other than the mapped ones, Java
               `equals`/`hashCode`/`toString`, Go `Error/Unwrap/Is/As/MarshalJSON/UnmarshalJSON`, C# operators and
               `Equals/GetHashCode/ToString/Deconstruct/PrintMembers`. Iteration, async iteration and release are mapped to
               the canonical `__iter__` / `__aiter__` / `close` / `closeAsync` (see PROTOCOL_MAP).

Nothing else is normalised. In particular nothing is removed because it is "SDK-filled", "open" or "name-only".
"""

from __future__ import annotations

import re
import sys
from dataclasses import dataclass, field
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import lock_parsers as base  # noqa: E402  (only the lock parsers are used; none of the checkers' normalisations)

ROOT = base.ROOT
# Rust is the sixth SDK: the crate `ish-harness`, generated from the same surface as the other five.
SDKS = (*base.SDKS, "rust")
LOCKS = base.LOCKS

ALLOWED = {
    "casing": "names compare by lower-case alphanumerics; Go drops its package prefix; Go/Rust Error is IshError (the client is IshClient in every SDK); "
              "C# interfaces drop the I prefix; Error (Python, TypeScript, Go) and Exception (C#, Java) are one error suffix",
    "async": "<name>Async returns the language future; the future is unwrapped before comparison",
    "cancellation": "the cancellation parameter of each language is not an option",
    "numbers": "TypeScript number stands for int and float",
    "go-errors": "Go (T, error) is T; a bare error result is void",
    "java-default": "Java trailing-parameter prefix overloads are one method with optional trailing parameters",
    "construction": "__init__/constructor/NewX/constructors/Rust X::new are construction, not API; so is a Java record's with<Field>(T) -> the record, "
                    "for a component <Field> of that record (construction by name, as Python keyword arguments and C# object initializers)",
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
# Scope protocols (`with`/`using`/try-with-resources/`Symbol.dispose`) are language syntax around close(), which is the compared member:
# Go and Rust have no such hook, so entering and exiting a scope is not a feature.
SCOPE_PROTOCOL = {"enter", "aenter", "exit", "aexit"}
# Go has no static methods: the package function `<Kind><Type>[Async]` is the static member `Type.<kind>[Async]` (as `New<Type>` is the
# constructor). Kinds: the facade constructors (create/attach/borrow/open) and the handler constructors (blocking/asynchronous).
GO_FACTORY = re.compile(r"^(Create|Attach|Borrow|Open|Blocking|Asynchronous)([A-Z]\w*?)(Async)?$")

FUTURE = re.compile(r"^(?:java\.util\.concurrent\.)?(Promise|Task|ValueTask|CompletableFuture|Future|Awaitable|Coroutine|\*Future|CompletionStage)\b\s*[<\[]?")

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
    raw: list = field(default_factory=list)


def key(name: str) -> str:
    return re.sub(r"[^0-9a-z]", "", name.lower())


def strip_async_name(sdk: str, name: str) -> tuple[str, bool]:
    m = re.match(r"^(.*?)(?:_async|Async)$", name)
    if m and m.group(1):
        return m.group(1), True
    return name, False


class Canon:
    """Per-SDK canonicalisation context: which names are interfaces, errors, type aliases."""

    def __init__(self, sdk: str, decls: list):
        self.sdk = sdk
        self.interfaces = {d.name for d in decls if d.kind == "type" and d.type_kind == "interface"} if sdk == "csharp" else set()
        self.type_names = {d.name for d in decls if d.kind == "type"}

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
        if self.sdk == "rust":
            t = re.sub(r"^&(?:mut\s+)?(?:'\w+\s+)?", "", t)
            t = re.sub(r"^(?:std::)?(?:sync::|rc::|boxed::|borrow::)?(?:Arc|Box|Rc|Cow)<(.*)>$", r"\1", t)
            m = re.match(r"^Option<(.*)>$", t)
            if m:
                inner, _ = self.cat(m.group(1))
                return inner, True
            t = re.sub(r"^(?:impl|dyn) ", "", t)
            if re.match(r"^(?:Fn|FnMut|FnOnce)\(", t):
                return "callable", False
            m = re.match(r"^(?:BoxFuture|(?:std::future::)?Future<Output =)\s*<?(.*?)>?$", t)
            if t.startswith(("BoxFuture<", "std::future::Future<Output = ")) and m:
                return self.cat(m.group(1))
            if re.match(r"^Into<(.*)>$", t):
                return self.cat(t[5:-1])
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
            if t.startswith("*") and not t.startswith("*Future"):
                optional = True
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
        # TypeScript arrays / tuples
        if t.endswith("[]") and not t.startswith("[]"):
            return "list<" + self.cat(t[:-2])[0] + ">", optional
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
        if re.match(r"^(Callable|Func|Action|Function|java\.util\.function\.\w+|BiFunction|Supplier|Consumer|Predicate)\b", t) \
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
        if low == "jsonobject" or low == "jsonarray":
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
    primitive = CANCELLATION_TYPES.fullmatch(re.sub(r"^&|^Option<(?:&)?(.*)>$", r"\1", p.type.strip()).strip().rstrip("?"))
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
            if parts and parts[-1].strip() == "error":
                r = parts[0].strip() if len(parts) == 2 else ""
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
        if canon.sdk == "go" and p.type.startswith("*"):
            optional = True
        params.append((key(name) if name else "", cat, optional, p.name.startswith("*")))
    ret, is_future, _ = unwrap_result(canon, d.ret)
    return Sig(tuple(params), ret, is_future or d.is_async or force_async, cancellable, d.raw)


def field_optional(sdk: str, d) -> bool:
    raw = d.raw
    if sdk == "typescript":
        return bool(re.match(r"^\w+\.(?:(?:static|readonly|get|set|abstract|protected|async|override) )*(?:\[[^\]]*\]|\"[^\"]*\"|\w+)\?", raw[len("index: "):]))
    if sdk == "go":
        return "omitzero" in raw or "omitempty" in raw or d.ret.split("`")[0].strip().startswith("*")
    if sdk == "python":
        return bool(re.search(r"\|\s*None\b|Optional\[", d.ret))
    if sdk == "csharp":
        return d.ret.strip().endswith("?")
    return bool(re.search(r"Optional<|@Nullable", d.ret)) or d.ret.strip().endswith("?")


class Model:
    """The canonical model of one SDK."""

    def __init__(self, sdk: str, decls: list):
        self.sdk = sdk
        self.decls = decls
        self.canon = Canon(sdk, decls)
        self.types: dict[str, TypeInfo] = {}
        self.module: TypeInfo = TypeInfo("", "<module>")
        self.problems: list[str] = []
        self.build()

    def type_for(self, name: str) -> TypeInfo:
        k = self.canon.type_key(name)
        return self.types.setdefault(k, TypeInfo(k, name))

    def is_with(self, d, components: dict[str, dict[str, str]]) -> bool:
        """Java construction by name: `with<Field>` on a record whose component `<Field>` it sets (see ALLOWED["construction"])."""
        m = re.match(r"^with([A-Z]\w*)$", d.name) if d.kind == "method" and d.owner and not d.static else None
        if not m or len(d.params) != 1:
            return False
        owner = self.canon.type_key(d.owner)
        field_type = components.get(owner, {}).get(key(m.group(1)))
        return field_type is not None and self.canon.cat(d.params[0].type)[0] == field_type \
            and self.canon.type_key(d.ret.strip()) == owner

    def build(self) -> None:
        sdk = self.sdk
        canon = self.canon
        for d in self.decls:
            if d.kind == "type":
                t = self.type_for(d.name)
                t.kind, t.decl = d.type_kind, d
                t.bases = [canon.type_key(b) for b in d.bases]
                t.raw.append(d.raw)
            elif sdk == "python" and d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret):
                t = self.type_for(d.name)  # a Python handler type is a Callable alias
                t.kind, t.decl = "func", d
                t.raw.append(d.raw)
        components: dict[str, dict[str, str]] = {}  # Java: record -> {component key: its canonical type}
        if sdk == "java":
            for d in self.decls:
                if d.kind == "field" and d.owner and self.type_for(d.owner).kind == "record" and not d.static:
                    components.setdefault(canon.type_key(d.owner), {})[key(d.name)] = canon.cat(d.ret)[0]
        for d in self.decls:
            if sdk == "java" and self.is_with(d, components):
                continue
            if d.kind in ("type", "skip", "?", "embedded") or (sdk == "python" and d.kind == "const" and re.match(r"^(typing\.)?Callable\b", d.ret)):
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
                    (sdk == "python" and not d.ret and owner.decl is not None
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
                owner.members[("field", False, "extra")] = Member("extra", "field", "extra", sigs=[Sig((), "map<string,json>", False, False, d.raw)], optional=False)
                continue
            # protocol and intrinsic members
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
                m.optional = m.optional or opt or field_optional(sdk, d)
                m.static = d.static
                m.raw.append(d.raw)
                continue
            if d.kind in ("method", "function"):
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
        self.collapse_java_overloads()
        self.accessors_are_fields()
        self.normalise_protocol_results()

    def accessors_are_fields(self) -> None:
        """A parameterless blocking method returning a value (Go `Code()`, Java `value()`) is the accessor of the field of that name."""
        for t in [*self.types.values(), self.module]:
            for mk in [k for k, m in t.members.items() if k[0] == "method" and not k[1] and ("method", True, k[2]) not in t.members and len(m.sigs) == 1
                       and not m.sigs[0].params and m.sigs[0].ret not in ("void", "generic") and not m.sigs[0].is_async]:
                m = t.members.pop(mk)
                fk = ("field", False, mk[2])
                if fk not in t.members:
                    # the accessor's own result type says whether the property is optional (Java `Optional<T>`, Rust `Option<T>`)
                    optional = bool(re.search(r"(?:->\s*Option<|\bOptional<)", m.raw[0])) or (self.sdk == "go" and bool(re.search(r"\(\)\s+\*", m.raw[0])))
                    t.members[fk] = Member(m.key, "field", m.name, sigs=[Sig((), m.sigs[0].ret, False, False, m.raw[0])], optional=optional, raw=m.raw)

    def normalise_protocol_results(self) -> None:
        """A constructor has no result (Go/Rust spell it as a function returning the object); iteration returns the language's own
        iterator type (the stream itself, a generator, an iterator): the protocol member is compared, not its iterator type."""
        if self.sdk == "go":
            # Go has no omitted parameters: the root error's `code?`, `details?` and `cause?` are its zero values ("", nil, nil).
            # Only the root error's constructor is read this way; every other parameter keeps the optionality it declares.
            for m in self.types.get("error:ish", TypeInfo("", "")).members.values():
                if m.kind == "ctor":
                    for sig in m.sigs:
                        sig.params = tuple((n, c, o or n in ("code", "details", "cause"), v) for n, c, o, v in sig.params)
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
    m = re.match(r"^(async )?fn ish\.(?:(\w+)::)?(\w+)\(", line)
    if m:  # `Owner::name` is a method of a type; no owner: a free function
        j = rust_close(line, m.end() - 1)
        d.owner = m.group(2) or ""
        d.kind, d.name, d.is_async = ("method" if d.owner else "function"), m.group(3), bool(m.group(1))
        d.static = bool(d.owner) and not re.match(r"^&?(?:'\w+ )?(?:mut )?self\b", line[m.end():j].strip())
        d.params = rust_params(line[m.end():j])
        d.ret = line[j + 1:].strip()[2:].strip() if line[j + 1:].strip().startswith("->") else ""
        if d.name == "new" and d.static and re.match(rf"^(?:Result<)?{d.owner}\b", d.ret):
            d.kind = "ctor"  # Rust's constructor: the associated function `new` that returns the type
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
    decls["rust"] = [parse_rust(line) for line in rust.read_text(encoding="utf-8").splitlines() if line.strip()] if rust.is_file() else []
    return {sdk: Model(sdk, decls[sdk]) for sdk in SDKS}
