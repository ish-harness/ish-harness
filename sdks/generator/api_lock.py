#!/usr/bin/env python3
"""Public API lock for the generated Go, C#, Java, Python, TypeScript and Rust SDKs.

Extracts every public declaration (types, functions, methods, constructors, fields with their Go json tags, embedded Go
fields, record components, constants, interface methods and enum members) from the SDK sources, normalised to one line each, and compares it with the checked-in lock in api/<lang>.txt.

  * a declaration that disappeared or changed is BREAKING (needs a major version);
  * a new declaration is ADDITIVE (minor version).
Any difference fails until the lock is updated with --update, which prints the classification so the reviewer can pick
the version bump. Regenerating the SDK from unchanged Rust specs must never change the lock.

TypeScript: the declarations of the emitted `index.d.ts` (compiled in memory from sdks/typescript/src with the SDK's own
TypeScript compiler, so `npm ci` in sdks/typescript is a prerequisite): every exported type, interface, class, function and
constant, and every non-private member of an exported class or interface (a member line carries its owner).

Python declarations come from the generated `ish` package (ast): public module-level functions, classes (with bases and
decorators), public methods and dunders, class-level fields, public module-level names and package re-exports. Python
default values are part of the API (removing one breaks callers), so they are kept.

Rust: the public API of the crate `ish-harness`, read from its generated sources (see `rust_api`).

Usage: api_lock.py [--update] [--lang go|csharp|java|python|typescript|rust]
"""

from __future__ import annotations

import ast
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LOCK_DIR = Path(__file__).resolve().parent / "api"
SOURCES = {
    "go": [ROOT / "sdks/go/ish"],
    "csharp": [ROOT / "sdks/csharp/ish"],
    "java": [ROOT / "sdks/java/src/main/java/io/github/ishharness"],
    "python": [ROOT / "sdks/python/src/ish"],
    "typescript": [ROOT / "sdks/typescript/src"],
    "rust": [ROOT / "crates/ish-harness/src"],
}
EXT = {"go": "*.go", "csharp": "*.cs", "java": "*.java", "python": "*.py", "typescript": "*.ts", "rust": "*.rs"}
TS_DIR = ROOT / "sdks/typescript"
# Emits index.d.ts in memory and prints one JSON row per public declaration: [owner or null, declaration text].
TS_DECLARATIONS = r"""
import ts from "./node_modules/typescript/lib/typescript.js";
const config = ts.getParsedCommandLineOfConfigFile("tsconfig.json", {}, { ...ts.sys, onUnRecoverableConfigFileDiagnostic: () => {} });
const options = { ...config.options, declaration: true, emitDeclarationOnly: true, noEmit: false };
const emitted = new Map();
const program = ts.createProgram(config.fileNames, options);
program.emit(undefined, (name, text) => { if (name.endsWith(".d.ts")) emitted.set(name, text); }, undefined, true);
const index = [...emitted.keys()].find((name) => name.endsWith("/index.d.ts"));
if (index === undefined) throw new Error("index.d.ts was not emitted");
const hidden = (node) => node.modifiers?.some((m) => m.kind === ts.SyntaxKind.PrivateKeyword) || (node.name && ts.isPrivateIdentifier(node.name));
const rows = [];
const enumObject = (source, statement) => {
  if (!ts.isVariableStatement(statement) || statement.declarationList.declarations.length !== 1) return false;
  const declaration = statement.declarationList.declarations[0];
  if (!declaration.type || !ts.isTypeLiteralNode(declaration.type) || !ts.isIdentifier(declaration.name)) return false;
  return source.statements.some((other) => ts.isTypeAliasDeclaration(other) && other.name.text === declaration.name.text);
};
// `export * from "./module.js"` re-exports that module's declarations: they are index declarations too. `export * as ns from
// "./module.js"` (the `types` and `errors` namespaces of 0.2.0) re-exports them under the namespace `ns`: each statement carries it.
const moduleOf = (file, statement) => file.slice(0, file.lastIndexOf("/") + 1) + statement.moduleSpecifier.text.replace(/^\.\//, "").replace(/\.js$/, ".d.ts");
const statements = (file, space = "") => {
  const source = ts.createSourceFile(file, emitted.get(file), ts.ScriptTarget.Latest, true);
  return source.statements.flatMap((statement) => {
    if (ts.isExportDeclaration(statement) && !statement.exportClause && statement.moduleSpecifier && !statement.isTypeOnly) {
      const target = moduleOf(file, statement);
      if (emitted.has(target)) return statements(target, space);
    }
    if (ts.isExportDeclaration(statement) && statement.exportClause && ts.isNamespaceExport(statement.exportClause) && statement.moduleSpecifier) {
      const target = moduleOf(file, statement);
      if (emitted.has(target)) return statements(target, statement.exportClause.name.text);
    }
    // `export { A, type B } from "./module.js"` re-exports the named declarations of that module.
    if (ts.isExportDeclaration(statement) && statement.exportClause && ts.isNamedExports(statement.exportClause) && statement.moduleSpecifier) {
      const target = moduleOf(file, statement);
      const names = new Set(statement.exportClause.elements.filter((e) => !e.propertyName).map((e) => e.name.text));
      if (emitted.has(target)) return statements(target, space).filter(([, s]) => names.has((s.name ?? s.declarationList?.declarations?.[0]?.name)?.text));
    }
    return [[source, statement, space]];
  });
};
for (const [source, statement, space] of statements(index)) {
  if (!statement.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) continue;
  if (ts.isClassDeclaration(statement) || ts.isInterfaceDeclaration(statement)) {
    const text = statement.getText(source);
    rows.push([null, text.slice(0, statement.members.pos - statement.getStart(source) - 1).trim(), space]);  // the header, up to the body's brace
    for (const member of statement.members) if (!hidden(member)) rows.push([statement.name.text, member.getText(source), space]);
  } else if (ts.isModuleDeclaration(statement) && statement.body && ts.isModuleBlock(statement.body)) {
    // `export namespace T { function f(...) }` merged with the type T: its functions are static members of T.
    for (const inner of statement.body.statements) {
      if (!ts.isFunctionDeclaration(inner) || !inner.name) continue;
      const text = inner.getText(source);
      rows.push([statement.name.text, "static " + text.slice(text.indexOf(inner.name.text)).replace(/;$/, ""), space]);
    }
  } else if (enumObject(source, statement)) {
    // `export const E = {...} as const` beside `export type E = ...` (a string enum, spelled as the Op table): its
    // values are members of the type E.
    const declaration = statement.declarationList.declarations[0];
    for (const member of declaration.type.members) rows.push([declaration.name.text, member.getText(source), space]);
  } else {
    rows.push([null, statement.getText(source), space]);
    // `export type D = { a?: string; ... }` is a record: each member is a declaration of D, as an interface's member is.
    if (ts.isTypeAliasDeclaration(statement) && ts.isTypeLiteralNode(statement.type)) {
      for (const member of statement.type.members) rows.push([statement.name.text, member.getText(source), space]);
    }
  }
}
process.stdout.write(JSON.stringify(rows));
"""


