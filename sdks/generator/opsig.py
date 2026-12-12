#!/usr/bin/env python3
"""Print the request/response field names and types of ABI operations (helper for writing python_spec entries).

  opsig.py events.          every operation whose name starts with the prefix
  opsig.py events.poll      one operation
"""

from __future__ import annotations

import json
import sys

from spec import SCHEMAS_JSON


def short(schema):
    props = (schema or {}).get("properties", {})
    req = set((schema or {}).get("required", []))
    return {k + ("*" if k in req else ""): v.get("type", "any") if isinstance(v, dict) else "any" for k, v in props.items()}


def main(args):
    ops = json.loads(SCHEMAS_JSON.read_text())["operations"]
    for name in sorted(ops):
        if any(name == a or (a.endswith(".") and name.startswith(a)) for a in args):
            print(name)
            print("  req :", short(ops[name].get("request_schema")))
            print("  resp:", short(ops[name].get("response_schema")))


if __name__ == "__main__":
    main(sys.argv[1:])
