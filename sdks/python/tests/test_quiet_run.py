"""An ordinary run, stream and session, read to their end, closed unread and left early, warn of nothing."""

from __future__ import annotations

import subprocess
import sys

CHILD = """
from ish import Agent, types

agent = Agent(model_handler=lambda request, chunks: types.ModelResponse(content="done"))
agent.run("x")


def read_to_end(stream):
    assert list(stream)
    stream.result()
    stream.close()


def left_early(stream):
    for _event in stream:
        break
    stream.close()


def closed_unread(stream):
    stream.close()


for turn in (read_to_end, left_early, closed_unread):
    turn(agent.stream("x"))
    with agent.start_session() as session:
        turn(session.prompt("x"))
print("quiet run child ok")
"""


def test_ordinary_runs_streams_and_sessions_print_no_warning():
    # a child process, so that all of standard error is read, the library's own lines too
    child = subprocess.run([sys.executable, "-c", CHILD], capture_output=True, text=True, timeout=120)
    assert child.returncode == 0 and "quiet run child ok" in child.stdout, child.stdout + child.stderr
    assert "ish: warning" not in child.stderr, child.stderr
