#!/usr/bin/env python3
"""Fail when a public name is marked deprecated or is exported under a second name: one name per thing, in Rust and all six SDKs.

The repository keeps no backward compatibility, so an old spelling is removed, never kept beside the new one. The gate reads
every crate under crates/ (the generated crate `ish-harness` included), the generated C header and the generated sources of
the Python, TypeScript, Go, C# and Java SDKs. Python is read with `ast`, everything else with tree-sitter, so a string or an
ordinary comment is never a finding. There is no allowlist: a finding is fixed by removing the name.

Rule 1, deprecated, in the public sources. The marker itself is the finding, whatever it stands on (function bodies are read only in Python):
  Rust         #[deprecated], also inside #[cfg_attr(..)], nested ones too; #[allow(deprecated)] marks nothing
  C#           [Obsolete] / [ObsoleteAttribute], qualified or not
  Java         @Deprecated, and the block tag `deprecated` of a /** */ comment
  TypeScript   the block tag `deprecated` of a /** */ comment
  Go           a doc comment (it touches a declaration) with a paragraph that starts with "Deprecated:"
  Python       any use of the two deprecation warning classes, `deprecated` of `warnings` or `typing_extensions`,
               and the docstring directive `.. deprecated::`
  C header     the attribute `deprecated`, and the `deprecated` tag (with @ or \\) in a /** */ or /// comment

Rule 2, second name. An export that gives something another name than the one it already has:
  Rust         `pub use a::X as Y` (functions, types, modules and crates alike) and `pub extern crate x as y`;
               `pub type Y = X` where X is a type of this workspace, by a glob import too; `pub mod y { pub use a::x::*; }`, a module that holds
               only re-exports, exactly one of them a glob, of a module that is not called y
  TypeScript   `export { A as B }` with or without `from`, also when an import did the renaming; `export type B = A`,
               `export const B = A` and `export import B = A`, where A is declared here or imported from this package
  Go           `type B = A` and `var B = A`, B exported, A a name of this module
  Python       in a public module (no component starts with `_`): `B = A`, `B: TypeAlias = A` and `type B = A`, where A is
               defined here or imported from this package; `b = a` in a class body, a method's second name; `import X as Y`
               and `from m import X as Y` when `__all__` lists Y (without `__all__`: when Y is public in an `__init__.py`)
  C#           `global using B = A`. It ends at the assembly, but it is the one alias that every file of the SDK sees
  C header     `typedef A B` of a named type and `#define B A` of one name
  Java         nothing: the language has no alias to export

Not a second name: a re-export under the same name; an alias of a union, tuple, function, literal or parameterised type (but
`Y<T> = X<T>` with the very same parameters only renames X); a name for a type of the language or of another package
(`pub type StepId = String`); a constant whose value is another constant (`DEFAULT_MODE = Mode.FAST`, Rust and Go `const`);
#[doc(alias)], which exports nothing; `pub(crate)` and `use .. as _`; a namespace export (`export * as types from ..`).
"Public" is read off the declaration (`pub`, `export`, a capital, no underscore); whether an outer module hides it is not
resolved, so a rename of an item of a private module is a finding too: the item takes its public name where it is declared.
Not found: a wrapper that only forwards, an empty subclass, names made by a macro, and a file `y.rs` that only re-exports `x`.

Tests, benches, examples, build outputs and the conformance programs are not read by these two rules. A language without source files is
an error, and so is a file that does not parse: a scan that reads nothing proves nothing.

Rule 3, a marker as text, anywhere. Every source, schema and manifest under crates/ and sdks/ (tests, benches, examples, the conformance
programs, the generator and the generated SDKs included; build outputs not) is searched for what the language's tools read as a marker:
`MARKERS`. The generator writes all six languages, so in it the markers of each count. A comment or a string that spells a marker is one,
so a test or a check builds such a text from pieces; there is no file that is left out. The word in prose is none.

Usage: check_no_deprecated_names.py [--root DIR]      all three rules on the repository; exit 2 when an SDK is not generated
       check_no_deprecated_names.py FOLDER ...         rule 3 alone on these folders; exit 2 when one is missing
(needs sdks/python's dev extra for tree-sitter)
"""

from __future__ import annotations

import argparse
import ast
import os
import re
import sys
from collections.abc import Iterator
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent

try:
    import tree_sitter_language_pack  # noqa: F401
