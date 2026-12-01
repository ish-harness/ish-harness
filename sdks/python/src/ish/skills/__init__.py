from __future__ import annotations
import json


def _tc(fn, hdl=lambda _e: None, exc=BaseException):
    try:
        return fn()
    except exc as e:
        return hdl(e)


from copy import copy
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
        tools: Optional[list[Any]] = None,
        subagents: Optional[list[Any]] = None,
        memory: Optional[list[Any]] = None,
        directory: Optional[Path] = None,
        body: str = "",
        instructions: str = "",
        **kwargs: Any,
    ):
        self.name, self.description, self.content = (
            name,
            description,
            content or body or instructions,
        )
        self.body, self.instructions, self.directory = (
            body or self.content,
            instructions or self.content,
            directory,
        )
        self.tools, self.subagents, self.memory, self.metadata = (
            tools or [],
            subagents or [],
            memory or [],
            kwargs.get("metadata", {}),
        )

    read_content = lambda self: self.instructions or self.body or self.content
    list_references = lambda self: (
        _ish_core.list_skill_subdir_files_py(str(self.directory), "references")
        if self.directory
        else []
    )
    list_scripts = lambda self: (
        _ish_core.list_skill_subdir_files_py(str(self.directory), "scripts")
        if self.directory
        else []
    )
    read_reference = lambda self, rel_path: (
        not self.directory
        and (_ for _ in ()).throw(
            FileNotFoundError(f"Skill '{self.name}' has no directory.")
        ),
        _ish_core.read_skill_reference_py(str(self.directory), self.name, rel_path),
    )[-1]

    @classmethod
    def from_directory(cls, dir_path: Union[str, Path]) -> "Skill":
        p = Path(dir_path).resolve()
        handle = _invoke("skills.create", {})["handle"]
        try:
            result = _invoke("skills.add_search_path", {"handle": handle, "path": str(p)})
            loaded = result.get("loaded", [])
            diagnostics = result.get("diagnostics", [])
            if not loaded:
                message = diagnostics[0][1] if diagnostics else f"No skill found in {p}"
                raise ValueError(message)
            name = loaded[0]
            raw = _invoke("skills.get", {"handle": handle, "name": name, "include_directory": True})
            skills = dict(_invoke("skills.list", {"handle": handle})["skills"])
            return cls(name=name, description=skills.get(name, ""), content=raw.get("content") or "", directory=p)
        finally:
            _invoke("handle.close", {"handle": handle})


