"""An export that takes a completion callback is bound by the targets themselves: the header parser never offers it as a raw
binding, whatever its name."""
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "generator"))

import spec

HEADER = """
typedef void (*ish_completion_callback)(uint64_t id, const char *name, const char *args, void *user);
char *ish_ffi_new_entry(const char *request, ish_completion_callback notify, void *user);
char *ish_ffi_plain(const char *request);
"""


def test_an_export_with_a_completion_callback_is_not_a_raw_binding():
    _, protos = spec.parse_header(HEADER)
    assert [name for _, name, _ in protos] == ["ish_ffi_plain"]