except ImportError:  # pragma: no cover - environment bootstrap
    if __name__ == "__main__":
        import subprocess
        raise SystemExit(subprocess.call(["uv", "run", "--directory", str(ROOT / "sdks/python"), "--extra", "dev",
                                          "python", str(Path(__file__).resolve()), *sys.argv[1:]]))
    raise RuntimeError("tree-sitter-language-pack is required; run with sdks/python extra 'dev'")

sys.path.insert(0, str(HERE))
import check_wrapper_only as wrapper  # noqa: E402

text_of = wrapper.text_of
SDK_LANGUAGES = ("python", "typescript", "go", "csharp", "java")
HEADERS = "sdks/c/include"
NOT_PUBLIC_RUST = frozenset({"tests", "benches", "examples", "target"})
TEST_ONLY = re.compile(r"^#\[\s*cfg\s*\(\s*(?:all\s*\(\s*)?test\b")
RUST_TYPES = frozenset({"struct_item", "enum_item", "union_item", "trait_item", "type_item"})
GO_PREDECLARED = frozenset("any bool byte comparable complex64 complex128 error float32 float64 int int8 int16 int32 int64 rune string "
                           "uint uint8 uint16 uint32 uint64 uintptr true false nil iota".split())
BLOCK_TAG = re.compile(r"^(?:\s*/\*\*|\s*\*)?\s*@" r"deprecated\b", re.M)
C_TAG = re.compile(r"^(?:\s*/\*\*|\s*///|\s*\*)?\s*[@\\]deprecated\b", re.M)


def line_of(node) -> int:
    return node.start_point.row + 1


def last_name(path: str) -> str:
    """`a::b::X`, `a.b.X` -> `X`."""
    return re.split(r"::|\.", path)[-1].strip()


def declarations(sdk: str, root):
    """Every node outside the bodies of callables: what stands in a body is not public."""
    stack = [root]
    while stack:
        node = stack.pop()
        yield node
        body = node.child_by_field_name("body") if node.type in wrapper.CALLABLES.get(sdk, ()) else None
        stack.extend(child for child in reversed(node.children) if child != body)


def deprecated(line: int, marker: str) -> tuple[int, str]:
    return line, f"deprecated: {marker}"


def second(line: int, new: str, old: str, how: str) -> tuple[int, str]:
    return line, f"second name: `{new}` is `{old}` under another name ({how})"


def only_renames(node, args_field: str = "type_arguments", name_field: str = "type") -> str | None:
    """The type an alias declaration merely renames: `Y = X`, or `Y<T> = X<T>` with exactly the parameters of Y."""
    value = node.child_by_field_name("type") or node.child_by_field_name("value")
    if value is None:
        return None
    if value.type != "generic_type":
        return text_of(value) if value.type in {"type_identifier", "scoped_type_identifier", "nested_type_identifier", "qualified_type"} else None
    parameters = node.child_by_field_name("type_parameters")
    arguments = value.child_by_field_name(args_field)
    if parameters is None or arguments is None:
        return None
    declared = []
    for parameter in parameters.named_children:
        name = parameter.child_by_field_name("name") or parameter
        declared.append(text_of(name))
    if declared != [text_of(argument) for argument in arguments.named_children]:
        return None
    return text_of(value.child_by_field_name(name_field))


# ---- Rust ------------------------------------------------------------------------------------------------------------


def rust_public(node) -> bool:
    return any(child.type == "visibility_modifier" and text_of(child) == "pub" for child in node.children)


def rust_children(node):
    """(child, attribute texts) of `node`; the grammar puts the attributes of an item in a node of its own inside it or, in some places, before it."""
    before = []
    for child in node.children:
        if child.type == "attribute_item":
            before.append(text_of(child))
        elif child.type not in {"line_comment", "block_comment"}:
            inside = [c for holder in child.children if holder.type == "attributes" for c in holder.children]
            yield child, before + [text_of(c) for c in inside if c.type == "attribute_item"]
            before = []


def rust_items(root):
    """Every item outside function bodies and `#[cfg(test)]` items, macro calls unread."""
    stack = [root]
    while stack:
        node = stack.pop()
        yield node
        body = node.child_by_field_name("body") if node.type == "function_item" else None
        attributes = [child for child in node.children if child.type == "attribute_item"]
        stack.extend(child for child, texts in rust_children(node)
                     if child != body and child.type not in {"token_tree", "macro_definition"} and not any(map(TEST_ONLY.match, texts)))
        stack.extend(attributes)


