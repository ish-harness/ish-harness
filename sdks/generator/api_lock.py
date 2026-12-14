#!/usr/bin/env python3
"""Public API lock for the generated Go, C#, Java, Python and TypeScript SDKs.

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

Usage: api_lock.py [--update] [--lang go|csharp|java|python|typescript]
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
    "csharp": [ROOT / "sdks/csharp/ish", ROOT / "sdks/csharp/kernel"],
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
// `export * from "./module.js"` re-exports that module's declarations: they are index declarations too.
const statements = (file) => {
  const source = ts.createSourceFile(file, emitted.get(file), ts.ScriptTarget.Latest, true);
  return source.statements.flatMap((statement) => {
    if (ts.isExportDeclaration(statement) && !statement.exportClause && statement.moduleSpecifier && !statement.isTypeOnly) {
      const target = file.slice(0, file.lastIndexOf("/") + 1) + statement.moduleSpecifier.text.replace(/^\.\//, "").replace(/\.js$/, ".d.ts");
      if (emitted.has(target)) return statements(target);
    }
    // `export { A, type B } from "./module.js"` re-exports the named declarations of that module.
    if (ts.isExportDeclaration(statement) && statement.exportClause && ts.isNamedExports(statement.exportClause) && statement.moduleSpecifier) {
      const target = file.slice(0, file.lastIndexOf("/") + 1) + statement.moduleSpecifier.text.replace(/^\.\//, "").replace(/\.js$/, ".d.ts");
      const names = new Set(statement.exportClause.elements.filter((e) => !e.propertyName).map((e) => e.name.text));
      if (emitted.has(target)) return statements(target).filter(([, s]) => s.name && names.has(s.name.text));
    }
    return [[source, statement]];
  });
};
for (const [source, statement] of statements(index)) {
  if (!statement.modifiers?.some((m) => m.kind === ts.SyntaxKind.ExportKeyword)) continue;
  if (ts.isClassDeclaration(statement) || ts.isInterfaceDeclaration(statement)) {
    const text = statement.getText(source);
    rows.push([null, text.slice(0, statement.members.pos - statement.getStart(source) - 1).trim()]);  // the header, up to the body's brace
    for (const member of statement.members) if (!hidden(member)) rows.push([statement.name.text, member.getText(source)]);
  } else if (ts.isModuleDeclaration(statement) && statement.body && ts.isModuleBlock(statement.body)) {
    // `export namespace T { function f(...) }` merged with the type T: its functions are static members of T.
    for (const inner of statement.body.statements) {
      if (!ts.isFunctionDeclaration(inner) || !inner.name) continue;
      const text = inner.getText(source);
      rows.push([statement.name.text, "static " + text.slice(text.indexOf(inner.name.text)).replace(/;$/, "")]);
    }
  } else if (enumObject(source, statement)) {
    // `export const E = {...} as const` beside `export type E = ...` (a string enum, spelled as the Op table): its
    // values are members of the type E.
    const declaration = statement.declarationList.declarations[0];
    for (const member of declaration.type.members) rows.push([declaration.name.text, member.getText(source)]);
  } else {
    rows.push([null, statement.getText(source)]);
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
    return sorted({squash(f"index: {owner + '.' if owner else ''}{text.rstrip(';')}") for owner, text in json.loads(out.stdout)})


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
    out: list[str] = []

    def public(name: str) -> bool:
        return not name.startswith("_") or (name.startswith("__") and name.endswith("__"))

    def deco(node) -> str:
        return "".join(f"@{ast.unparse(d)} " for d in node.decorator_list)

    def func(node, owner: str) -> str:
        head = "async def" if isinstance(node, ast.AsyncFunctionDef) else "def"
        returns = f" -> {ast.unparse(node.returns)}" if node.returns else ""
        return f"{mod}: {deco(node)}{head} {owner}{node.name}({ast.unparse(node.args)}){returns}"

    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(node.name):
            out.append(func(node, ""))
        elif isinstance(node, ast.ClassDef) and public(node.name):
            bases = ", ".join(ast.unparse(b) for b in [*node.bases, *node.keywords])
            out.append(f"{mod}: {deco(node)}class {node.name}({bases})")
            for member in node.body:
                if isinstance(member, (ast.FunctionDef, ast.AsyncFunctionDef)) and public(member.name):
                    out.append(func(member, f"{node.name}."))
                elif isinstance(member, ast.AnnAssign) and isinstance(member.target, ast.Name) and public(member.target.id):
                    value = f" = {ast.unparse(member.value)}" if member.value is not None else ""
                    out.append(f"{mod}: field {node.name}.{member.target.id}: {ast.unparse(member.annotation)}{value}")
                elif isinstance(member, ast.Assign):
                    for target in member.targets:
                        for name in ast.walk(target):
                            if isinstance(name, ast.Name) and public(name.id):
                                out.append(f"{mod}: attribute {node.name}.{name.id}")
        elif isinstance(node, (ast.Assign, ast.AnnAssign)):
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            value = node.value
            for target in targets:
                for name in ast.walk(target):
                    if isinstance(name, ast.Name) and public(name.id) and name.id != "__all__":
                        alias = f" = {ast.unparse(value)}" if isinstance(value, (ast.Name, ast.Attribute, ast.Subscript)) else ""
                        out.append(f"{mod}: name {name.id}{alias}")
            if any(isinstance(x, ast.Name) and x.id == "__all__" for x in targets) and isinstance(value, (ast.List, ast.Tuple)):
                out.extend(f"{mod}: __all__ {ast.literal_eval(e)}" for e in value.elts)
        elif package and isinstance(node, ast.ImportFrom):
            for alias in node.names:
                name = alias.asname or alias.name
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
    additive. The canonical constructor is not locked: callers build records through their generated Builder, which
    keeps working when a component is added. Removing or retyping a component is still breaking."""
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
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"//[^\n]*", "", text)
    out: list[str] = []
    ns = path.stem
    pending, pending_where = "", ns
    stack: list[tuple[str, str, bool, bool]] = []  # (kind, name, public, constants still open)
    declared = None  # a type declaration waiting for its opening brace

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
        if re.match(r"^(@\S+\s+)*(public|protected)\b", line) and not hidden:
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
    decl = re.sub(r"@\w+(\([^)]*\))?\s*", "", decl)          # Java annotations
    decl = re.sub(r"\[[A-Za-z][^\]]*\]\s*", "", decl) if lang == "csharp" else decl  # C# attributes
    decl = re.sub(r"\basync\s+", "", decl) if lang == "csharp" else decl            # `async` is an implementation detail
    decl = re.split(r"\s*(=>|\{(?!\s*get|\s*init|\s*set))", decl)[0]               # drop bodies, keep { get; init; }
    # a default value is not API, but having one is: the parameter is optional
    decl = re.sub(r"\s*=\s*[^,;(){}]+(?=[,)])", " = default", decl) if lang == "csharp" else re.sub(r"\s*=\s*[^,;(){}]+(?=[,)])", "", decl)
    if re.search(r"\b(const|static final|static readonly)\b", decl) and "(" not in decl.split("=")[0]:
        decl = decl.split("=")[0]                                            # a constant's value is not its API
    decl = decl.rstrip(";").strip()
    return squash(f"{file_stem}: {decl}")


