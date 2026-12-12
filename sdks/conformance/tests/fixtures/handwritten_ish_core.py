"""A hand-written stand-in for the generated `_ish_core` module: no generator banner."""


def ish_invoke_json_py(operation, payload_json):
    return _kernel.call_json(operation, payload_json)