def use_leaves(node, prefix: str = ""):
    """(node, full path, alias) of every name a use tree brings in; a glob has the path of its module and the alias `*`."""
    kind = node.type
    if kind == "use_list":
        for child in node.named_children:
            yield from use_leaves(child, prefix)
    elif kind == "scoped_use_list":
        path = node.child_by_field_name("path")
        inner = prefix + text_of(path) + "::" if path is not None else prefix
        yield from use_leaves(node.child_by_field_name("list"), inner)
    elif kind == "use_as_clause":
        yield node, prefix + text_of(node.child_by_field_name("path")), text_of(node.child_by_field_name("alias"))
    elif kind == "use_wildcard":
        module = next(iter(node.named_children), None)
        yield node, (prefix + text_of(module) if module is not None else prefix.removesuffix("::")), "*"
    elif kind in {"identifier", "scoped_identifier", "self", "crate", "super"}:
        yield node, prefix + text_of(node), None


def use_source(path: str) -> str:
    """The path a use leaf names: `a::b::self` is the module `a::b`."""
    return path.removesuffix("::self")


def module_renamed(module) -> tuple[object, str] | None:
    """The glob that makes an inline module a second name: it holds re-exports only, and exactly one glob, of a module called otherwise."""
    body = module.child_by_field_name("body")
    items = [n for n in body.named_children if n.type not in {"line_comment", "block_comment", "attribute_item", "inner_attribute_item"}] if body is not None else []
    if not items or not all(n.type == "use_declaration" and rust_public(n) for n in items):
        return None
    globs = [(node, path) for n in items for node, path, alias in use_leaves(n.child_by_field_name("argument")) if alias == "*"]
    if len(globs) != 1 or last_name(globs[0][1]) == text_of(module.child_by_field_name("name")):
        return None
    return globs[0]


def rust_type_is_ours(path: str, local: set[str], imports: dict[str, str], ours: dict[str, set[str]]) -> bool:
    """Whether the type at `path` belongs to this workspace, following the file's own imports one step."""
    head, *rest = path.removeprefix("::").split("::")
    if head in imports:
        path = "::".join([imports[head], *rest])
        head = path.removeprefix("::").split("::")[0]
    elif not rest:
        return head in local  # else a glob import (`globbed_type`) or the prelude: `String`
    return head in {"crate", "self", "super"} or head in ours["crates"] or head in local


def applied_by_cfg_attr(word, attribute) -> bool:
    """Whether `word` stands in the arguments of the attribute's `cfg_attr`, or of a `cfg_attr` nested in it at any depth."""
    tree = word.parent
    while tree.type == "token_tree" and tree.parent != attribute:
        if tree.prev_sibling is None or text_of(tree.prev_sibling) != "cfg_attr":
            return False
        tree = tree.parent
    return tree.type == "token_tree"


def crate_types(root) -> set[str]:
    """The names of the types a file declares, in inline modules too: what a glob import of its crate can bring in."""
    return {text_of(node.child_by_field_name("name")) for node in rust_items(root) if node.type in RUST_TYPES}


def globbed_type(name: str, globs: list[str], crate: str, ours: dict) -> bool:
    """Whether a glob import of the file (`use crate::types::*`) brings in the type `name` of a crate of this workspace."""
    crates = {crate if glob.split("::")[0] in {"crate", "self", "super"} else glob.split("::")[0] for glob in globs}
    return any(name in ours["types"].get(c, ()) for c in crates)