@dataclass(frozen=True)
class SkillLoadDiagnostic:
    path: Path
    message: str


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
        self._callables = {}
        self._skills = {}
        self._search_paths = []
        self._load_diagnostics = []
        for path in search_paths or []:
            self.add_search_path(path)

    load_diagnostics = property(lambda self: tuple(self._load_diagnostics))
    clear_load_diagnostics = lambda self: (self._load_diagnostics.clear(), None)[-1]
    _record_load_diagnostic = lambda self, path, error: (
        self._load_diagnostics.append(
            SkillLoadDiagnostic(path=path, message=f"{type(error).__name__}: {error}")
        ),
        None,
    )[-1]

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
        resolved = Path(path).resolve()
        if resolved not in self._search_paths:
            self._search_paths.append(resolved)
        result = _invoke("skills.add_search_path", {"handle": self._handle, "path": str(resolved)})
        loaded = result.get("loaded", [])
        diagnostics = [tuple(item) for item in result.get("diagnostics", [])]
        self._load_diagnostics.extend(
            SkillLoadDiagnostic(path=Path(diagnostic_path), message=message)
            for diagnostic_path, message in diagnostics
        )
        for name in loaded:
            directory = resolved
            try:
                raw = _invoke(
                    "skills.get",
                    {
                        "handle": self._handle,
                        "name": name,
                        "include_directory": True,
                    },
                )
                if not raw.get("directory"):
                    continue
                directory = Path(raw["directory"])
                self._skills[name] = Skill(
                    name=name,
                    description=dict(_invoke("skills.list", {"handle": self._handle})["skills"]).get(name, ""),
                    content=raw.get("content") or "",
                    directory=directory,
                )
            except Exception as error:
                _invoke("skills.remove", {"handle": self._handle, "name": name})
                self._record_load_diagnostic(directory, error)
        return SkillLoadResult(list(loaded), list(diagnostics))

    def remove(self, name: str) -> bool:
        """Remove a skill from the shared Rust catalog and host adapters."""
        removed = _invoke("skills.remove", {"handle": self._handle, "name": name})["removed"]
        self._skills.pop(name, None)
        self._callables.pop(name, None)
        return removed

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
            self._skills[skill_or_name.name] = skill_or_name
            _invoke("skills.register", {"handle": self._handle, "name": skill_or_name.name,
                                         "description": skill_or_name.description, "content": skill_or_name.content})
            return
        name = str(skill_or_name)
        if callable(fn_or_content):
            self._callables[name], self._skills[name] = (
                fn_or_content,
                Skill(
                    name=name, description=description, content=f"Python tool: {name}"
                ),
            )
            _invoke("skills.register", {"handle": self._handle, "name": name,
                                         "description": description, "content": f"Python tool: {name}"})
        else:
            _invoke("skills.register", {"handle": self._handle, "name": name,
                                         "description": description,
                                         "content": str(fn_or_content) if fn_or_content is not None else ""})

    def bind_tool(self, tool_value: Any, skill_name: str) -> Tool:
        """Return a tool copy gated by this catalog's skill activation state."""
        _invoke("async_job.format", {
            "action": "validate_skill_name", "skill_name": skill_name
        })
        if self.get(skill_name) is None:
            raise KeyError(f"Skill '{skill_name}' not found")
        if isinstance(tool_value, Tool):
            bound = copy(tool_value)
        elif callable(tool_value):
            bound = Tool(tool_value)
        else:
            raise TypeError("tool_value must be a Tool or callable")
        bound.requires_skill = skill_name
        return bound

    def _materialize(self, name):
        if name in self._skills:
            return self._skills[name]
        raw = _invoke("skills.get", {"handle": self._handle, "name": name})
        content = raw.get("content")
        if content is None:
            return None
        description = dict(_invoke("skills.list", {"handle": self._handle})["skills"]).get(name, "")
        return Skill(name=name, description=description, content=content)

    get = lambda self, name: self._materialize(name)
    list_skills = lambda self: [s for n, _ in self.list() if (s := self._materialize(n)) is not None]
    get_all = lambda self: [
        fn
        if isinstance(fn, Tool)
        else tool(
            fn, name=n, description=getattr(self.get(n), "description", f"Tool {n}")
        )
        for n, fn in self._callables.items()
    ]
    list = lambda self: [tuple(item) for item in _invoke("skills.list", {"handle": self._handle})["skills"]]

    def search(self, query: str, limit: int = 10) -> list[Skill]:
        return [
            skill
            for name in _invoke("skills.search", {"handle": self._handle, "query": query, "limit": limit})["skills"]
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
        return SkillActivation(**_invoke("skills.activate_stateless", {
            "handle": self._handle,
            "name": name,
            "active_skills": active_skills,
            "max_active": max_active,
        }))

    def activate_current(
        self, name: str, max_active: Optional[int] = None
    ) -> SkillActivation:
        return SkillActivation(**_invoke("skills.activate", {
            "handle": self._handle, "name": name, "max_active": max_active
        }))

    def deactivate_current(self, name: str) -> list[str]:
        return _invoke("skills.deactivate", {"handle": self._handle, "name": name})["active_skills"]

    @property
    def active_skills(self) -> list[str]:
        return _invoke("skills.active", {"handle": self._handle})["active_skills"]

    def agent_tools(self, max_active: Optional[int] = None) -> list[Tool]:
        """Adapt Rust-owned tool descriptors to Python callback tools."""
        descriptors = _invoke(
            "skills.agent_tools",
            {"handle": self._handle, "max_active": max_active},
        )["tools"]
        result: list[Tool] = []
        for descriptor in descriptors:
            operation = descriptor["operation"]
            base_payload = descriptor.get("base_payload", {})
            name = descriptor["name"]

            async def invoke_skill_tool(
                _operation: str = operation,
                _base: dict[str, Any] = base_payload,
                _name: str = name,
                **arguments: Any,
            ) -> str:
                response = _invoke(_operation, {**_base, **arguments})
                if _name == "activate_skill":
                    return str(response.get("content", ""))
                if _name == "search_skills":
                    response = {"skills": response.get("skills", [])}
                elif _name == "read_skill":
                    response = {"content": response.get("content")}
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


def _skill_tool_descriptor(registry: SkillRegistry, name: str) -> dict[str, Any]:
    return next(
        item
        for item in _invoke("skills.agent_tools", {"handle": registry._handle})[
            "tools"
        ]
        if item["name"] == name
    )


def skill_activation_transition(
    active_skills: list[str],
    skill_name: str,
    max_active: Optional[int] = None,
    action: str = "activate",
) -> dict[str, Any]:
    """Apply skill recency and capacity rules through the shared Rust operation."""
    request = json.dumps(
        {
            "action": action,
            "active_skills": active_skills,
            "skill_name": skill_name,
            "max_active": max_active,
        },
        separators=(",", ":"),
    )
    response = json.loads(
        _ish_core.ish_invoke_json_py("skills.activation.transition", request)
    )
    if not response.get("ok"):
        raise ValueError(
            response.get("error", "Rust skill activation transition failed")
        )
    return response["data"]


def create_skill_search_tool(registry: SkillRegistry) -> Tool:
    descriptor = _skill_tool_descriptor(registry, "search_skills")

    @tool(
        name=descriptor["name"],
        description=descriptor["description"],
        read_only=descriptor.get("read_only", True),
        parallel_safe=descriptor.get("parallel_safe", True),
    )
    async def search_skills(query: str, limit: int = 10) -> str:
        return json.dumps(
            _invoke(
                "skills.search",
                {"handle": registry._handle, "query": query, "limit": limit},
            ),
            ensure_ascii=False,
            separators=(",", ":"),
        )

    search_skills.parameters_schema = descriptor["parameters"]
    return search_skills


def create_skill_tool(registry: SkillRegistry, agent: Optional[Any] = None) -> Tool:
    descriptor = _skill_tool_descriptor(registry, "read_skill")

    @tool(
        name=descriptor["name"],
        description=descriptor["description"],
        read_only=descriptor.get("read_only", True),
        parallel_safe=descriptor.get("parallel_safe", True),
    )
    async def read_skill(name: str, file_path: Optional[str] = None) -> str:
        skill = registry.get(name)
        result = _invoke(
            "skills.get",
            {
                "handle": registry._handle,
                "name": name,
                "file_path": file_path,
                "skill_dir": str(skill.directory) if skill and skill.directory else None,
            },
        )
        return json.dumps(result, ensure_ascii=False, separators=(",", ":"))

    read_skill.parameters_schema = descriptor["parameters"]
    return read_skill


def create_activate_skill_tool(
    registry: SkillRegistry, agent: Optional[Any] = None
) -> Tool:
    descriptor = _skill_tool_descriptor(registry, "activate_skill")
    @tool(
        name=descriptor["name"],
        description=descriptor["description"],
        read_only=descriptor.get("read_only", False),
        mutates=descriptor.get("mutates", True),
        parallel_safe=descriptor.get("parallel_safe", False),
    )
    async def activate_skill(name: str) -> str:
        if not (skill := registry.get(name)) or not isinstance(skill, Skill):
            return f"Skill '{name}' not found"
        if agent and hasattr(agent, "mount_skill"):
            agent.mount_skill(skill, include_content=False)
            return skill.read_content()
        return registry.activate_current(name).content

    activate_skill.parameters_schema = descriptor["parameters"]
    return activate_skill