def typescript_api() -> list[str]:
    if not (TS_DIR / "node_modules/typescript").is_dir():
        raise SystemExit("api_lock.py: run `npm ci` in sdks/typescript first (the TypeScript lock is read from index.d.ts)")
    out = subprocess.run(["node", "--input-type=module", "-e", TS_DECLARATIONS], cwd=TS_DIR, capture_output=True, text=True)
    if out.returncode:
        raise SystemExit(f"api_lock.py: emitting index.d.ts failed:\n{out.stderr}")
    # a declaration of a namespace (`export * as types`) is `index.types: ...`, the way a Python module's is `ish.types: ...`
    return sorted({squash(f"index{'.' + space if space else ''}: {owner + '.' if owner else ''}{text.rstrip(';')}") for owner, text, space in json.loads(out.stdout)})


def python_private_classes() -> dict[str, ast.ClassDef]:
    """The private classes of the package by name: every class of a private module (`_kernel`, ...) and every `_Name` class of any module.
    They are the bases a public class may inherit public members from."""
    found: dict[str, ast.ClassDef] = {}
    for path in sorted((ROOT / "sdks/python/src/ish").glob("*.py")):
        private_module = path.name.startswith("_") and path.name != "__init__.py"
        found.update({n.name: n for n in ast.parse(path.read_text(encoding="utf-8")).body
                      if isinstance(n, ast.ClassDef) and (private_module or n.name.startswith("_"))})
    return found


def dataclass_init(node: ast.ClassDef, bases: list[ast.ClassDef] = []) -> str:
    """The `__init__` a `@dataclass` class gets from its fields (for the value classes: it is how they are built, so it is public API): `self`, then the fields
    without a default, then those with one, the keyword-only ones after `*`. A subclass has its `bases`' fields too, one it declares again where the
    base has it. Empty when the class is no dataclass."""
    call = next((d for d in node.decorator_list if (isinstance(d, ast.Name) and d.id == "dataclass") or (isinstance(d, ast.Call) and ast.unparse(d.func) == "dataclass")), None)
    if call is None:
        return ""
    if isinstance(call, ast.Call) and any(k.arg == "init" and isinstance(k.value, ast.Constant) and k.value.value is False for k in call.keywords):
        return ""
    all_kw = isinstance(call, ast.Call) and any(k.arg == "kw_only" and isinstance(k.value, ast.Constant) and k.value.value is True for k in call.keywords)
    plain, keyword = [], []
    fields = {m.target.id: m for c in [*bases, node] for m in c.body if isinstance(m, ast.AnnAssign) and isinstance(m.target, ast.Name)}
    for m in fields.values():
        if not (isinstance(m, ast.AnnAssign) and isinstance(m.target, ast.Name)) or ast.unparse(m.annotation).startswith("ClassVar"):
            continue
        value, kw = m.value, all_kw
        if isinstance(value, ast.Call) and ast.unparse(value.func) == "field":
            kw = kw or any(k.arg == "kw_only" and isinstance(k.value, ast.Constant) and k.value.value is True for k in value.keywords)
            default = next((k.value for k in value.keywords if k.arg == "default"), None)
            value = default
        text = f"{m.target.id}: {ast.unparse(m.annotation)}" + (f"={ast.unparse(value)}" if value is not None else "")
        (keyword if kw else plain).append(text)
    return ", ".join(["self", *plain, *(["*", *keyword] if keyword else [])])