def rust_findings(root, ours: dict, crate: str) -> list[tuple[int, str]]:
    found, local, imports, aliases, globs = [], set(), {}, [], []
    for node in rust_items(root):
        if node.type in {"attribute_item", "inner_attribute_item"}:
            attribute = next((c for c in node.named_children if c.type == "attribute"), None)
            words = [c for c in wrapper.walk(attribute) if c.type == "identifier"] if attribute is not None else []
            names = [text_of(c) for c in words]
            if names[:1] == ["deprecated"] or (names[:1] == ["cfg_attr"] and any(
                    text_of(c) == "deprecated" and applied_by_cfg_attr(c, attribute) for c in words[1:])):
                found.append(deprecated(line_of(node), "#[deprecated]"))
        elif node.type == "use_declaration":
            for leaf, path, alias in use_leaves(node.child_by_field_name("argument")):
                source = use_source(path)
                if alias == "*":
                    globs.append(source.removeprefix("::"))
                    continue
                imports[alias or last_name(source)] = source
                if rust_public(node) and alias not in {None, "_", last_name(source)}:
                    found.append(second(line_of(leaf), alias, source, "pub use .. as"))
        elif node.type == "extern_crate_declaration" and rust_public(node):
            alias = node.child_by_field_name("alias")
            name = text_of(node.child_by_field_name("name"))
            if alias is not None and text_of(alias) not in {"_", name}:
                found.append(second(line_of(node), text_of(alias), name, "pub extern crate .. as"))
        elif node.type == "mod_item":
            local.add(text_of(node.child_by_field_name("name")))
            glob = module_renamed(node) if rust_public(node) else None
            if glob is not None:
                found.append(second(line_of(node), text_of(node.child_by_field_name("name")), glob[1], "pub mod that only re-exports it"))
        elif node.type in RUST_TYPES:
            local.add(text_of(node.child_by_field_name("name")))
            if node.type == "type_item" and rust_public(node):
                aliases.append(node)
    for node in aliases:
        name, target = text_of(node.child_by_field_name("name")), only_renames(node)
        if target and last_name(target) != name and (rust_type_is_ours(target, local, imports, ours) or (
                "::" not in target and target not in imports and globbed_type(target, globs, crate, ours))):
            found.append(second(line_of(node), name, target, "pub type"))
    return found


def rust_test_modules(path: Path, root) -> set[Path]:
    """The files that `#[cfg(test)] mod x;` of `path` brings in."""
    base = path.parent if path.name in {"lib.rs", "main.rs", "mod.rs"} else path.with_suffix("")
    out = set()
    for node, attributes in rust_children(root):
        if node.type == "mod_item" and node.child_by_field_name("body") is None and any(map(TEST_ONLY.match, attributes)):
            name = text_of(node.child_by_field_name("name"))
            named = next((m.group(1) for a in attributes if (m := re.match(r'#\[\s*path\s*=\s*"([^"]+)"', a))), None)
            out |= {(path.parent / named).resolve()} if named else {base / f"{name}.rs", base / name / "mod.rs"}
    return out


# ---- TypeScript ------------------------------------------------------------------------------------------------------


def typescript_findings(root) -> list[tuple[int, str]]:
    found, own, renamed = [], set(), {}
    for statement in root.children:
        if statement.type == "import_statement":
            source = statement.child_by_field_name("source")
            relative = source is not None and text_of(source).strip("\"'`").startswith(".")
            for node in wrapper.walk(statement):
                if node.type == "import_specifier":
                    name, alias = node.child_by_field_name("name"), node.child_by_field_name("alias")
                    if alias is not None:
                        renamed[text_of(alias)] = text_of(name)
                    if relative:
                        own.add(text_of(alias or name))
                elif node.type in {"import_clause", "namespace_import"} and relative:
                    own |= {text_of(c) for c in node.children if c.type == "identifier"}
        declaration = statement.child_by_field_name("declaration") if statement.type == "export_statement" else statement
        for node in [declaration, *declaration.named_children] if declaration is not None else ():
            name = node.child_by_field_name("name")
            if name is not None:
                own.add(text_of(name))
    for node in declarations("typescript", root):
        if node.type == "comment" and text_of(node).startswith("/**"):
            tag = BLOCK_TAG.search(text_of(node))
            if tag:
                found.append(deprecated(line_of(node) + text_of(node)[:tag.end()].count("\n"), "@" "deprecated"))
        elif node.type == "export_statement":
            found += typescript_export(node, own, renamed)
    return found


def typescript_export(node, own: set[str], renamed: dict[str, str]):
    has_source = node.child_by_field_name("source") is not None
    for specifier in (n for clause in node.children if clause.type == "export_clause" for n in clause.named_children if n.type == "export_specifier"):
        name = text_of(specifier.child_by_field_name("name"))
        alias = specifier.child_by_field_name("alias")
        shown = text_of(alias) if alias is not None else name
        original = name if has_source else renamed.get(name, name)
        if original not in {"default", shown}:  # a default export has no name of its own
            yield second(line_of(specifier), shown, original, "export .. as")
    declaration = node.child_by_field_name("declaration")
    if declaration is None:
        return
    if declaration.type == "type_alias_declaration":
        name, target = text_of(declaration.child_by_field_name("name")), only_renames(declaration, name_field="name")
        if target and last_name(target) != name and target.split(".")[0] in own:
            yield second(line_of(declaration), name, renamed.get(target, target), "export type")
    elif declaration.type in {"lexical_declaration", "variable_declaration"}:
        for item in (n for n in declaration.named_children if n.type == "variable_declarator"):
            name, value = text_of(item.child_by_field_name("name")), item.child_by_field_name("value")
            while value is not None and value.type in {"as_expression", "satisfies_expression", "parenthesized_expression"}:
                value = value.named_children[0]
            if value is not None and value.type == "identifier" and text_of(value) != name and text_of(value) in own:
                yield second(line_of(item), name, renamed.get(text_of(value), text_of(value)), "export const")
    elif declaration.type == "import_alias":
        name, target = (text_of(n) for n in declaration.named_children[:2])
        if last_name(target) != name:
            yield second(line_of(declaration), name, target, "export import")