RUST_INVENTORY = ROOT / "sdks/conformance/rust-public-api-surface.json"
# The Rust SDK is the crate `ish-harness`, which re-exports `ish_core` (`pub use ish_core::*`): its public surface is the
# public surface of ish_core, from the rustdoc-JSON inventory (sdks/conformance/rust_public_api_inventory.py).
RUST_SDK_CRATES = ("ish_core", "ish_harness")


def rust_type(t) -> str:
    """Render a rustdoc-JSON type."""
    if t is None:
        return "()"
    if isinstance(t, str):
        return t
    (kind, v), = t.items()
    if kind == "primitive" or kind == "generic":
        return v
    if kind == "resolved_path":
        args = v.get("args")
        inner = ""
        if args and "angle_bracketed" in args:
            inner = "<" + ", ".join(rust_type(a["type"]) for a in args["angle_bracketed"]["args"] if "type" in a) + ">"
        return v["path"] + inner
    if kind == "borrowed_ref":
        return "&" + ("mut " if v["is_mutable"] else "") + rust_type(v["type"])
    if kind == "tuple":
        return "(" + ", ".join(rust_type(x) for x in v) + ")"
    if kind == "slice":
        return "[" + rust_type(v) + "]"
    if kind == "array":
        return "[" + rust_type(v["type"]) + "; " + str(v.get("len")) + "]"
    if kind == "raw_pointer":
        return "*" + ("mut " if v["is_mutable"] else "const ") + rust_type(v["type"])
    return kind


def rust_api() -> list[str]:
    import json as _json
    doc = _json.loads(RUST_INVENTORY.read_text(encoding="utf-8"))
    out = set()
    for item in doc["items"]:
        if item["crate"] not in RUST_SDK_CRATES:
            continue
        kind, name, sig = item["kind"], item["name"], item["signature"]
        if kind == "function":
            ins = ", ".join(f"{n}: {rust_type(t)}" for n, t in sig["sig"]["inputs"])
            ret = sig["sig"]["output"]
            out.add(f"{'async ' if sig['header']['is_async'] else ''}fn ish.{name}({ins})" + (f" -> {rust_type(ret)}" if ret else ""))
        elif kind in ("struct", "enum", "trait"):
            out.add(f"{kind} ish.{name}")
        elif kind == "type_alias":
            out.add(f"type ish.{name}")
        elif kind == "constant":
            out.add(f"const ish.{name}")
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
            if any(part in ("bin", "obj", "tests", "conformance") for part in path.relative_to(ROOT).parts):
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