def python_api(path: Path) -> list[str]:
    rel = path.relative_to(ROOT / "sdks/python/src").with_suffix("")
    parts = list(rel.parts)
    package = parts[-1] == "__init__"
    if package:
        parts.pop()
    if any(p.startswith("_") for p in parts[1:]):  # private modules (_kernel, _ish_core, _ops_gen) are not public API
        return []
    mod = ".".join(parts)
    tree = ast.parse(path.read_text(encoding="utf-8"))
    private = python_private_classes()
    out: list[str] = []

    def public(name: str) -> bool:
        return not name.startswith("_") or (name.startswith("__") and name.endswith("__"))

    def deco(node) -> str:
        return "".join(f"@{ast.unparse(d)} " for d in node.decorator_list)

    def func(node, owner: str) -> str:
        head = "async def" if isinstance(node, ast.AsyncFunctionDef) else "def"
        returns = f" -> {ast.unparse(node.returns)}" if node.returns else ""
        return f"{mod}: {deco(node)}{head} {owner}{node.name}({ast.unparse(node.args)}){returns}"

    classes = {c.name: c for c in tree.body if isinstance(c, ast.ClassDef)}

    def emit_class(node: ast.ClassDef) -> None:
        # a private generic base (`_PulledStream[StreamEvent]`) is no name a program has: its members are listed under the class
        bases = ", ".join(ast.unparse(b) for b in [*node.bases, *node.keywords] if not (isinstance(b, ast.Subscript) and ast.unparse(b.value).startswith("_")))
        parents = [classes[b.id] for b in node.bases if isinstance(b, ast.Name) and b.id in classes]
        held = {m.target.id for p in parents for m in p.body if isinstance(m, ast.AnnAssign) and isinstance(m.target, ast.Name)}
        # A field declared again is the base's member with a narrower signature, which the subclass's `__init__` line records; the decorator
        # that makes that `__init__` changes nothing else about the class.
        declares = {m.target.id for m in node.body if isinstance(m, ast.AnnAssign) and isinstance(m.target, ast.Name) and not ast.unparse(m.annotation).startswith("ClassVar")}
        narrows = bool(declares) and declares <= held
        decorators = "" if narrows else deco(node)
        out.append(f"{mod}: {decorators}class {node.name}({bases})")
        # A member inherited from a base the package keeps private (`_kernel.Object`: close, close_async, with / async with) is
        # public API of this class too: the lock lists it under the class, unless the class defines it itself.
        def declared(m) -> str:
            return m.target.id if isinstance(m, ast.AnnAssign) and isinstance(m.target, ast.Name) else getattr(m, "name", "")

        # a subscripted base (`_PulledStream[StreamEvent]`) is the base with its type variable read as that argument, `Self` as the class
        given = [ast.unparse(b.slice) for b in node.bases if isinstance(b, ast.Subscript)]
        read_as = lambda line: re.sub(r"\bSelf\b", node.name, re.sub(r"\b_Event\b", given[0], line)) if given else line
        inherited, pending, own = [], [getattr(b, "value", b) for b in node.bases if isinstance(b, (ast.Name, ast.Subscript))], {declared(m) for m in node.body}
        while pending:
            base = private.get(pending.pop(0).id)
            if base is not None:
                inherited += [m for m in base.body if isinstance(m, (ast.FunctionDef, ast.AsyncFunctionDef, ast.AnnAssign)) and declared(m)
                              and public(declared(m)) and declared(m) not in own]
                own |= {declared(m) for m in base.body}
                pending += [b for b in base.bases if isinstance(b, ast.Name)]
        init = dataclass_init(node, parents) if mod == "ish.values" else ""  # the value classes (Agent, Tool, Subagent) are built by it; data types are not
        if init and "__init__" not in own:
            out.append(f"{mod}: def {node.name}.__init__({init}) -> None")
        for member in [*node.body, *inherited]:
            if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(member.name):
                out.append(read_as(func(member, f"{node.name}.")) if member in inherited else func(member, f"{node.name}."))
            elif isinstance(member, ast.AnnAssign) and isinstance(member.target, ast.Name) and public(member.target.id) and not (narrows and member.target.id in declares):
                value = f" = {ast.unparse(member.value)}" if member.value is not None else ""
                out.append(f"{mod}: field {node.name}.{member.target.id}: {ast.unparse(member.annotation)}{value}")
            elif isinstance(member, ast.Assign):
                for target in member.targets:
                    for name in ast.walk(target):
                        if isinstance(name, ast.Name) and public(name.id):
                            out.append(f"{mod}: attribute {node.name}.{name.id}")

    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(node.name):
            out.append(func(node, ""))
        elif isinstance(node, ast.ClassDef) and (public(node.name) or re.fullmatch(r"_\w+Options", node.name)):
            emit_class(node)  # the private `_<Request>Options` TypedDict a method's `**options: Unpack[...]` names is public by reference: its keys are API
        elif isinstance(node, (ast.Assign, ast.AnnAssign)):
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            value = node.value
            if (isinstance(node, ast.Assign) and len(targets) == 1 and isinstance(targets[0], ast.Name) and public(targets[0].id)
                    and isinstance(value, ast.Call) and isinstance(value.func, ast.Name) and value.func.id == "TypedDict"
                    and len(value.args) == 2 and isinstance(value.args[1], ast.Dict)):
                # a functional `TypedDict("X", {...})` (used where a key is a Python keyword, e.g. ConditionNot.not): the class and its keys
                name = targets[0].id
                bases = ", ".join(["TypedDict", *(ast.unparse(k) for k in value.keywords)])
                out.append(f"{mod}: class {name}({bases})")
                for k, v in zip(value.args[1].keys, value.args[1].values):
                    if isinstance(k, ast.Constant) and isinstance(k.value, str) and public(k.value):
                        out.append(f"{mod}: field {name}.{k.value}: {v.value if isinstance(v, ast.Constant) and isinstance(v.value, str) else ast.unparse(v)}")
                continue
            for target in targets:
                if isinstance(target, ast.Attribute):  # `X.__doc__ = ...` documents X, it declares no name
                    continue
                for name in ast.walk(target):
                    if isinstance(name, ast.Name) and public(name.id) and name.id != "__all__":
                        alias = f" = {ast.unparse(value)}" if isinstance(value, (ast.Name, ast.Attribute, ast.Subscript)) else ""
                        out.append(f"{mod}: name {name.id}{alias}")
            if any(isinstance(x, ast.Name) and x.id == "__all__" for x in targets) and isinstance(value, (ast.List, ast.Tuple)):
                out.extend(f"{mod}: __all__ {ast.literal_eval(e)}" for e in value.elts)
        elif package and isinstance(node, ast.ImportFrom):
            for alias in node.names:
                name = alias.asname or alias.name
                if public(name) and alias.name in private and (node.module or "").startswith("_"):
                    emit_class(private[alias.name])  # a class of a private module the package re-exports is declared here, under its public module
                if public(name):
                    out.append(f"{mod}: export {name} from {'.' * node.level}{node.module or ''}.{alias.name}")
    return [squash(line) for line in out]


