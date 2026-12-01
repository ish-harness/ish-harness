import json
from dataclasses import dataclass, field
from typing import Any, Literal, Optional, Union
from ish import _ish_core
from .interceptors import BaseInterceptor
from .types import LifecycleContext, _BaseTypeMixin


@dataclass(slots=True)
class PermissionRule(_BaseTypeMixin):
    paths: list[str]
    operations: Optional[list[str]] = None
    mode: Optional[Literal["allow", "deny"]] = None


class PermissionsManager:
    __init__ = lambda self, rules=None, default_mode=None: (
        (
            setattr(self, "rules", rules or []),
            setattr(self, "default_mode", default_mode),
        ),
        setattr(
            self,
            "_handle",
            json.loads(
                _ish_core.ish_invoke_json_py(
                    "permissions.create",
                    json.dumps(
                        {
                            "rules": [
                                {
                                    "paths": rule.paths,
                                    "operations": rule.operations,
                                    "mode": rule.mode,
                                }
                                for rule in (rules or [])
                            ],
                            "default_mode": default_mode,
                        },
                        separators=(",", ":"),
                    ),
                )
            )["data"]["handle"],
        ),
        None,
    )[-1]

    def _invoke(self, operation, payload):
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                operation, json.dumps(payload, separators=(",", ":"))
            )
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", f"{operation} failed"))
        return envelope["data"]

    def check(self, operation, target_path):
        return self.explain(operation, target_path)["allowed"]

    def explain(self, operation, target_path):
        return self._invoke(
            "permissions.check",
            {"handle": self._handle, "operation": operation, "path": target_path},
        )

    def check_file_tool(self, tool_name, target_path):
        return self._invoke(
            "permissions.check_file_tool",
            {"handle": self._handle, "tool_name": tool_name, "path": target_path},
        )["allowed"]

    def explain_tool(self, tool_name, target_path):
        return self._invoke(
            "permissions.explain_file_tool",
            {"handle": self._handle, "tool_name": tool_name, "path": target_path},
        )["decision"]

    def close(self):
        self._invoke("permissions.remove", {"handle": self._handle})


class PermissionsInterceptor(BaseInterceptor):
    __init__ = lambda self, permissions: (
        setattr(
            self,
            "manager",
            permissions
            if isinstance(permissions, PermissionsManager)
            else PermissionsManager(rules=permissions),
        ),
        None,
    )[-1]

    async def before_tool(self, context: LifecycleContext) -> None:
        decision = self.manager._invoke(
            "permissions.check_tool_call",
            {
                "handle": self.manager._handle,
                "tool_name": context.entity_name,
                "input_payload": context.input_payload or {},
            },
        )
        if not decision["allowed"]:
            raise PermissionError(decision["message"])


class DataPlanePolicyViolationError(PermissionError):
    def __init__(self, message: str, agent_name: str, source_tool: str):
        super().__init__(message)
        self.agent_name, self.source_tool = (agent_name, source_tool)


class DataPlanePolicyError(RuntimeError):
    pass


class SecurityPolicyError(PermissionError):
    pass


class MissingHandleError(KeyError):
    def __init__(self, message: str, handle: str = ""):
        super().__init__(message)
        self.handle = handle


class AmbiguityError(DataPlanePolicyViolationError):
    def __init__(self, message: str, handle: str = ""):
        super().__init__(message, "agent", handle)
        self.handle = handle


@dataclass(slots=True)
class PolicyDecision(_BaseTypeMixin):
    allowed: bool = True
    reason: str = ""
    sanitized_payload: Optional[str] = None


def _normalize_policy_callback_result(action: str, result: Any) -> dict[str, Any]:
    if hasattr(result, "model_dump") and callable(result.model_dump):
        result = result.model_dump()
    try:
        response = json.loads(
            _ish_core.ish_invoke_json_py(
                "data_policy.normalize_callback_result",
                json.dumps({"action": action, "result": result}),
            )
        )
    except Exception as exc:
        raise DataPlanePolicyError(
            "Could not normalize custom policy callback result"
        ) from exc
    if not response.get("ok"):
        raise DataPlanePolicyError(
            response.get("error", "Invalid custom policy callback result")
        )
    return response["data"]