# ---- Go --------------------------------------------------------------------------------------------------------------


def go_findings(root, module: str) -> list[tuple[int, str]]:
    found, ours = [], set()
    for node in declarations("go", root):
        if node.type == "import_spec":
            path = text_of(node.child_by_field_name("path")).strip('"`')
            name = node.child_by_field_name("name")
            if path == module or path.startswith(module + "/"):
                ours.add(text_of(name) if name is not None else path.rsplit("/", 1)[-1])
        elif node.type == "type_alias":
            name, target = text_of(node.child_by_field_name("name")), only_renames(node)
            if target:
                found += go_alias(node, name, target, ours, "type alias")
        elif node.type == "var_spec":
            names = node.children_by_field_name("name")
            values = node.child_by_field_name("value")
            for name, value in zip(names, values.named_children if values is not None else ()):
                if value.type in {"identifier", "selector_expression"}:
                    found += go_alias(node, text_of(name), text_of(value), ours, "var")
    return found + list(go_deprecated(root))


def go_alias(node, name: str, target: str, ours: set[str], how: str):
    package = target.rsplit(".", 1)[0] if "." in target else None
    if name[:1].isupper() and last_name(target) != name and (package in ours if package else target not in GO_PREDECLARED):
        yield second(line_of(node), name, target, how)


def go_deprecated(root):
    """A paragraph that starts with "Deprecated:" in a comment group that touches a declaration."""
    for parent in declarations("go", root):
        children = parent.children
        index = 0
        while index < len(children):
            if children[index].type != "comment":
                index += 1
                continue
            before = children[index - 1] if index else None
            group = [children[index]]
            while index + 1 < len(children) and children[index + 1].type == "comment" and children[index + 1].start_point.row == group[-1].end_point.row + 1:
                index += 1
                group.append(children[index])
            index += 1
            after = children[index] if index < len(children) else None
            follows = after is not None and after.is_named and after.start_point.row == group[-1].end_point.row + 1
            trails = before is not None and before.is_named and before.end_point.row == group[0].start_point.row
            if not (follows or trails):
                continue
            blank = True
            for number, line in enumerate("\n".join(text_of(c) for c in group).split("\n"), line_of(group[0])):
                line = re.sub(r"^\s*(?://|/\*)?|\*/\s*$", "", line).strip()
                if blank and line.startswith("Deprecated:"):
                    yield deprecated(number, '"Deprecated:" paragraph')
                blank = not line


# ---- C#, Java and the C header ---------------------------------------------------------------------------------------


def csharp_findings(root) -> list[tuple[int, str]]:
    found = []
    for node in declarations("csharp", root):
        if node.type == "attribute" and last_name(text_of(node.child_by_field_name("name"))) in {"Obsolete", "ObsoleteAttribute"}:
            found.append(deprecated(line_of(node), "[Obsolete]"))
        elif node.type == "using_directive" and node.children[0].type == "global":
            alias = node.child_by_field_name("name")
            target = node.named_children[-1]
            if alias is not None and target.type in {"identifier", "qualified_name", "alias_qualified_name"}:
                if not any(n.type == "type_argument_list" for n in wrapper.walk(target)) and last_name(text_of(target)) != text_of(alias):
                    found.append(second(line_of(node), text_of(alias), text_of(target), "global using"))
    return found


def java_findings(root) -> list[tuple[int, str]]:
    found = []
    for node in declarations("java", root):
        if node.type in {"marker_annotation", "annotation"} and last_name(text_of(node.child_by_field_name("name"))) == "Deprecated":
            found.append(deprecated(line_of(node), "@Deprecated"))
        elif node.type == "block_comment" and text_of(node).startswith("/**"):
            tag = BLOCK_TAG.search(text_of(node))
            if tag:
                found.append(deprecated(line_of(node) + text_of(node)[:tag.end()].count("\n"), "@" "deprecated"))
    return found