def squash(text: str) -> str:
    return re.sub(r"\s+", " ", text).strip()


def go_api(path: Path) -> list[str]:
    pkg = path.parent.name
    out: list[str] = []
    lines = path.read_text(encoding="utf-8").splitlines()
    current_type = None
    block = None  # "struct" | "const" | "var" | "interface"
    # A static class is the exported package value of an unexported type (`var Security security`): the methods of that type are the
    # public static methods of the class, so they are public API under the value's name (Go has no static methods).
    statics = {m.group(2): m.group(1) for m in (re.match(r"^var ([A-Z]\w*) ([a-z]\w*)$", ln) for ln in lines) if m}
    for raw in lines:
        line = raw.rstrip()
        if block:
            if line.startswith(")") or line == "}":
                block, current_type = None, None
                continue
            owner = f"{pkg}.{current_type}." if current_type else f"{pkg}."
            m = re.match(r"^\t(\*?)([A-Z][\w.]*(?:\[[^\]]*\])?)\s*(`[^`]*`)?\s*(//.*)?$", line)
            if m and block in ("field", "method"):
                # An embedded field (or an embedded interface): the type name alone, no field name.
                out.append(squash(f"embedded {owner}{m.group(1)}{m.group(2)} {m.group(3) or ''}"))
                continue
            m = re.match(r"^\t([A-Z]\w*)\b(.*)$", line)
            if m:
                body = m.group(2)
                tag = re.search(r"`[^`]*`", body)
                body = re.sub(r"`[^`]*`", "", body).split("//")[0]
                out.append(squash(f"{block} {owner}{m.group(1)}{body} {tag.group(0) if tag else ''}"))
            continue
        m = re.match(r"^func (\([^)]*\) )?([A-Z]\w*)(.*)\{?\s*$", line)
        static = re.match(r"^\(\w+ (\*?)\[?([a-z]\w*)", m.group(1)) if m and m.group(1) else None
        if static and static.group(2) in statics:
            out.append(squash(f"func {pkg}.({statics[static.group(2)]}) {m.group(2)}{m.group(3).rstrip('{').rstrip()}"))
            continue
        if m and m.group(1) and re.match(r"^\(\w+ \*?\[?[a-z]", m.group(1)):
            continue  # a method of an unexported type is not public API (it is reachable only through an exported interface)
        if m:
            recv = re.sub(r"\(\w+ ", "(", m.group(1) or "")
            out.append(squash(f"func {pkg}.{recv}{m.group(2)}{m.group(3).rstrip('{').rstrip()}"))
            continue
        m = re.match(r"^type ([A-Z]\w*)(\[[^\]]*\])? (struct|interface) \{\s*$", line)
        if m:
            out.append(squash(f"type {pkg}.{m.group(1)}{m.group(2) or ''} {m.group(3)}"))
            block, current_type = ("field" if m.group(3) == "struct" else "method"), m.group(1)
            continue
        m = re.match(r"^type ([A-Z]\w*)(.*)$", line)
        if m:
            out.append(squash(f"type {pkg}.{m.group(1)}{m.group(2)}"))
            # An alias of a type of an internal package (`type Future[T any] = core.Future[T]`) is that type under a public name: its
            # exported methods are public API of the alias, and are locked with it.
            alias = re.match(r"^(\[[^\]]*\])?\s*=\s*(\w+)\.([A-Z]\w*)(?:\[[^\]]*\])?\s*$", m.group(2).strip()) if "=" in m.group(2) else None
            internal = ROOT / "sdks/go/internal" / alias.group(2) if alias else None
            if alias and internal.is_dir():
                for source in sorted(internal.glob("*.go")):
                    for body in source.read_text(encoding="utf-8").splitlines():
                        method = re.match(rf"^func \(\w+ (\*?){alias.group(3)}(\[[^\]]*\])?\) ([A-Z]\w*)(.*?)\s*\{{?\s*$", body)
                        if method:
                            out.append(squash(f"func {pkg}.({method.group(1)}{m.group(1)}{method.group(2) or ''}) {method.group(3)}{method.group(4)}"))
            continue
        m = re.match(r"^(const|var) \($", line)
        if m:
            block = m.group(1)
            continue
        m = re.match(r"^(const|var) ([A-Z]\w*)(.*)$", line)
        if m:
            out.append(squash(f"{m.group(1)} {pkg}.{m.group(2)}{m.group(3)}"))
    return out


TYPE_DECL = re.compile(r"^(?:@\S+\s+)*(?:(public|protected|private|internal)\s+)?(?:(?:sealed|static|abstract|final|partial|readonly|unsafe|new)\s+)*"
                       r"(interface|enum|class|record|struct)\s+(\w+)")