def _policy_payload_length(payload: Optional[str]) -> int:
    response = json.loads(
        _ish_core.ish_invoke_json_py(
            "data_policy.payload_length",
            json.dumps({"payload": payload}, separators=(",", ":")),
        )
    )
    if not response.get("ok"):
        raise DataPlanePolicyError(response.get("error", "Could not measure policy payload"))
    return int(response["data"]["payload_length"])


@dataclass(slots=True)
class RegisterAccessRule(_BaseTypeMixin):
    agent_pattern: str = "*"
    source_tool_pattern: str = "*"
    target_tool_pattern: str = "*"
    mode: Literal["allow", "deny"] = "allow"


@dataclass(slots=True)
class DataPlanePolicy(_BaseTypeMixin):
    rules: list[RegisterAccessRule] = field(default_factory=list)
    default_mode: Optional[Literal["allow", "deny"]] = None
    mask_secrets: bool = False
    mask_pii: bool = False
    custom_mask_patterns: list[tuple[str, str]] = field(default_factory=list)
    policy_engine: Optional[Any] = None

    def check_access(
        self,
        calling_agent: str,
        source_tool: str,
        payload: Optional[str] = None,
        target_tool: Optional[str] = None,
    ) -> bool:
        if self.policy_engine is not None:
            try:
                result = self.policy_engine(
                    {
                        "calling_agent": calling_agent,
                        "source_tool": source_tool,
                        "target_tool": target_tool,
                        "payload_length": _policy_payload_length(payload),
                    }
                )
                return _normalize_policy_callback_result("authorize", result)["allowed"]
            except Exception:
                return False
        return bool(target_tool) and self.to_native().check_access_with_target(
            calling_agent, target_tool, source_tool
        )

    def sanitize(
        self,
        payload: str,
        calling_agent: Optional[str] = None,
        source_tool: Optional[str] = None,
        target_tool: Optional[str] = None,
    ) -> str:
        if not isinstance(payload, str) or not payload:
            return payload
        if self.policy_engine is not None:
            try:
                result = self.policy_engine(
                    {
                        "action": "sanitize",
                        "calling_agent": calling_agent,
                        "source_tool": source_tool,
                        "target_tool": target_tool,
                        "payload": payload,
                    }
                )
            except Exception as exc:
                raise DataPlanePolicyError(
                    "Custom sanitization callback failed"
                ) from exc
            decision = _normalize_policy_callback_result("sanitize", result)
            if not decision["allowed"]:
                raise DataPlanePolicyViolationError(
                    decision.get("reason") or "Custom policy denied sanitization",
                    calling_agent or "agent",
                    source_tool or "unknown",
                )
            if decision.get("sanitized_payload") is not None:
                return decision["sanitized_payload"]
        return self.to_native().sanitize(payload)

    @classmethod
    def create_strict(
        cls,
        denied_transfers: Optional[list[tuple[str, str]]] = None,
        mask_secrets: bool = True,
        mask_pii: bool = False,
    ) -> "DataPlanePolicy":
        return cls(
            rules=[
                RegisterAccessRule(
                    agent_pattern=ap, source_tool_pattern=tp, mode="deny"
                )
                for ap, tp in denied_transfers or []
            ],
            default_mode="allow",
            mask_secrets=mask_secrets,
            mask_pii=mask_pii,
        )

    def to_native(self):
        rules = [
            (
                r.agent_pattern,
                r.source_tool_pattern,
                getattr(r, "target_tool_pattern", "*") or "*",
                r.mode,
            )
            for r in self.rules
        ]
        options = (self.mask_secrets, self.mask_pii, self.custom_mask_patterns)
        if self.default_mode is None:
            return _ish_core.NativeDataPlanePolicy(
                rules,
                mask_secrets=options[0],
                mask_pii=options[1],
                custom_patterns=options[2],
            )
        return _ish_core.NativeDataPlanePolicy(rules, self.default_mode, *options)