def c_findings(root) -> list[tuple[int, str]]:
    found = []
    for node in wrapper.walk(root):
        if node.type == "identifier" and text_of(node) in {"deprecated", "__deprecated__"}:
            found.append(deprecated(line_of(node), "the attribute deprecated"))
        elif node.type == "comment" and text_of(node).startswith(("/**", "///")):
            tag = C_TAG.search(text_of(node))
            if tag:
                found.append(deprecated(line_of(node) + text_of(node)[:tag.end()].count("\n"), "@" "deprecated"))
        elif node.type == "type_definition":
            old = node.child_by_field_name("type")
            for new in node.children_by_field_name("declarator"):
                if old.type == new.type == "type_identifier" and text_of(old) != text_of(new):
                    found.append(second(line_of(node), text_of(new), text_of(old), "typedef"))
        elif node.type == "preproc_def":
            name, value = text_of(node.child_by_field_name("name")), node.child_by_field_name("value")
            if value is not None and re.fullmatch(r"[A-Za-z_]\w*", text_of(value).strip()) and text_of(value).strip() != name:
                found.append(second(line_of(node), name, text_of(value).strip(), "#define"))
    return found


# ---- Python ----------------------------------------------------------------------------------------------------------


def python_findings(source: str, public: bool, is_init: bool) -> list[tuple[int, str]]:
    tree = ast.parse(source)
    found = []
    for node in ast.walk(tree):
        if isinstance(node, (ast.Name, ast.Attribute)):
            name = node.id if isinstance(node, ast.Name) else node.attr
            if name in {"Deprecation" "Warning", "PendingDeprecation" "Warning"}:
                found.append(deprecated(node.lineno, name))
            elif isinstance(node, ast.Attribute) and name == "deprecated" and isinstance(node.value, ast.Name) and node.value.id in {"warnings", "typing_extensions"}:
                found.append(deprecated(node.lineno, f"{node.value.id}.deprecated"))
        elif isinstance(node, ast.ImportFrom) and node.module in {"warnings", "typing_extensions"} and any(a.name == "deprecated" for a in node.names):
            found.append(deprecated(node.lineno, f"{node.module}.deprecated"))
        elif isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)) and ast.get_docstring(node, clean=False):
            text = node.body[0].value
            tag = re.search(r"^\s*\.\. deprecated::", text.value, re.M)
            if tag:
                found.append(deprecated(text.lineno + text.value[:tag.end()].count("\n"), ".. deprecated::"))
    if public:
        found += python_module_aliases(tree, is_init)
        for node in ast.walk(tree):
            if isinstance(node, ast.ClassDef):
                methods = {n.name for n in node.body if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef))}
                found += [second(line, new, old, "class member") for line, new, old in python_aliases(node.body) if old in methods]
    return found


def python_aliases(body):
    """(line, new, old) of every plain `new = old` of public name `new` in `body`; `old` may be dotted."""
    for node in body:
        if isinstance(node, ast.Assign):
            targets, value = node.targets, node.value
        elif isinstance(node, ast.AnnAssign):
            targets, value = [node.target], node.value
        elif node.__class__.__name__ == "TypeAlias":  # `type B = A`, Python 3.12 on
            targets, value = [node.name], node.value
        else:
            continue
        for target in targets:
            if isinstance(target, ast.Name) and not target.id.startswith("_") and isinstance(value, (ast.Name, ast.Attribute)):
                old = ast.unparse(value)
                if re.fullmatch(r"[\w.]+", old) and last_name(old) != target.id:
                    yield node.lineno, target.id, old


def python_module_aliases(tree: ast.Module, is_init: bool):
    names, modules, renamed, listed = set(), set(), [], None
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
            names.add(node.name)
        elif isinstance(node, (ast.Assign, ast.AnnAssign, ast.AugAssign)):
            targets = node.targets if isinstance(node, ast.Assign) else [node.target]
            names |= {t.id for t in targets if isinstance(t, ast.Name)}
            if any(isinstance(t, ast.Name) and t.id == "__all__" for t in targets):
                listed = (listed or set()) | {n.value for n in ast.walk(node) if isinstance(n, ast.Constant) and isinstance(n.value, str)}
        elif isinstance(node, (ast.Import, ast.ImportFrom)):
            package = node.module or "" if isinstance(node, ast.ImportFrom) else None
            for item in node.names:
                shown = item.asname or item.name
                if item.asname and item.asname != last_name(item.name):
                    renamed.append((item.lineno, item.asname, item.name))
                ours = node.level > 0 or package.split(".")[0] == "ish" if package is not None else item.name.split(".")[0] == "ish"
                if ours:
                    names.add(shown)
                    if package in {None, "", "ish"}:
                        modules.add(shown)  # `from . import types`: a name of it may be aliased as `types.X`
    for line, new, old in python_aliases(tree.body):
        if old in names or ("." in old and old.split(".")[0] in modules):
            yield second(line, new, old, "module-level alias")
    for line, new, old in renamed:
        if new in listed if listed is not None else is_init and not new.startswith("_"):
            yield second(line, new, old, "import .. as")