def expand_record(decl: str) -> list[str]:
    """A Java record header becomes one line per component, so adding an optional component (a new schema field) is
    additive. The constructors of a record (the canonical one and the one of the required components) are construction, not
    API of their own, so they are not locked (the open enum value type, a record with constants of itself, keeps its constructor:
    it is the enum's shape). Removing or retyping a component is still breaking."""
    m = re.match(r"^(\S+: (?:public |protected )?(?:static |final )*record (\w+))\((.*)\)(.*)$", decl)
    if not m:
        return [decl]
    params, depth, current = [], 0, ""
    for ch in m.group(3):
        depth += ch in "<(" ; depth -= ch in ">)"
        if ch == "," and depth == 0:
            params.append(current.strip()); current = ""
        else:
            current += ch
    if current.strip():
        params.append(current.strip())
    head = squash(m.group(1) + m.group(4))
    return [head] + [squash(f"{m.group(1).split(':')[0]}: record-component {m.group(2)}: {p}") for p in params]


def brace_api(path: Path, lang: str) -> list[str]:
    """C# and Java: public declarations, with record/constructor headers joined across lines. Members of a public
    interface and the constants of a public enum are public without a modifier and are recorded too."""
    text = path.read_text(encoding="utf-8")
    if lang == "csharp":  # a brace inside a string literal (an interpolated `$"{{...}}"`) is not a block brace
        text = re.sub(r'"(?:\\.|[^"\\\n])*"', '""', text)
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"//[^\n]*", "", text)
    out: list[str] = []
    ns = path.stem
    pending, pending_where = "", ns
    stack: list[tuple[str, str, bool, bool]] = []  # (kind, name, public, constants still open)
    declared = None  # a type declaration waiting for its opening brace
    enum_records: set[str] = set()  # the records that hold constants of their own type: the open enum value types

    def track_braces(raw: str) -> None:
        nonlocal declared
        for char in raw:
            if char == "{":
                stack.append(declared if declared else ("other", "", False, False))
                declared = None
            elif char == "}" and stack:
                stack.pop()

    for raw in text.splitlines():
        line = raw.strip()
        if pending:
            pending += " " + line
            if pending.count("(") <= pending.count(")"):
                out.extend(expand_record(normalise(pending, lang, pending_where)) if lang == "java" else [normalise(pending, lang, pending_where)])
                pending = ""
            track_braces(raw)
            continue
        top = stack[-1] if stack else None
        owner = ".".join(frame[1] for frame in stack if frame[0] != "other")
        where = (owner or ns) if lang == "java" else (f"{ns}/{owner}" if owner else ns)
        if top and top[0] == "interface" and top[2] and line and not line.startswith(("{", "}", "[", "@", "public", "protected", "private", "internal")):
            member = re.sub(r"^default\s+", "", line)  # a static member stays static: it is a factory, not a call of the interface
            member = re.sub(r"@\w+(\([^)]*\))?\s*", "", member)
            member = re.sub(r"\[[A-Za-z][^\]]*\]\s*", "", member) if lang == "csharp" else member
            member = re.split(r"\s*(=>|\{(?!\s*get|\s*init|\s*set))", member)[0].rstrip(";").strip()
            if member and not member.startswith(("{", "}")):
                out.append(squash(f"{where}: interface-member {member}"))
        elif top and top[0] == "enum" and top[2] and top[3]:
            constant = re.sub(r"\[[A-Za-z][^\]]*\]\s*", "", line) if lang == "csharp" else line
            m = re.match(r"^([A-Za-z_]\w*)\b", constant)
            if m and not constant.startswith(("{", "}", "[", "@")):
                out.append(squash(f"{where}: enum-member {m.group(1)}"))
                if lang == "java" and constant.rstrip().endswith(";"):
                    stack[-1] = (top[0], top[1], top[2], False)
        # a public member of a type that is not itself public (a package-private or internal class) is not public API
        hidden = any(not frame[2] for frame in stack if frame[0] != "other")
        # the constructors of a Java record are its construction (a value type is built by the language's literal syntax in the other
        # SDKs), not API of their own; the open enum value type (a record with constants of itself) keeps its constructor, which is its shape
        if lang == "java" and top and top[0] == "record" and re.match(rf"^public static final {re.escape(top[1])} \w+ = new {re.escape(top[1])}\(", line):
            enum_records.add(top[1])
        construction = bool(lang == "java" and top and top[0] == "record" and re.match(rf"^(@\S+\s+)*public {re.escape(top[1])}\(", line)
                            and top[1] not in enum_records)
        if re.match(r"^(@\S+\s+)*(public|protected)\b", line) and not hidden and not construction:
            if line.count("(") > line.count(")"):
                pending, pending_where = line, where
            else:
                out.extend(expand_record(normalise(line, lang, where)) if lang == "java" else [normalise(line, lang, where)])
        m = TYPE_DECL.match(re.sub(r"\[[A-Za-z][^\]]*\]\s*", "", line) if lang == "csharp" else line)
        if m:

            public = m.group(1) in ("public", "protected") or bool(top and top[0] == "interface" and top[2])
            if top and not (top[2]):
                public = False
            declared = (m.group(2), m.group(3), public, m.group(2) == "enum")
            if "{" not in line and line.rstrip().endswith(";"):
                declared = None  # `public record X;` has no body
        track_braces(raw)
    return out


