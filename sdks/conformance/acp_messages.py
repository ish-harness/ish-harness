"""Whether a message is one of the Agent Client Protocol, by the schema of the protocol that the core has a copy of.

The case kind `session_entries` reads every message with it, those of the runner and its own. It understands the JSON Schema
words that schema uses; another word is an error and not passed over."""

from __future__ import annotations

import json
from pathlib import Path

SCHEMA = Path(__file__).resolve().parents[2] / "crates/ish-data-plane/src/acp/vendored/schema.json"
TYPES = {
    "object": lambda value: isinstance(value, dict),
    "array": lambda value: isinstance(value, list),
    "string": lambda value: isinstance(value, str),
    "boolean": lambda value: isinstance(value, bool),
    "null": lambda value: value is None,
    "number": lambda value: isinstance(value, (int, float)) and not isinstance(value, bool),
    "integer": lambda value: isinstance(value, int) and not isinstance(value, bool),
}
# They say nothing about what is valid.
NOTES = {"description", "title", "default", "format", "discriminator", "examples"}


def same(one, other):
    return type(one) is type(other) and one == other


class Messages:
    """The messages of one connection, in order: an answer is checked as the answer to its request."""

    def __init__(self):
        self.definitions = json.loads(SCHEMA.read_text(encoding="utf-8"))["$defs"]
        self.methods, self.open = {}, {}
        for name, definition in self.definitions.items():
            if method := definition.get("x-method"):
                self.methods.setdefault(method, {})["answer" if name.endswith("Response") else "request"] = name

    def check(self, from_client, message):
        """Raises AssertionError unless `message` is one its sender may send now."""
        method = message.get("method")
        if message.get("jsonrpc") != "2.0":
            raise AssertionError(f"no JSON-RPC 2.0 message: {message}")
        if method is not None:
            if "id" in message:
                self.open[from_client, message["id"]] = method
            what, value = "request", message.get("params") or {}
        else:
            method = self.open.pop((not from_client, message.get("id")), None)
            if method is None:
                raise AssertionError(f"an answer to no request: {message}")
            what, value = "answer", message.get("result")
        if "error" in message:
            name = "Error"
            value = message["error"]
        elif method.startswith(("_", "$/")):  # an extension, and the protocol's own notification
            return
        else:
            name = self.methods.get(method, {}).get(what)
            if name is None:
                raise AssertionError(f"{method} is no {what} of the protocol: {message}")
        if errors := self.errors({"$ref": f"#/$defs/{name}"}, value, name):
            raise AssertionError(f"not a message of the protocol: {'; '.join(errors)}: {message}")

    def errors(self, schema, value, at):
        if isinstance(schema, bool):
            return [] if schema else [f"{at} must not be there"]
        found = []
        for word, rule in schema.items():
            if word in NOTES or word.startswith("x-"):
                continue
            if word == "$ref":
                found += self.errors(self.definitions[rule.removeprefix("#/$defs/")], value, at)
            elif word == "type":
                if not any(TYPES[name](value) for name in ([rule] if isinstance(rule, str) else rule)):
                    found.append(f"{at} is no {rule}")
            elif word == "const":
                if not same(value, rule):
                    found.append(f"{at} is not {rule!r}")
            elif word == "enum":
                if not any(same(value, one) for one in rule):
                    found.append(f"{at} is none of {rule}")
            elif word == "allOf":
                for part in rule:
                    found += self.errors(part, value, at)
            elif word in ("anyOf", "oneOf"):
                tried = [self.errors(part, value, at) for part in rule]
                fits = sum(not errors for errors in tried)
                if fits == 0:
                    found += min(tried, key=len)
                elif word == "oneOf" and fits > 1:
                    found.append(f"{at} fits {fits} of the forms")
            elif word == "not":
                if not self.errors(rule, value, at):
                    found.append(f"{at} has a form it must not have")
            elif word == "required":
                if isinstance(value, dict):
                    found += [f"{at}.{name} is missing" for name in rule if name not in value]
            elif word == "properties":
                if isinstance(value, dict):
                    for name in rule.keys() & value.keys():
                        found += self.errors(rule[name], value[name], f"{at}.{name}")
            elif word == "additionalProperties":
                if isinstance(value, dict):
                    for name in value.keys() - schema.get("properties", {}).keys():
                        found += self.errors(rule, value[name], f"{at}.{name}")
            elif word == "unevaluatedProperties" and rule is True:
                continue  # it allows everything
            elif word == "items":
                if isinstance(value, list):
                    for index, item in enumerate(value):
                        found += self.errors(rule, item, f"{at}[{index}]")
            elif word in ("minimum", "maximum"):
                if TYPES["number"](value) and (value < rule if word == "minimum" else value > rule):
                    found.append(f"{at} is over its {word} {rule}")
            elif word == "minLength":
                if isinstance(value, str) and len(value) < rule:
                    found.append(f"{at} is shorter than {rule}")
            else:
                raise NotImplementedError(f"the schema of the protocol uses {word!r}: teach it to {Path(__file__).name}")
        return found