# ---- the scan --------------------------------------------------------------------------------------------------------


def rust_files(root: Path) -> list[Path]:
    crates = root / "crates"
    files = [p for p in sorted(crates.rglob("*.rs")) if not NOT_PUBLIC_RUST.intersection(p.relative_to(crates).parts[1:-1])]
    if not any(p.relative_to(crates).parts[0] != "ish-harness" for p in files):
        raise ValueError(f"rust core: no source files under {crates}")
    generated = set(wrapper.source_files("rust", root))
    return [p for p in files if p.relative_to(crates).parts[0] != "ish-harness" or p in generated]


def crate_of(root: Path, path: Path) -> str:
    return path.relative_to(root / "crates").parts[0].replace("-", "_")


def parse(language: str, path: Path):
    source = path.read_bytes()
    if language == "go-c":  # the `extern "C" {` a C++ compiler sees is half a block in each `#ifdef`: blank it, lines kept
        source = re.sub(rb"(?ms)^#ifdef __cplusplus$.*?^#endif$", lambda m: b"\n" * m.group().count(b"\n"), source)
    return wrapper.parser(language).parse(source).root_node


def scan(root: Path = ROOT) -> list[str]:
    """Every finding as `file:line: text`. Raises ValueError when a language has no source files."""
    files = {sdk: wrapper.source_files(sdk, root) for sdk in SDK_LANGUAGES}
    headers = sorted((root / HEADERS).glob("*.h"))
    if not headers:
        raise ValueError(f"C header: no source files under {root / HEADERS}")
    crates = rust_files(root)
    found = []

    def add(path: Path, tree, rows):
        name = path.relative_to(root).as_posix()
        if tree is not None and tree.has_error:
            bad = next((n for n in wrapper.walk(tree) if n.type == "ERROR" or n.is_missing), tree)
            found.append((name, line_of(bad), "does not parse, so its names cannot be read"))
        found.extend((name, line, text) for line, text in rows)

    test_files: set[Path] = set()
    for path in crates:
        if b"test" in path.read_bytes():
            test_files |= rust_test_modules(path, parse("rust", path))
    test_folders = {p.parent if p.name == "mod.rs" else p.with_suffix("") for p in test_files}
    ours = {"crates": {p.name.replace("-", "_") for p in (root / "crates").iterdir() if p.is_dir()}}
    trees = [(path, parse("rust", path)) for path in crates if path not in test_files and not test_folders.intersection(path.parents)]
    ours["types"] = {}
    for path, tree in trees:
        ours["types"].setdefault(crate_of(root, path), set()).update(crate_types(tree))
    for path, tree in trees:
        add(path, tree, rust_findings(tree, ours, crate_of(root, path)))
    for path in files["python"]:
        parts = path.relative_to(root / wrapper.SOURCES["python"][0]).with_suffix("").parts
        public = not any(part.startswith("_") and part != "__init__" for part in parts)
        add(path, None, python_findings(path.read_text(encoding="utf-8"), public, path.name == "__init__.py"))
    go_module = re.search(r"^module\s+(\S+)", (root / "sdks/go/go.mod").read_text(encoding="utf-8"), re.M).group(1)
    readers = {"typescript": typescript_findings, "go": lambda tree: go_findings(tree, go_module), "csharp": csharp_findings, "java": java_findings}
    for sdk, reader in readers.items():
        for path in files[sdk]:
            tree = parse(sdk, path)
            add(path, tree, reader(tree))
    for path in headers:
        tree = parse("go-c", path)
        add(path, tree, c_findings(tree))
    return [f"{name}:{line}: {text}" for name, line, text in sorted(set(found))]


# ---- Markers as text -------------------------------------------------------------------------------------------------


