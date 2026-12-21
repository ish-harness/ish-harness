import copy
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_headless_run as check  # noqa: E402

RESULT = {
    "answer": "stub answer",
    "stop_reason": "end_turn",
    "turns": 2,
    "usage": {"prompt_tokens": 20, "completion_tokens": 4, "reasoning_tokens": 0, "total_tokens": 24, "cost_usd": 0.0},
    "tool_calls": 1,
    "exit_status": 0,
    "version": "0.2.1",
    "duration_ms": 12,
}

TRAJECTORY = {
    "schema_version": "ATIF-v1.6",
    "session_id": "s1",
    "agent": {"name": "ish", "version": "0.2.1", "model_name": "stub-model"},
    "steps": [
        {"step_id": 1, "timestamp": "2026-12-21T10:00:00.000Z", "source": "user", "message": "run it"},
        {
            "step_id": 2,
            "timestamp": "2026-12-21T10:00:01.000Z",
            "source": "agent",
            "model_name": "stub-model",
            "message": "",
            "tool_calls": [{"tool_call_id": "c1", "function_name": "bash", "arguments": {"command": "echo hi"}}],
            "observation": {"results": [{"source_call_id": "c1", "content": "hi\n"}]},
            "metrics": {"prompt_tokens": 10, "completion_tokens": 2},
        },
        {
            "step_id": 3,
            "timestamp": "2026-12-21T10:00:02.000Z",
            "source": "agent",
            "model_name": "stub-model",
            "message": "stub answer",
            "metrics": {"prompt_tokens": 10, "completion_tokens": 2},
        },
    ],
    "final_metrics": {
        "total_prompt_tokens": 20,
        "total_completion_tokens": 4,
        "total_cost_usd": 0.0,
        "total_steps": 3,
        "extra": {"stop_reason": "end_turn", "tool_calls": 1},
    },
}


def traj():
    return copy.deepcopy(TRAJECTORY)


class ResultTest(unittest.TestCase):
    def test_good_result(self):
        self.assertEqual(check.check_result(RESULT, "stub answer", "r"), [])

    def test_bad_results(self):
        for key, value in [("answer", "other"), ("stop_reason", "max_turns"), ("turns", 0), ("exit_status", 3), ("tool_calls", 0)]:
            bad = dict(RESULT, **{key: value})
            self.assertTrue(check.check_result(bad, "stub answer", "r"), key)
        bad = dict(RESULT, usage={"prompt_tokens": 1})
        self.assertTrue(check.check_result(bad, "stub answer", "r"))
        self.assertTrue(check.check_result([], "stub answer", "r"))


class AtifTest(unittest.TestCase):
    def test_good_trajectory(self):
        self.assertEqual(check.check_atif(TRAJECTORY), [])
        self.assertEqual(check.check_trajectory_content(TRAJECTORY, "stub answer", "bash", "hi"), [])

    def test_structure_failures(self):
        def mutate(fn):
            doc = traj()
            fn(doc)
            return check.check_atif(doc)

        self.assertTrue(mutate(lambda d: d.update(schema_version="ATIF-v1.4")))
        self.assertTrue(mutate(lambda d: d["steps"][1].update(step_id=5)))
        self.assertTrue(mutate(lambda d: d["steps"][0].update(source="agent")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["observation"]["results"][0].update(source_call_id="nope")))
        self.assertTrue(mutate(lambda d: d["steps"][1].pop("observation")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["tool_calls"][0].update(arguments="x")))
        self.assertTrue(mutate(lambda d: d.pop("final_metrics")))
        self.assertTrue(mutate(lambda d: d["final_metrics"].update(total_steps=2)))
        self.assertTrue(mutate(lambda d: d.update(steps=[])))
        self.assertTrue(mutate(lambda d: d["steps"][2].update(timestamp="noon")))

    def test_content_failures(self):
        doc = traj()
        self.assertTrue(check.check_trajectory_content(doc, "stub answer", "read", "hi"))
        self.assertTrue(check.check_trajectory_content(doc, "stub answer", "bash", "bye"))
        self.assertTrue(check.check_trajectory_content(doc, "different", "bash", "hi"))


class CliTest(unittest.TestCase):
    def run_main(self, result=RESULT, trajectory=TRAJECTORY, exit_code=0, stdout_lines=None):
        with tempfile.TemporaryDirectory() as tmp:
            logs = os.path.join(tmp, "logs")
            os.mkdir(logs)
            line = json.dumps(result)
            with open(os.path.join(tmp, "stdout.json"), "w") as f:
                f.write("\n".join(stdout_lines) if stdout_lines is not None else line + "\n")
            with open(os.path.join(logs, "result.json"), "w") as f:
                f.write(line + "\n")
            with open(os.path.join(logs, "trajectory.json"), "w") as f:
                json.dump(trajectory, f)
            return check.main([
                "--stdout", os.path.join(tmp, "stdout.json"), "--log-dir", logs,
                "--trajectory", os.path.join(logs, "trajectory.json"),
                "--answer", "stub answer", "--tool", "bash", "--tool-output", "hi",
                "--exit-code", str(exit_code),
            ])

    def test_pass(self):
        self.assertEqual(self.run_main(), 0)

    def test_failures(self):
        self.assertEqual(self.run_main(exit_code=3), 1)
        self.assertEqual(self.run_main(result=dict(RESULT, answer="x")), 1)
        bad = traj()
        bad["steps"][1]["observation"]["results"][0]["content"] = "zzz"
        self.assertEqual(self.run_main(trajectory=bad), 1)
        self.assertEqual(self.run_main(stdout_lines=["{}", "{}"]), 1)


if __name__ == "__main__":
    unittest.main()
