#!/usr/bin/env python3
"""Generate an implementation-derived inventory of public SDK declarations.

This is deliberately an inventory generator, not a parity attestation. Each
member remains unmapped until capabilities.json references its Rust capability,
contract, and portable/host-specific classification.
"""

from __future__ import annotations

import json
import hashlib
import inspect
import re
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generated_sdks  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
HERE = Path(__file__).resolve().parent
OUTPUT = HERE / "public-api-surface.json"


def run(command: list[str], *, cwd: Path = ROOT) -> str:
    result = subprocess.run(command, cwd=cwd, capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(f"command failed: {command!r}\n{result.stdout}\n{result.stderr}")
    return result.stdout


def python_surface() -> list[dict]:
    source = r'''
import ast, importlib, inspect, json, pkgutil, re, ish
def stable_default(value):
    if type(value).__name__ == "OptionInfo" and hasattr(value, "default"):
        declarations = getattr(value, "param_decls", None)
        return "OptionInfo(default=" + repr(value.default) + ", param_decls=" + repr(declarations) + ")"
    return re.sub(r" at 0x[0-9a-fA-F]+", "", repr(value))
def stable_signature(callable_value):
    signature = inspect.signature(callable_value)
    rendered = str(signature)
    for parameter in signature.parameters.values():
        if parameter.default is not inspect.Parameter.empty and type(parameter.default).__name__ == "OptionInfo":
            rendered = rendered.replace(repr(parameter.default), stable_default(parameter.default))
    return rendered
def parameter_rows(callable_value):
    try: signature = inspect.signature(callable_value)
    except Exception: return []
    return [{"name": p.name, "kind": p.kind.name, "annotation": str(p.annotation) if p.annotation is not inspect.Parameter.empty else None,
             "required": p.default is inspect.Parameter.empty,
             "default": None if p.default is inspect.Parameter.empty else stable_default(p.default)}
            for p in signature.parameters.values()]
def sdk_owned_member(owner_type, member_name, member):
    if member_name in vars(owner_type): return True
    callable_value = member.fget if isinstance(member, property) else member
    native_owner = getattr(callable_value, "__objclass__", None)
    if native_owner is not None:
        return getattr(native_owner, "__module__", "").startswith("ish")
    for base in owner_type.__mro__[1:]:
        if member_name in vars(base):
            return getattr(base, "__module__", "").startswith("ish")
    return False
modules = [ish]
for item in pkgutil.walk_packages(ish.__path__, ish.__name__ + "."):
    # Private modules (ish._ish_core, ish._kernel, ish._native, ...) are not public API; the Native* classes of the
    # generated binding module ish._ish_core are inventoried where the package root re-exports them (below).
    if any(part.startswith("_") for part in item.name.split(".")[1:]): continue
    try: modules.append(importlib.import_module(item.name))
    except Exception as exc:
        print(json.dumps({"inventory_error": item.name + ": " + repr(exc)})); raise
rows = {}
public_exports = []

def export_row(name, value):
    public_path = "ish." + name
    if inspect.ismodule(value):
        target = getattr(value, "__name__", repr(value))
        kind = "module-export"
        signature = target
    elif inspect.isclass(value):
        target = value.__module__ + "." + value.__qualname__
        kind = "type-export"
        signature = target
    elif inspect.isfunction(value) or inspect.ismethod(value):
        target = value.__module__ + "." + value.__qualname__
        kind = "function-export"
        try: signature = stable_signature(value)
        except Exception as exc: signature = "<signature-error: " + repr(exc) + ">"
    else:
        target = re.sub(r" at 0x[0-9a-fA-F]+", "", repr(value))  # memory addresses change on every run
        kind = "constant-export"
        signature = type(value).__module__ + "." + type(value).__qualname__
    return {"module": "ish", "type": None, "name": name, "signature": signature,
            "kind": kind, "parameters": parameter_rows(value) if kind == "function-export" else [],
            "public_path": public_path, "target": target}
for module in modules:
    for name, value in vars(module).items():
        if name.startswith("_"): continue
        if getattr(value, "__module__", None) == "ish._ish_core": continue  # the private binding module (see below)
        if inspect.isclass(value) and getattr(value, "__module__", "").startswith("ish"):
            key = (value.__module__, value.__qualname__)
            members = []
            # The stdlib Enum constructor signature differs between Python versions; it is not SDK behaviour.
            if issubclass(value, __import__("enum").Enum): constructor_signature = "(value)"
            else:
              try: constructor_signature = stable_signature(value)
              except Exception:
                try: constructor_signature = stable_signature(value.__init__)
                except Exception as exc: constructor_signature = "<signature-error: " + repr(exc) + ">"
            enum_type = issubclass(value, __import__("enum").Enum)
            members.append({"name": "__init__", "signature": constructor_signature, "kind": "constructor",
                            "parameters": [{"name": "value", "kind": "POSITIONAL_OR_KEYWORD", "annotation": None,
                                            "required": True, "default": None}] if enum_type
                            else (parameter_rows(value) or parameter_rows(value.__init__))})
            for field_name, annotation in getattr(value, "__annotations__", {}).items():
                if field_name.startswith("_"): continue
                default = vars(value).get(field_name, inspect.Parameter.empty)
                signature = field_name + ": " + str(annotation)
                if default is not inspect.Parameter.empty: signature += " = " + stable_default(default)
                members.append({"name": field_name, "signature": signature, "kind": "field"})
            for member_name, member in inspect.getmembers(value):
                if member_name.startswith("_"): continue
                if not sdk_owned_member(value, member_name, member): continue
                if (inspect.isfunction(member) or inspect.ismethod(member)
                        or inspect.ismethoddescriptor(member) or inspect.isbuiltin(member)
                        or isinstance(member, property)):
                    try: signature = stable_signature(member.fget if isinstance(member, property) else member)
                    except Exception as exc: signature = "<signature-error: " + repr(exc) + ">"
                    callable_value = member.fget if isinstance(member, property) else member
                    members.append({"name": member_name, "signature": signature,
                                    "kind": "property" if isinstance(member, property) else "method",
                                    "parameters": parameter_rows(callable_value)})
            rows[key] = {"module": key[0], "type": key[1], "members": members}
        elif (inspect.isfunction(value)
              and value.__name__ != "<lambda>"
              and getattr(value, "__module__", "").startswith("ish")):
            try: signature = stable_signature(value)
            except Exception as exc: signature = "<signature-error: " + repr(exc) + ">"
            key = (value.__module__, value.__qualname__)
            rows[key] = {"module": key[0], "type": None, "name": value.__qualname__,
                         "signature": signature, "kind": "function", "parameters": parameter_rows(value)}

# Inventory every public package-root name independently from the defining
# declarations above. This preserves re-export/alias paths. The Native* classes
# of the private binding module ish._ish_core are inventoried as the package-root
# names they are exported as.
for name, value in vars(ish).items():
    if name.startswith("_"):
        continue
    public_exports.append(export_row(name, value))
    if (inspect.isclass(value) and name.startswith("Native")
            and getattr(value, "__module__", "") == "ish._ish_core"):
        members = []
        try: constructor_signature = stable_signature(value)
        except Exception:
            try: constructor_signature = stable_signature(value.__init__)
            except Exception as exc: constructor_signature = "<signature-error: " + repr(exc) + ">"
        members.append({"name": "__init__", "signature": constructor_signature, "kind": "constructor",
                        "parameters": parameter_rows(value) or parameter_rows(value.__init__)})
        for member_name, member in inspect.getmembers(value):
            if member_name.startswith("_"):
                continue
            if not sdk_owned_member(value, member_name, member):
                continue
            if (inspect.isfunction(member) or inspect.ismethod(member)
                    or inspect.ismethoddescriptor(member) or inspect.isbuiltin(member)
                    or isinstance(member, property)):
                callable_value = member.fget if isinstance(member, property) else member
                try: signature = stable_signature(callable_value)
                except Exception as exc: signature = "<signature-error: " + repr(exc) + ">"
                members.append({"name": member_name, "signature": signature,
                                "kind": "property" if isinstance(member, property) else "method",
                                "parameters": parameter_rows(callable_value)})
        rows[("ish", name)] = {"module": "ish", "type": name,
                               "public_path": "ish." + name, "members": members}

# Include names exposed only through module-level ``__getattr__``.  Read the
# literal membership tuple from the implementation so lazy aliases remain
# discoverable without invoking every possible missing attribute.
try:
    lazy_source = ast.parse(inspect.getsource(ish.__getattr__))
except (AttributeError, OSError, SyntaxError):
    lazy_source = None
lazy_names = set()
if lazy_source is not None:
    for node in ast.walk(lazy_source):
        if isinstance(node, ast.Compare) and any(isinstance(op, (ast.In, ast.NotIn)) for op in node.ops):
            for comparator in node.comparators:
                if isinstance(comparator, (ast.Tuple, ast.List, ast.Set)):
                    lazy_names.update(item.value for item in comparator.elts
                                      if isinstance(item, ast.Constant) and isinstance(item.value, str))
for name in sorted(lazy_names - {row["name"] for row in public_exports}):
    try:
        public_exports.append(export_row(name, getattr(ish, name)))
    except AttributeError:
        pass

expected_export_names = {name for name in vars(ish) if not name.startswith("_")} | lazy_names
observed_export_names = {row["name"] for row in public_exports}
if observed_export_names != expected_export_names:
    raise RuntimeError("package-root export inventory is incomplete: "
                       + repr(sorted(expected_export_names - observed_export_names)))
if len(public_exports) != len(observed_export_names):
    raise RuntimeError("package-root export inventory contains duplicate names")

# Exports are keyed by the imported name (not __qualname__), so distinct aliases
# such as the two root lambdas remain distinct records.
for export in public_exports:
    rows[("ish.export", export["name"])] = export
print(json.dumps(list(rows.values()), sort_keys=True))
'''
    venv_python = ROOT / (
        "sdks/python/.venv/Scripts/python.exe"
        if os.name == "nt"
        else "sdks/python/.venv/bin/python"
    )
    python = venv_python if venv_python.exists() else Path(sys.executable)
    env = os.environ.copy()
    # CI's wheel job installs the exact wheel just built and inventories that
    # package.  For local source checks, prefer the checkout so edits are seen
    # without requiring an editable install.
    if env.get("ISH_PYTHON_INVENTORY_USE_INSTALLED") != "1":
        env["PYTHONPATH"] = str(ROOT / "sdks/python/src") + os.pathsep + env.get("PYTHONPATH", "")
    output = subprocess.run([str(python), "-c", source], cwd=ROOT, env=env, capture_output=True, text=True)
    if output.returncode:
        raise RuntimeError(f"Python inventory failed:\n{output.stdout}\n{output.stderr}")
    rows = json.loads(output.stdout)
    return [{"sdk": "python", **row, "classification": None, "rust_capability": None, "contract_ids": []}
            for row in rows]


def typescript_surface() -> list[dict]:
    script = r'''
import ts from "./sdks/typescript/node_modules/typescript/lib/typescript.js";
import fs from "node:fs";
const path = "sdks/typescript/dist/index.d.ts";
const source = ts.createSourceFile(path, fs.readFileSync(path, "utf8"), ts.ScriptTarget.Latest, true);
const rows = [];
const parameters = node => node.parameters ? node.parameters.map(p => ({
  name: p.name.getText(source), type: p.type?.getText(source) ?? null,
  optional: !!p.questionToken, rest: !!p.dotDotToken,
  default: p.initializer?.getText(source) ?? null
})) : [];
for (const declaration of source.statements) {
  if (!declaration.modifiers?.some(item => item.kind === ts.SyntaxKind.ExportKeyword)) continue;
  const name = declaration.name?.text ?? "<anonymous>";
        if (ts.isClassDeclaration(declaration) || ts.isInterfaceDeclaration(declaration) || ts.isEnumDeclaration(declaration)) {
    const members = declaration.members.filter(member =>
      !member.modifiers?.some(item => item.kind === ts.SyntaxKind.PrivateKeyword || item.kind === ts.SyntaxKind.ProtectedKeyword)
    ).map(member => ({
      name: member.name?.getText(source) ?? "<call-signature>",
      signature: member.getText(source), kind: ts.SyntaxKind[member.kind], parameters: parameters(member)
    }));
    rows.push({module: "ish", type: name, members});
  } else {
    rows.push({module: "ish", type: null, name, signature: declaration.getText(source), kind: ts.SyntaxKind[declaration.kind], parameters: parameters(declaration)});
  }
}
process.stdout.write(JSON.stringify(rows));
'''
    rows = json.loads(run(["node", "--input-type=module", "-e", script]))
    return [{"sdk": "typescript", **row, "classification": None, "rust_capability": None, "contract_ids": []}
            for row in rows]


def main() -> None:
    # Go, C# and Java are generated by sdks/generator: their public API is derived from the Rust manifest and schemas,
    # not hand-written, so it is not inventoried declaration by declaration. They are covered by the generated-SDK gate.
    generated_problems = generated_sdks.verify()
    if generated_problems:
        raise RuntimeError("generated SDK coverage failed:\n" + "\n".join(generated_problems))
    # Build artifacts are inputs to declaration extraction.
    run(["npm", "--prefix", str(ROOT / "sdks/typescript"), "run", "build"])
    rows = python_surface() + typescript_surface()
    rows.sort(key=lambda row: (row["sdk"], row.get("module", ""), row.get("type") or row.get("name", "")))
    api_items = []
    for row in rows:
        sdk, module, type_name = row["sdk"], row.get("module", ""), row.get("type")
        declarations = []
        if type_name is not None:
            type_path = row.get("type_public_path") or row.get("public_path") or f"{module}.{type_name}"
            declarations.append({"type": type_name, "name": type_name, "kind": "type",
                                 "signature": row.get("type_kind", ""), "public_path": type_path})
        type_path = row.get("type_public_path") or row.get("public_path") or (f"{module}.{type_name}" if type_name else None)
        declarations.extend({**member, "type": type_name,
                             "public_path": f"{type_path}.{member['name']}" if type_path else None}
                            for member in row.get("members", []))
        if type_name is None:
            declarations = [{"type": None, "name": row.get("name", ""), "kind": row.get("kind", "declaration"),
                             "signature": row.get("signature", ""), "parameters": row.get("parameters"),
                             "public_path": row.get("public_path"), "target": row.get("target")}]
        for item in declarations:
            type_identity = row.get("type_identity") or type_name or ""
            clean_sig = re.sub(r" at 0x[0-9a-fA-F]+", "", item["signature"])
            stable_key = "\0".join([sdk, module, type_identity, item["kind"], item["name"], clean_sig])
            legacy_key = "\0".join([sdk, module, type_name or "", item["kind"], item["name"], clean_sig])
            public_path = item.get("public_path") or row.get("public_path")
            if not public_path:
                public_path = (f"{module}.{type_name}.{item['name']}" if type_name is not None
                               else f"{module}.{item['name']}")
            api_items.append({"id": hashlib.sha256(stable_key.encode()).hexdigest(),
                              "legacy_id": hashlib.sha256(legacy_key.encode()).hexdigest(),
                              "type_identity": type_identity,
                              "sdk": sdk, "module": module, **item, "public_path": public_path})
    api_items.sort(key=lambda item: (item["sdk"], item["module"], item["type"] or "", item["name"], item["signature"]))
    duplicate_ids = {}
    for item in api_items:
        duplicate_ids.setdefault(item["id"], []).append(item)
    duplicate_ids = {key: values for key, values in duplicate_ids.items() if len(values) > 1}
    if duplicate_ids:
        examples = [
            {"id": key, "paths": [item["public_path"] for item in values]}
            for key, values in list(duplicate_ids.items())[:10]
        ]
        raise RuntimeError(f"public API stable IDs are not unique: {examples}")
    callable_kinds = {
        "python": {"function", "constructor", "method", "property"},
        "typescript": {"FunctionDeclaration", "Constructor", "MethodDeclaration", "MethodSignature", "IndexSignature", "CallSignature"},
    }
    missing_parameter_inventory = [item for item in api_items
        if item["kind"] in callable_kinds[item["sdk"]] and not isinstance(item.get("parameters"), list)]
    if missing_parameter_inventory:
        raise RuntimeError("callable public API declarations lack structured parameter metadata: "
                           + repr([(item["sdk"], item.get("type"), item["name"]) for item in missing_parameter_inventory[:20]]))
    parameterized_api_item_count = sum(isinstance(item.get("parameters"), list) for item in api_items)
    parameter_count = sum(len(item["parameters"]) for item in api_items if isinstance(item.get("parameters"), list))
    public_type_count = sum(item["kind"] == "type" for item in api_items)
    public_member_count = sum(item["type"] is not None and item["kind"] != "type" for item in api_items)
    top_level_declaration_count = sum(item["type"] is None for item in api_items)
    mapping_path = HERE / "public-api-map.json"
    if not mapping_path.exists():
        mapping_path.write_text(json.dumps({"schema_version": 1, "items": {}}, indent=2) + "\n")
    mapping = json.loads(mapping_path.read_text()).get("items", {})
    current_ids = {item["id"] for item in api_items}
    legacy_targets = {}
    for item in api_items:
        legacy_targets.setdefault(item["legacy_id"], []).append(item["id"])
    migrated = []
    for old_id in set(mapping) - current_ids:
        candidates = legacy_targets.get(old_id, [])
        if len(candidates) == 1:
            new_id = candidates[0]
            if new_id in mapping:
                raise RuntimeError(f"cannot migrate API mapping {old_id}: new ID {new_id} already has a mapping")
            mapping[new_id] = mapping.pop(old_id)
            migrated.append((old_id, new_id))
        elif len(candidates) > 1:
            raise RuntimeError(f"cannot safely migrate ambiguous API mapping {old_id}: {candidates}")
    # Stable normalization of host CLI option defaults can change a signature
    # while leaving the declaration identity unchanged. Migrate those entries
    # by their unique public path rather than preserving object-address IDs.
    previous_path = OUTPUT
    if previous_path.exists():
        previous_items = json.loads(previous_path.read_text()).get("api_items", [])
        old_by_id = {item["id"]: item for item in previous_items}
        current_by_path = {}
        for item in api_items:
            key = (item["sdk"], item["public_path"], item["kind"], item["name"])
            current_by_path.setdefault(key, []).append(item["id"])
        for old_id in set(mapping) - current_ids:
            old_item = old_by_id.get(old_id)
            if old_item is None:
                continue
            key = (old_item["sdk"], old_item["public_path"], old_item["kind"], old_item["name"])
            candidates = current_by_path.get(key, [])
            if len(candidates) == 1 and candidates[0] not in mapping:
                mapping[candidates[0]] = mapping.pop(old_id)
                migrated.append((old_id, candidates[0]))
    # Deleted public declarations no longer need classification entries. This
    # is important when removing an entire SDK feature family: retaining those
    # rows makes the checked-in map impossible to regenerate after removal.
    stale_ids = set(mapping) - current_ids
    for stale_id in stale_ids:
        mapping.pop(stale_id, None)
    if migrated or stale_ids:
        mapping_path.write_text(json.dumps({"schema_version": 1, "items": mapping}, indent=2, ensure_ascii=False) + "\n")
    capabilities = json.loads((HERE / "capabilities.json").read_text())
    contracts = {item["id"] for item in capabilities["portable_contracts"]}
    rust_capabilities = {item["id"] for item in capabilities["feature_inventory"]}
    abi_manifest = json.loads((ROOT / "sdks/c/abi/operations.json").read_text())
    rust_capabilities.update(abi_manifest["operations"])
    unmapped = []
    unclassified_items = []
    for item in api_items:
        record = mapping.get(item["id"])
        item["mapping"] = record
        if not record or record.get("classification") not in ("portable", "host-specific"):
            unmapped.append(item["id"])
            unclassified_items.append(item["id"])
            continue
        if record["classification"] == "portable":
            if record.get("rust_capability") not in rust_capabilities or not record.get("contract_ids"):
                unmapped.append(item["id"])
            elif set(record["contract_ids"]) - contracts:
                raise RuntimeError(f"API mapping references unknown contract: {item['id']}")
            elif not record.get("error_behavior") or not record.get("side_effects"):
                unmapped.append(item["id"])
        elif not record.get("reason") or not record.get("error_behavior") or not record.get("side_effects"):
            unmapped.append(item["id"])
            unclassified_items.append(item["id"])
    output = {
        "schema_version": 1,
        "authority": "SDK-owned public declaration extraction from the current Python package, TypeScript declarations, C# assembly, Java classes, and Go package; inherited declarations owned by non-SDK language runtimes or dependencies are excluded.",
        "complete_mapping": not unmapped and not unclassified_items,
        "public_type_count": public_type_count,
        "public_member_count": public_member_count,
        "top_level_declaration_count": top_level_declaration_count,
        "api_item_count": len(api_items),
        "parameterized_api_item_count": parameterized_api_item_count,
        "parameter_count": parameter_count,
        "structured_parameter_inventory_complete": not missing_parameter_inventory,
        "unmapped_api_item_count": len(unmapped),
        "unclassified_item_count": len(unclassified_items),
        "sdk_counts": {
            sdk: sum(item["sdk"] == sdk for item in api_items)
            for sdk in ("python", "typescript")
        },
        "generated_sdks": {
            "sdks": list(generated_sdks.GENERATED_SDKS),
            "evidence": generated_sdks.SUMMARY,
            "checked_by": "sdks/generator/check_generated.py",
        },
        "api_items": api_items,
        "entries": rows,
    }
    OUTPUT.write_text(json.dumps(output, indent=2, sort_keys=True) + "\n")
    capabilities_path = HERE / "capabilities.json"
    capabilities = json.loads(capabilities_path.read_text())
    inventory = capabilities["public_api_inventory"]
    inventory.update({
        "status": "complete" if not unmapped and not unclassified_items else "incomplete",
        "public_type_count": output["public_type_count"],
        "public_member_count": output["public_member_count"],
        "top_level_declaration_count": output["top_level_declaration_count"],
        "api_item_count": output["api_item_count"],
        "parameterized_api_item_count": output["parameterized_api_item_count"],
        "parameter_count": output["parameter_count"],
        "structured_parameter_inventory_complete": output["structured_parameter_inventory_complete"],
        "unmapped_api_item_count": len(unmapped),
        "unclassified_item_count": len(unclassified_items),
    })
    capabilities_path.write_text(json.dumps(capabilities, indent=2) + "\n")
    print(f"Wrote {OUTPUT}: {output['api_item_count']} API items "
          f"({output['public_type_count']} types, {output['public_member_count']} members, "
          f"{output['top_level_declaration_count']} top-level declarations, "
          f"{output['parameter_count']} structured parameters); "
          f"mapping {'complete' if output['complete_mapping'] else 'incomplete'}")


if __name__ == "__main__":
    main()