class NetworkPolicy:
    __init__ = lambda self, allowed_domains=None, default_action="deny": (
        (
            setattr(self, "allowed_domains", list(allowed_domains or [])),
            setattr(self, "default_action", default_action),
        ),
        None,
    )[-1]
    def is_allowed(self, host_or_url):
        envelope = json.loads(
            _ish_core.ish_invoke_json_py(
                "security.check_domain",
                json.dumps(
                    {
                        "url": host_or_url,
                        "allowed_domains": self.allowed_domains,
                        "default_allow": self.default_action == "allow",
                    },
                    separators=(",", ":"),
                ),
            )
        )
        if not envelope.get("ok"):
            raise RuntimeError(envelope.get("error", "security.check_domain failed"))
        return envelope["data"]["allowed"]


class SecretMasker:
    __init__ = (
        lambda self, known_secrets=None, session_id=None, tenant_id=None, default_ttl_secs=3600.0: (
            (
                setattr(
                    self,
                    "_native",
                    _ish_core.NativeSecretMasker(
                        list(known_secrets or []),
                        session_id=session_id,
                        tenant_id=tenant_id,
                        # Keep the public 3600-second default intact, but let
                        # Rust's CoreSecretMasker::new supply it when omitted.
                        **(
                            {}
                            if default_ttl_secs == 3600.0
                            else {"default_ttl_secs": default_ttl_secs}
                        ),
                    ),
                ),
                None,
            )[-1]
        )
    )
    session_id = property(lambda self: self._native.session_id)
    tenant_id = property(lambda self: self._native.tenant_id)
    default_ttl_secs = property(lambda self: self._native.default_ttl_secs)
    has_token = lambda self, token: self._native.has_token(token)
    is_valid_token = lambda self, token: self._native.is_valid_token(token)
    revoke_token = lambda self, token: self._native.revoke_token(token)
    register = lambda self, secret, provenance="system": self._native.register(
        secret, provenance
    )
    register_capability = (
        lambda self, secret, provenance="system", calling_principal="*", allowed_targets=None, allowed_argument_paths=None, ttl_secs=None: (
            self._native.register_capability(
                secret,
                provenance,
                calling_principal,
                allowed_targets,
                allowed_argument_paths,
                ttl_secs,
            )
        )
    )

    def resolve_secret_reference(
        self,
        token: str,
        principal: str = "agent",
        target_tool: str = "*",
        argument_path: str = "*",
        policy: Optional[Any] = None,
    ) -> str:
        np = (
            policy.to_native()
            if policy is not None and hasattr(policy, "to_native")
            else policy
            if isinstance(policy, _ish_core.NativeDataPlanePolicy)
            else None
        )
        try:
            return self._native.resolve_secret_reference(
                token, principal, target_tool, argument_path, np
            )
        except Exception as e:
            raise SecurityPolicyError(str(e)) from e

    mask = lambda self, text, provenance="unknown": (
        self._native.mask(text, provenance) if isinstance(text, str) and text else text
    )

    def unmask(
        self,
        val: Any,
        calling_agent: str = "agent",
        target_tool: str = "*",
        policy: Optional[Any] = None,
        argument_path: str = "",
        tool_backend: Optional[Any] = None,
        fail_closed: bool = False,
        _opaque_host_ids: Optional[set[int]] = None,
        _skip_plain_policy_sanitization: bool = False,
    ) -> Any:
        np = (
            policy.to_native()
            if policy is not None and hasattr(policy, "to_native")
            else policy
            if isinstance(policy, _ish_core.NativeDataPlanePolicy)
            else None
        )
        try:
            return self._native.unmask_nested(
                val,
                calling_agent=calling_agent,
                target_tool=target_tool,
                policy=np,
                py_policy=policy,
                opaque_ids=_opaque_host_ids,
                argument_path=argument_path,
                tool_backend=tool_backend,
                fail_closed=fail_closed,
                skip_plain_policy_sanitization=_skip_plain_policy_sanitization,
            )
        except PermissionError as e:
            if "SecurityPolicyError" in str(e):
                raise SecurityPolicyError(str(e)) from e
            raise