def normalise(decl: str, lang: str, file_stem: str) -> str:
    decl = re.sub(r"@\w+(\([^)]*\))?\s*", "", decl) if lang != "csharp" else decl  # Java annotations (in C# `@case` is an escaped identifier)
    decl = re.sub(r"\[[A-Za-z][^\]]*\]\s*", "", decl) if lang == "csharp" else decl  # C# attributes
    decl = re.sub(r"\basync\s+", "", decl) if lang == "csharp" else decl            # `async` is an implementation detail
    decl = re.split(r"\s*(=>|\{(?!\s*get|\s*init|\s*set))", decl)[0]               # drop bodies, keep { get; init; }
    # a default value is not API, but having one is: the parameter is optional (do not rewrite C# property initialisers)
    if not re.search(r"\{\s*get\s*;", decl):
        decl = re.sub(r"\s*=\s*[^,;(){}]+(?=[,)])", " = default", decl) if lang == "csharp" else re.sub(r"\s*=\s*[^,;(){}]+(?=[,)])", "", decl)
    if re.search(r"\b(const|static final|static readonly)\b", decl) and "(" not in decl.split("=")[0]:
        decl = decl.split("=")[0]                                            # a constant's value is not its API
    decl = decl.rstrip(";").strip()
    return squash(f"{file_stem}: {decl}")


# The Rust SDK is the crate `ish-harness` (crates/ish-harness/src, generated by sdks/generator/emit/rust*.py). Its lock is
# read from the generated sources: the items `lib.rs` re-exports and their public members, one line each (the line forms
# are listed in sdks/conformance/sdk_signature_model.py `parse_rust`). Comments, attributes and literals are dropped first,
# so a brace inside a string never counts; trait impls are not API except std iteration (`impl ish.X: Iterator<Item = T>`).


def rust_clean(text: str) -> str:
    """Drop comments and attributes; empty every string and char literal (their braces are not code)."""
    out, i, n = [], 0, len(text)
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            j = text.find("\n", i)
            i = n if j < 0 else j
            continue
        if text.startswith("/*", i):
            depth, i = 1, i + 2
            while i < n and depth:
                if text.startswith("/*", i):
                    depth, i = depth + 1, i + 2
                elif text.startswith("*/", i):
                    depth, i = depth - 1, i + 2
                else:
                    i += 1
            continue
        m = re.compile(r'b?r(#*)"').match(text, i)
        if m and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
            end = text.find('"' + m.group(1), m.end())
            out.append('""')
            i = end + 1 + len(m.group(1))
            continue
        if c == '"':
            j = i + 1
            while text[j] != '"':
                j += 2 if text[j] == "\\" else 1
            out.append('""')
            i = j + 1
            continue
        if c == "'":
            m = re.compile(r"'(\\.[^']*|[^\\'])'").match(text, i)
            if m:
                out.append("' '")
                i = m.end()
                continue
        out.append(c)
        i += 1
    text = "".join(out)
    # attributes: #[...] / #![...]
    res, i = [], 0
    while i < len(text):
        if text.startswith("#[", i) or text.startswith("#![", i):
            j = text.index("[", i)
            depth = 0
            while True:
                if text[j] == "[":
                    depth += 1
                elif text[j] == "]":
                    depth -= 1
                    if depth == 0:
                        break
                j += 1
            attr = text[i : j + 1]
            if attr.startswith("#[derive(") and re.search(r"\bDefault\b", attr):
                res.append("@default ")
            i = j + 1
            continue
        res.append(text[i])
        i += 1
    return "".join(res)


def rust_items(text: str) -> list[tuple[str, str | None]]:
    """Split a block's content into items: (header, body) where body is the `{...}` content or None for `;` items."""
    out, depth, start, i = [], 0, 0, 0
    header_end = None
    while i < len(text):
        c = text[i]
        if c in "([":
            depth += 1
        elif c in ")]":
            depth -= 1
        elif c == "{":
            if depth == 0:
                j, d = i, 0
                while True:
                    if text[j] == "{":
                        d += 1
                    elif text[j] == "}":
                        d -= 1
                        if d == 0:
                            break
                    j += 1
                header = text[start:i]
                out.append((rust_squash(header), text[i + 1:j]))
                i = j + 1
                # an item like `let x = Y { .. };` or a struct-literal const ends at `;`
                k = i
                while k < len(text) and text[k] in " \t\r\n":
                    k += 1
                if k < len(text) and text[k] == ";":
                    i = k + 1
                start = i
                continue
            depth += 1
        elif c == "}":
            depth -= 1
        elif c == ";" and depth == 0:
            out.append((rust_squash(text[start:i]), None))
            start = i + 1
        i += 1
    return [(h, b) for h, b in out if h]


def rust_squash(text: str) -> str:
    t = re.sub(r"\s+", " ", text).strip()
    t = re.sub(r"\(\s+", "(", t)
    t = re.sub(r"\s+\)", ")", t)
    t = re.sub(r"<\s+", "<", t)
    t = re.sub(r"\s+>", ">", t)
    t = re.sub(r",\s*([)>\]])", r"\1", t)
    return t


def rust_split(text: str, sep: str = ",") -> list[str]:
    """Split at top-level `sep`; `->` is an arrow, not a closing angle bracket."""
    out, depth, cur, i = [], 0, "", 0
    while i < len(text):
        ch = text[i]
        if text.startswith("->", i):
            cur += "->"
            i += 2
            continue
        if ch in "<([{":
            depth += 1
        elif ch in ">)]}":
            depth -= 1
        if ch == sep and depth == 0:
            out.append(cur.strip())
            cur = ""
        else:
            cur += ch
        i += 1
    if cur.strip():
        out.append(cur.strip())
    return out


