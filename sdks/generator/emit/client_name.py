"""The public client type's name: defined once, in the SDK description (runtime.json `client.type`).

Emitters and templates write the placeholder CLIENT_TOKEN wherever the client type is spelled (and `Open` + the token
for Go's factory function); `resolve` replaces it with the name the description gives, in file contents and file names.
Renaming the client is therefore a one-line change in sdks/generator/describe/runtime.json.
"""

from __future__ import annotations

CLIENT_TOKEN = "%%CLIENT%%"


def client_type(description: dict) -> str:
    return description["runtime"]["client"]["type"]


def resolve(description: dict, files: dict[str, str]) -> dict[str, str]:
    """The files with the client type's name filled in (names and contents)."""
    name = client_type(description)
    return {path.replace(CLIENT_TOKEN, name): text.replace(CLIENT_TOKEN, name) for path, text in files.items()}


def resolve_text(description: dict, text: str) -> str:
    return text.replace(CLIENT_TOKEN, client_type(description))
