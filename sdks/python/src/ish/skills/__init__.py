from __future__ import annotations
import json


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from dataclasses import dataclass
from pathlib import Path
from typing import Any, Optional, Union
from ish import _ish_core
from ish.primitives.base import Tool, tool

parse_skill_markdown = lambda content: _ish_core.parse_skill_markdown_py(content)


def _invoke(operation: str, payload: dict[str, Any]) -> dict[str, Any]:
    response = json.loads(_ish_core.ish_invoke_json_py(operation, json.dumps(payload)))
    if not response.get("ok"):
        raise ValueError(response.get("error", f"{operation} failed"))
    return response["data"]


def _attach_prompt(prompt: str, catalog_prompt: str) -> str:
    return _invoke("skills.attach_prompt", {"prompt": prompt, "catalog_prompt": catalog_prompt})["prompt"]


class Skill:
    def __init__(
        self,
        name: str,
        description: str = "",
        content: str = "",
        directory: Optional[Path] = None,
    ):
        self.name, self.description, self.content, self.directory = (
            name,
            description,
            content,
            directory,
        )
@dataclass(frozen=True)
class SkillLoadResult:
    loaded: list[str]
    diagnostics: list[tuple[str, str]]


@dataclass(frozen=True)
class SkillActivation:
    name: str
    description: str
    content: str
    active_skills: list[str]
    evicted: list[str]


class SkillCatalog:
    def __init__(self, search_paths=None):
        self._handle = _invoke("skills.create", {})["handle"]
        self._closed = False
        for path in search_paths or []:
            self.add_search_path(path)

    def close(self) -> None:
        if self._closed:
            return
        _invoke("handle.close", {"handle": self._handle})
        self._closed = True

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def add_search_path(self, path: Union[str, Path]) -> SkillLoadResult:
        result = _invoke("skills.add_search_path", {"handle": self._handle, "path": str(path)})
        loaded = result.get("loaded", [])
        diagnostics = [tuple(item) for item in result.get("diagnostics", [])]
        return SkillLoadResult(list(loaded), list(diagnostics))

    def remove(self, name: str) -> bool:
        """Remove a skill from the shared Rust catalog and host adapters."""
        return _invoke("skills.remove", {"handle": self._handle, "name": name})["removed"]

    def list_files(
        self, skill_directory: Union[str, Path], subdirectory: str = "references"
    ) -> list[str]:
        return _invoke(
            "skills.list_files",
            {"skill_dir": str(skill_directory), "subdir": subdirectory},
        )["files"]

    def read_reference(
        self, skill_directory: Union[str, Path], skill_name: str, relative_path: str
    ) -> str:
        return _invoke(
            "skills.read_reference",
            {
                "skill_dir": str(skill_directory),
                "skill_name": skill_name,
                "relative_path": relative_path,
            },
        )["content"]

    def parse_markdown(self, content: str) -> dict[str, Any]:
        return _invoke("skills.parse_markdown", {"content": content})

    def register(
        self, skill_or_name: Any, fn_or_content: Any = None, description: str = ""
    ) -> None:
        if isinstance(skill_or_name, Skill):
            if skill_or_name.directory is not None:
                _invoke(
                    "skills.add_search_path",
                    {"handle": self._handle, "path": str(skill_or_name.directory)},
                )
            else:
                _invoke("skills.register", {"handle": self._handle, "name": skill_or_name.name,
                                             "description": skill_or_name.description, "content": skill_or_name.content})
            return
        name = str(skill_or_name)
        _invoke("skills.register", {"handle": self._handle, "name": name,
                                     "description": description,
                                     "content": str(fn_or_content) if fn_or_content is not None else ""})

    def _materialize(self, name, description=None):
        raw = _invoke(
            "skills.get",
            {"handle": self._handle, "name": name, "include_directory": True},
        )
        content = raw.get("content")
        if content is None:
            return None
        if description is None:
            description = dict(
                _invoke("skills.list", {"handle": self._handle})["skills"]
            ).get(name, "")
        directory = raw.get("directory")
        return Skill(
            name=name,
            description=description,
            content=content,
            directory=Path(directory) if directory else None,
        )

    get = lambda self, name: self._materialize(name)

    def list_skills(self) -> list[Skill]:
        skills = self.list()
        return [
            skill
            for name, description in skills
            if (skill := self._materialize(name, description)) is not None
        ]

    list = lambda self: [tuple(item) for item in _invoke("skills.list", {"handle": self._handle})["skills"]]

    def search(self, query: str, limit: Optional[int] = None) -> list[Skill]:
        payload = {"handle": self._handle, "query": query}
        if limit is not None:
            payload["limit"] = limit
        return [
            skill
            for name in _invoke("skills.search", payload)["skills"]
            if (skill := self._materialize(name)) is not None
        ]

    def get_catalog_prompt(
        self, max_items: Optional[int] = None, catalog_format: Optional[str] = None
    ) -> str:
        kwargs = {}
        if max_items is not None:
            kwargs["max_items"] = max_items
        if catalog_format is not None:
            kwargs["catalog_format"] = catalog_format
        return _invoke("skills.prompt", {"handle": self._handle, **kwargs})["prompt"]

    def activate(
        self, name: str, active_skills: list[str], max_active: Optional[int] = None
    ) -> SkillActivation:
        payload = {
            "handle": self._handle,
            "name": name,
            "active_skills": active_skills,
        }
        if max_active is not None:
            payload["max_active"] = max_active
        return SkillActivation(**_invoke("skills.activate_stateless", payload))

    def activate_current(
        self, name: str, max_active: Optional[int] = None
    ) -> SkillActivation:
        payload = {"handle": self._handle, "name": name}
        if max_active is not None:
            payload["max_active"] = max_active
        return SkillActivation(**_invoke("skills.activate", payload))

    def deactivate_current(self, name: str) -> list[str]:
        return _invoke("skills.deactivate", {"handle": self._handle, "name": name})["active_skills"]

    @property
    def active_skills(self) -> list[str]:
        return _invoke("skills.active", {"handle": self._handle})["active_skills"]

    def agent_tools(self, max_active: Optional[int] = None) -> list[Tool]:
        """Adapt Rust-owned tool descriptors to Python callback tools."""
        payload = {"handle": self._handle}
        if max_active is not None:
            payload["max_active"] = max_active
        descriptors = _invoke(
            "skills.agent_tools",
            payload,
        )["tools"]
        result: list[Tool] = []
        for descriptor in descriptors:
            operation = descriptor["operation"]
            base_payload = descriptor.get("base_payload", {})
            name = descriptor["name"]
            result_text_field = descriptor.get("result_text_field")

            async def invoke_skill_tool(
                _operation: str = operation,
                _base: dict[str, Any] = base_payload,
                _name: str = name,
                _text_field: Optional[str] = result_text_field,
                **arguments: Any,
            ) -> str:
                response = _invoke(_operation, {**_base, **arguments})
                if _text_field is not None:
                    return str(response.get(_text_field, ""))
                return json.dumps(
                    response, ensure_ascii=False, separators=(",", ":")
                )

            result.append(
                tool(
                    name=name,
                    description=descriptor["description"],
                    read_only=descriptor.get("read_only", False),
                    mutates=descriptor.get("mutates", False),
                    parallel_safe=descriptor.get("parallel_safe", False),
                )(invoke_skill_tool)
            )
            result[-1].parameters_schema = descriptor["parameters"]
        return result


SkillRegistry = SkillCatalog