def rust_close(text: str, i: int) -> int:
    """Index of the bracket closing the one at `i` (`->` is not a bracket)."""
    depth = 0
    while i < len(text):
        if text.startswith("->", i):
            i += 2
            continue
        if text[i] in "<([{":
            depth += 1
        elif text[i] in ">)]}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return len(text)


RUST_ITEM = re.compile(r"^pub (?:(async) )?(?:(?:const|unsafe|extern \S+) )*(fn|struct|enum|trait|type|const|static|use|mod) ")


def fn_line(header: str, owner: str) -> str:
    """`[async ]fn ish.[Owner::]name(params) -> R`, generic parameters replaced by `impl <bound>`."""
    m = re.match(r"^pub (async )?fn (?:r#)?(\w+)", header)
    is_async, name = m.group(1) or "", m.group(2)
    rest = header[m.end():]
    generics = {}
    if rest.startswith("<"):
        j = rust_close(rest, 0)
        for g in rust_split(rest[1:j]):
            gname, _, bound = g.partition(":")
            generics[gname.strip()] = bound.strip()
        rest = rest[j + 1:]
    j = rust_close(rest, 0)
    params, tail = rest[1:j], rest[j + 1:].strip()
    where = ""
    if " where " in f" {tail} ":
        tail, _, where = f" {tail} ".partition(" where ")
        tail, where = tail.strip(), where.strip()
    for clause in rust_split(where):
        gname, _, bound = clause.partition(":")
        if gname.strip() in generics:
            generics[gname.strip()] = (generics[gname.strip()] + " + " if generics[gname.strip()] else "") + bound.strip()
    ret = tail[2:].strip() if tail.startswith("->") else ""

    def subst(t: str) -> str:
        t = re.sub(r"\bSelf\b", owner, t) if owner else t
        for g, bound in generics.items():
            t = re.sub(rf"\b{g}\b", f"impl {bound}", t)
        return t

    ps = []
    for p in rust_split(params):
        if re.match(r"^&?(?:'\w+ )?(?:mut )?self$", p):
            ps.append(p)
            continue
        pname, _, ptype = p.partition(":")
        ps.append(f"{pname.strip()}: {subst(ptype.strip())}")
    out = f"{is_async}fn ish.{owner + '::' if owner else ''}{name}({', '.join(ps)})"
    return out + (f" -> {subst(ret)}" if ret else "")


def rust_api(src: Path = SOURCES["rust"][0]) -> list[str]:
    """One line per public declaration of the crate: the items `lib.rs` re-exports and their public members."""
    raw = (src / "lib.rs").read_text(encoding="utf-8")
    hidden = set(re.findall(r"#\[doc\(hidden\)\]\s*pub mod (\w+)", raw))  # not part of the public API (the conformance runner's typed calls)
    lib = rust_clean(raw)
    exports: list[tuple[str, set | None, str]] = []  # (module, exported names (None: all), namespace prefix of the names)
    for header, body in rust_items(lib):
        m = re.match(r"^pub use (\w+)::(\*|\w+)?$", header)
        if m:  # `pub use module::*`, `pub use module::Name`, `pub use module::{A, B}`
            names = None if m.group(2) == "*" else {n.strip() for n in (body if m.group(2) is None else m.group(2)).split(",")}
            exports.append((m.group(1), names, ""))
        pm = re.match(r"^pub mod (\w+)$", header)
        if pm and pm.group(1) not in hidden:  # `pub mod types;`: every public item of the module, under `ish.types.`
            exports.append((pm.group(1), None, pm.group(1) + "."))
    out: set[str] = set()
    pending_impls = []
    public_types: set[str] = set()
    for module, names, ns in exports:
        text = rust_clean((src / f"{module}.rs").read_text(encoding="utf-8"))
        for header, body in rust_items(text):
            has_default = header.startswith("@default ")
            if has_default:
                header = header[len("@default "):]
            if header.startswith("impl"):
                pending_impls.append((header, body, ns))
                continue
            m = RUST_ITEM.match(header)
            if not m:
                continue
            kind = m.group(2)
            if kind == "use":
                u = re.match(r"^pub use ([\w:]+?)(?:::(\w+))?(?: as (\w+))?$", header)
                path = u.group(1) + ("::" + u.group(2) if u.group(2) else "")
                name = u.group(3) or path.split("::")[-1]
                if names is None or name in names:
                    out.add(f"type ish.{ns}{name} = {path}")
                continue
            if kind == "fn":
                name = re.match(r"^pub (?:async )?fn (\w+)", header).group(1)
                if names is None or name in names:
                    out.add(fn_line(header, ns.rstrip(".")))
                continue
            nm = re.match(rf"^pub {kind} (\w+)", header)
            name = nm.group(1)
            if names is not None and name not in names:
                continue
            name = ns + name
            rest = header[nm.end():]
            if kind == "struct":
                public_types.add(name)
                if has_default:
                    out.add(f"impl ish.{name}: Default")
                if rest.startswith("("):
                    fields = [f[len("pub "):] for f in rust_split(rest[1:rust_close(rest, 0)]) if f.startswith("pub ")]
                    out.add(f"struct ish.{name}({', '.join(fields)})")
                else:
                    out.add(f"struct ish.{name}")
                for f in rust_split(rust_squash(body or "")):
                    fm = re.match(r"^pub (?:r#)?(\w+): (.*)$", f)
                    if fm:
                        out.add(f"field ish.{name}.{fm.group(1)}: {fm.group(2)}")
            elif kind == "enum":
                public_types.add(name)
                out.add(f"enum ish.{name}")
                for v in rust_split(rust_squash(body or "")):
                    out.add(f"variant ish.{name}::{v}")
            elif kind == "trait":
                public_types.add(name)
                out.add(f"trait ish.{name}")
                for h, _ in rust_items(body or ""):
                    if re.match(r"^(?:async )?fn ", h):
                        out.add(fn_line("pub " + h, name))
            elif kind == "type":
                out.add(f"type ish.{name}{rest}")
            elif kind in ("const", "static"):
                out.add(f"const ish.{name}{rest.split(' = ')[0]}")
    for header, body, ns in pending_impls:
        im = re.match(r"^impl (\w+)$", header)
        if im:
            im = re.match(r"^impl (.+)$", f"impl {ns}{im.group(1)}")  # inherent impls only; trait impls are the trait's API
        tm = re.match(r"^impl ([\w:]+) for (\w+)$", header)
        if tm:
            tm = re.match(r"^impl (.+) for (.+)$", f"impl {tm.group(1)} for {ns}{tm.group(2)}")
        if tm and tm.group(2) in public_types and tm.group(1) == "Default":
            out.add(f"impl ish.{tm.group(2)}: Default")
            continue
        if tm and tm.group(2) in public_types and tm.group(1) in ("Iterator", "futures::Stream"):
            for h, _ in rust_items(body):
                if h.startswith("type Item = "):
                    out.add(f"impl ish.{tm.group(2)}: {tm.group(1).split('::')[-1]}<Item = {h[len('type Item = '):]}>")
            continue
        if not im or im.group(1) not in public_types:
            continue
        owner = im.group(1)
        for h, _ in rust_items(body):
            m = RUST_ITEM.match(h)
            if not m:
                continue
            if m.group(2) == "fn":
                out.add(fn_line(h, owner))
            elif m.group(2) == "const":
                cm = re.match(r"^pub const (\w+): (.*?) = ", h)
                out.add(f"const ish.{owner}::{cm.group(1)}: {cm.group(2)}")
    # A handler type (`enum X { Blocking(Arc<dyn Fn..>), Async(Arc<dyn Fn..>) }`) of a module the crate does not export is still named by public
    # declarations (a request's `Option<ModelHandler>`): the lock says what the name stands for, a callback, as `callback ish.X = <the blocking function>`.
    exported = {module for module, _, _ in exports}
    for path in sorted(src.glob("*.rs")):
        if path.stem in exported or path.stem == "lib":
            continue
        for header, body in rust_items(rust_clean(path.read_text(encoding="utf-8"))):
            em = re.match(r"^pub enum (\w+)$", header)
            if not em or not any(re.search(rf"\b{em.group(1)}\b", line) for line in out):
                continue
            variants = {}
            for v in rust_split(rust_squash(body or "")):
                vm = re.match(r"^(\w+)\((Arc<dyn Fn\(.*)\)$", v)
                if vm:
                    variants[vm.group(1)] = vm.group(2)
            if set(variants) == {"Blocking", "Async"} and len(rust_split(rust_squash(body or ""))) == 2:
                out.add(f"callback ish.{em.group(1)} = {variants['Blocking']}")
    return sorted(out)