SKIPPED = frozenset({"node_modules", "target", "dist", ".venv", "__pycache__", ".git", ".pytest_cache", ".ruff_cache"})
MARKERS = {
    ".rs": r"#!?\[\s*(?:cfg_attr\([^\]]*)?deprecated\b",
    **dict.fromkeys((".py", ".pyi"), r"@(?:\w+\.)*deprecated\b|\b(?:Pending)?Deprecation" r"Warning\b"),
    ".go": r"^\s*(?://|\*)?\s*Deprecated:",
    ".cs": r"\[(?:\"(?:[^\"\\\n]|\\.)*\"|[^\]\"])*?\bObsolete(?:Attribute)?\s*[(,\]]",  # at any place of an attribute list
    ".java": r"@(?:java\.lang\.)?[Dd]eprecated\b",
    **dict.fromkeys((".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"), r"@" r"deprecated\b"),
    ".json": r"\"deprecated\"\s*:(?!\s*false\b)",
    **dict.fromkeys((".h", ".hpp", ".c", ".cc", ".cpp"), r"\[\[deprecated\b|__attribute__\s*\(\(\s*(?:__)?deprecated|__declspec\(\s*deprecated"),
    ".toml": r"^\s*deprecated\s*=\s*(?!false\b)|\bstatus\s*=\s*\"deprecated\"",
}
# The generator writes all six languages, so the markers of each count in it.
GENERATOR = ROOT / "sdks" / "generator"
ANY = "|".join(dict.fromkeys(f"(?:{pattern})" for pattern in MARKERS.values()))
# One generated file per SDK: without them the check would pass over an SDK that is not there.
GENERATED = (
    "sdks/python/src/ish/facades.py", "sdks/typescript/src/index.ts", "sdks/go/ish/top.go", "sdks/csharp/ish/Classes.g.cs",
    "sdks/java/src/main/java/io/github/ishharness/Agent.java", "crates/ish-harness/src/classes.rs",
)


def marker_sources(folder: Path) -> Iterator[Path]:
    for base, folders, files in os.walk(folder):
        built = {"bin", "obj"} if any(name.endswith(".csproj") for name in files) else set()
        folders[:] = sorted(set(folders) - SKIPPED - built)
        yield from (Path(base, name) for name in sorted(files) if Path(name).suffix in MARKERS)


def markers(path: Path) -> list[str]:
    """`file:line: text` of each marker in the file."""
    pattern = ANY if path.is_relative_to(GENERATOR) else MARKERS[path.suffix]
    text = path.read_text(encoding="utf-8")
    lines = text.split("\n")
    numbers = sorted({text.count("\n", 0, m.end() - 1) for m in re.finditer(pattern, text, re.M)})
    return [f"{path}:{number + 1}: {lines[number].strip()[:160]}" for number in numbers]


def text_markers(folders: list[Path], root: Path | None = None) -> int:
    """Prints each marker of the folders; 0 none, 1 a marker, 2 nothing proved: a missing folder, or (of `root`) an SDK that is not generated."""
    absent = [str(folder) for folder in folders if not folder.is_dir()] + ([name for name in GENERATED if not (root / name).is_file()] if root else [])
    if absent:
        print(f"not there, so nothing is proved: {', '.join(absent)} (run sdks/generator/generate.py)", file=sys.stderr)
        return 2
    read = [path for folder in folders for path in marker_sources(folder)]
    found = [line for path in read for line in markers(path)]
    for line in found:
        print(line)
    print(f"deprecated markers: {len(found)} in {len(read)} files", file=sys.stderr)
    return 1 if found else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", type=Path, default=ROOT, help="the repository tree to read (default: this one)")
    parser.add_argument("folders", type=Path, nargs="*", help="search these folders for markers as text and do nothing else")
    args = parser.parse_args(argv)
    if args.folders:
        return text_markers([folder.resolve() for folder in args.folders])
    root = args.root.resolve()
    # a tree of its own (--root) need not hold the generated SDKs that the repository's must
    status = text_markers([root / "crates", root / "sdks"], root if root == ROOT else None)
    if status == 2:
        return status
    findings = scan(root)
    if findings:
        print(f"{len(findings)} public name(s) deprecated or exported twice; remove the name, there is no allowlist:", *findings, sep="\n  ", file=sys.stderr)
        return 1
    print("no deprecated and no second public names in the Rust crates, the C header and the six SDKs")
    return status


if __name__ == "__main__":
    raise SystemExit(main())