def extract(lang: str) -> list[str]:
    if lang == "typescript":
        return typescript_api()
    if lang == "rust":
        return rust_api()
    decls: set[str] = set()
    for base in SOURCES[lang]:
        if not base.is_dir():
            continue
        for path in sorted(base.rglob(EXT[lang])):
            if any(part in ("bin", "obj", "tests", "conformance") for part in path.relative_to(ROOT).parts) or (lang == "java" and "internal" in path.relative_to(base).parts):
                continue
            if path.name.endswith("_test.go"):  # a Go test file is not part of the package's API
                continue
            if lang == "python":
                if "__pycache__" not in path.parts:
                    decls.update(python_api(path))
                continue
            decls.update(go_api(path) if lang == "go" else brace_api(path, lang))
    return sorted(decls)


def classify(locked: list[str], current: list[str]) -> tuple[list[str], list[str], str]:
    """(removed, added, verdict): a removed or changed declaration is BREAKING, a new one ADDITIVE."""
    removed = sorted(set(locked) - set(current))
    added = sorted(set(current) - set(locked))
    verdict = "BREAKING (major)" if removed else ("ADDITIVE (minor)" if added else "unchanged")
    return removed, added, verdict


def main(argv: list[str]) -> int:
    update = "--update" in argv
    langs = [argv[argv.index("--lang") + 1]] if "--lang" in argv else list(SOURCES)
    LOCK_DIR.mkdir(exist_ok=True)
    failed = False
    for lang in langs:
        current = extract(lang)
        if not current:
            raise ValueError(f"{lang}: no public declarations extracted")
        lock = LOCK_DIR / f"{lang}.txt"
        locked = lock.read_text(encoding="utf-8").splitlines() if lock.is_file() else []
        removed, added, verdict = classify(locked, current)
        print(f"{lang}: {len(current)} public declarations; {len(added)} added, {len(removed)} removed or changed: {verdict}")
        for line in removed[:20]:
            print(f"  - {line}")
        for line in added[:20]:
            print(f"  + {line}")
        if len(removed) > 20 or len(added) > 20:
            print("  ...")
        if update:
            lock.write_text("\n".join(current) + "\n", encoding="utf-8")
        elif removed or added:
            failed = True
    if failed:
        print("API lock differs: review the classification above, then run api_lock.py --update and bump the version",
              file=sys.stderr)
        return 1
    print("API lock " + ("updated" if update else "matches"))
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
