import contextlib
import copy
import io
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
    "schema_version": "ATIF-v1.7",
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

    def with_subagent(self):
        """The trajectory with a `task` call whose result refers to an embedded subagent trajectory."""
        doc = traj()
        doc["steps"][1]["tool_calls"].append({"tool_call_id": "c2", "function_name": "task", "arguments": {"prompt": "look"}})
        doc["steps"][1]["observation"]["results"].append({
            "source_call_id": "c2",
            "content": "found it",
            "subagent_trajectory_ref": [{"trajectory_id": "s1/explorer-c2", "session_id": "s1"}],
        })
        doc["subagent_trajectories"] = [{
            "schema_version": "ATIF-v1.7",
            "session_id": "s1",
            "trajectory_id": "s1/explorer-c2",
            "agent": {"name": "ish", "version": "0.2.1", "model_name": "stub-model"},
            "steps": [
                {"step_id": 1, "timestamp": "2026-12-21T10:00:01.100Z", "source": "user", "message": "look"},
                {"step_id": 2, "timestamp": "2026-12-21T10:00:01.200Z", "source": "agent", "model_name": "stub-model",
                 "message": "found it", "metrics": {"prompt_tokens": 5, "completion_tokens": 1}},
            ],
            "final_metrics": {"total_steps": 2, "extra": {"stop_reason": "end_turn", "subagent_name": "explorer"}},
        }]
        return doc

    def test_subagent_reference_resolves_to_an_embedded_trajectory(self):
        self.assertEqual(check.check_atif(self.with_subagent()), [])

    def test_subagent_reference_failures(self):
        def mutate(fn):
            doc = self.with_subagent()
            fn(doc, doc["steps"][1]["observation"]["results"][1], doc["subagent_trajectories"][0])
            return check.check_atif(doc)

        # A reference holds only the format's keys: an embedded `trajectory` object is not one of them.
        self.assertTrue(mutate(lambda d, result, child: result.update(
            subagent_trajectory_ref=[{"session_id": "s1", "trajectory": child}])))
        # session_id alone does not resolve.
        self.assertTrue(mutate(lambda d, result, child: result.update(subagent_trajectory_ref=[{"session_id": "s1"}])))
        # The id must name an embedded trajectory.
        self.assertTrue(mutate(lambda d, result, child: result.update(subagent_trajectory_ref=[{"trajectory_id": "other"}])))
        self.assertTrue(mutate(lambda d, result, child: d.pop("subagent_trajectories")))
        self.assertTrue(mutate(lambda d, result, child: result.update(subagent_trajectory_ref=[])))
        # An external file reference needs no embedded trajectory.
        self.assertEqual(mutate(lambda d, result, child: (
            result.update(subagent_trajectory_ref=[{"trajectory_path": "sub.json"}]), d.pop("subagent_trajectories"))), [])
        # Embedded trajectories: an id each, unique, and themselves valid.
        self.assertTrue(mutate(lambda d, result, child: child.pop("trajectory_id")))
        self.assertTrue(mutate(lambda d, result, child: d["subagent_trajectories"].append(copy.deepcopy(child))))
        self.assertTrue(mutate(lambda d, result, child: child["steps"][1].update(step_id=7)))
        self.assertTrue(mutate(lambda d, result, child: child.update(parent_call_id="c2")))

    def test_a_finished_run_names_each_subagent_trajectory_by_id_and_by_file(self):
        with tempfile.TemporaryDirectory() as folder:
            doc = self.with_subagent()
            ref = doc["steps"][1]["observation"]["results"][1]["subagent_trajectory_ref"][0]
            ref["trajectory_path"] = "trajectory.json.subagents/1-explorer.json"
            os.mkdir(os.path.join(folder, "trajectory.json.subagents"))
            filed = os.path.join(folder, "trajectory.json.subagents", "1-explorer.json")

            def write(child):
                with open(filed, "w", encoding="utf-8") as handle:
                    json.dump(child, handle)

            write(doc["subagent_trajectories"][0])
            self.assertEqual(check.check_atif(doc, folder), [])
            # The file holds the embedded trajectory, not another one.
            other = copy.deepcopy(doc["subagent_trajectories"][0])
            other["steps"][0]["message"] = "another task"
            write(other)
            self.assertTrue(check.check_atif(doc, folder))
            # The file is there, and is JSON.
            with open(filed, "w", encoding="utf-8") as handle:
                handle.write("{")
            self.assertTrue(check.check_atif(doc, folder))
            os.remove(filed)
            self.assertTrue(check.check_atif(doc, folder))
            write(doc["subagent_trajectories"][0])
            # The path stays below the trajectory file's folder, and the id is embedded.
            for path in (filed, "../1-explorer.json", None):
                broken = copy.deepcopy(doc)
                broken["steps"][1]["observation"]["results"][1]["subagent_trajectory_ref"][0]["trajectory_path"] = path
                self.assertTrue(check.check_atif(broken, folder), path)
            broken = copy.deepcopy(doc)
            broken.pop("subagent_trajectories")
            self.assertTrue(check.check_atif(broken, folder))

    def test_fields_the_format_does_not_define_are_refused(self):
        def mutate(fn):
            doc = traj()
            fn(doc)
            return check.check_atif(doc)

        self.assertTrue(mutate(lambda d: d.update(run_id="r1")))
        self.assertTrue(mutate(lambda d: d["agent"].update(mode="auto")))
        self.assertTrue(mutate(lambda d: d["steps"][1].update(raw_output_path="/tmp/x")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["tool_calls"][0].update(status="completed")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["observation"].update(note="x")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["observation"]["results"][0].update(raw_output_path="/tmp/x")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["metrics"].update(reasoning_tokens=3)))
        self.assertTrue(mutate(lambda d: d["final_metrics"].update(stop_reason="end_turn")))
        # Agent-only fields on a user or system step.
        self.assertTrue(mutate(lambda d: d["steps"][0].update(model_name="stub-model")))
        self.assertTrue(mutate(lambda d: d["steps"][0].update(metrics={"prompt_tokens": 1})))
        # Custom data belongs in `extra`, which every object of the format has.
        self.assertEqual(mutate(lambda d: d["steps"][1].update(extra={"raw_output_path": "/tmp/x"})), [])
        self.assertEqual(mutate(lambda d: d["steps"][1]["observation"]["results"][0].update(extra={"k": 1})), [])
        self.assertTrue(mutate(lambda d: d["steps"][1].update(extra="x")))
        self.assertTrue(mutate(lambda d: d["steps"][1]["metrics"].update(prompt_tokens=1.5)))

    def test_content_failures(self):
        doc = traj()
        self.assertTrue(check.check_trajectory_content(doc, "stub answer", "read", "hi"))
        self.assertTrue(check.check_trajectory_content(doc, "stub answer", "bash", "bye"))
        self.assertTrue(check.check_trajectory_content(doc, "different", "bash", "hi"))

    def test_only_the_tool_result_itself_counts_as_its_output(self):
        for content in ("this", "could not run echo hi", "hi there", "", None, 7):
            doc = traj()
            doc["steps"][1]["observation"]["results"][0]["content"] = content
            self.assertTrue(check.check_trajectory_content(doc, "stub answer", "bash", "hi"), content)

    def test_values_that_are_not_objects_are_reported(self):
        for key, value in [("tool_calls", 7), ("observation", "hi"), ("observation", {"results": 7}),
                           ("observation", {"results": ["hi", None]})]:
            doc = traj()
            doc["steps"][1][key] = value
            self.assertTrue(check.check_trajectory_content(doc, "stub answer", "bash", "hi"), (key, value))

    def test_the_stub_script_prints_what_the_workflow_expects_and_does_not_hold_it(self):
        here = os.path.dirname(os.path.abspath(__file__))
        with open(os.path.join(here, "headless_stub_script.json"), encoding="utf-8") as handle:
            script = handle.read()
        with open(os.path.join(here, "..", ".github", "workflows", "ci.yml"), encoding="utf-8") as handle:
            workflow = handle.read()
        self.assertIn("--tool-output ish-headless-7f3a9c-ran", workflow)
        self.assertIn("printf 'ish-%s-ran\\\\n' headless-7f3a9c", script)
        self.assertNotIn("ish-headless-7f3a9c-ran", script)


class CliTest(unittest.TestCase):
    def run_main(self, result=RESULT, trajectory=TRAJECTORY, exit_code=0, stdout_lines=None, extra_files=None, extra_args=()):
        """extra_files: {relative path under the output folder: text}; stderr.txt is always written and passed as --stderr."""
        with tempfile.TemporaryDirectory() as tmp:
            files = {"stderr.txt": "ish: run finished\n", "logs/ish-code.log": "INFO model call to /v1/chat/completions\n"}
            files.update(extra_files or {})
            for relative, text in files.items():
                path = os.path.join(tmp, relative)
                os.makedirs(os.path.dirname(path), exist_ok=True)
                with open(path, "w") as f:
                    f.write(text)
            extra = [a.replace("{out}", tmp) for a in extra_args]
            logs = os.path.join(tmp, "logs")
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
                *([] if exit_code is None else ["--exit-code", str(exit_code)]), "--stderr", os.path.join(tmp, "stderr.txt"), *extra,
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

    def test_a_result_that_is_not_an_object_fails(self):
        for value in (None, 7, "text", []):
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(self.run_main(result=value), 1, value)
                self.assertEqual(self.run_main(stdout_lines=[json.dumps(value)]), 1, value)

    def test_without_the_option_the_recorded_exit_code_is_checked(self):
        self.assertEqual(self.run_main(exit_code=None, extra_files={"exit-code": "0\n"}), 0)
        for recorded in ({"exit-code": "3\n"}, {"exit-code": ""}, {}):
            with contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(self.run_main(exit_code=None, extra_files=recorded), 1, recorded)



class SecretLeakTest(unittest.TestCase):
    run_main = CliTest.run_main

    def test_clean_run_passes(self):
        self.assertEqual(self.run_main(), 0)
        self.assertEqual(self.run_main(extra_args=["--scan-dir", "{out}"]), 0)

    def assert_leak(self, where, **kwargs):
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(self.run_main(**kwargs), 1)
        self.assertIn("the API key appears in", stderr.getvalue())
        self.assertIn(where, stderr.getvalue())

    def test_a_leaked_key_fails_naming_the_file(self):
        self.assert_leak("ish-code.log", extra_files={"logs/ish-code.log": "DEBUG authorization: Bearer stub-key\n"})
        self.assert_leak("stderr.txt", extra_files={"stderr.txt": "error: key stub-key rejected\n"})
        self.assert_leak(os.path.join("logs", "deep", "dump.bin"), extra_files={"logs/deep/dump.bin": "\x00stub-key\x00"})
        self.assert_leak("stdout.json", result=dict(RESULT, api_key="stub-key"))
        leaky = traj()
        leaky["steps"][0]["message"] = "use key stub-key"
        self.assert_leak("trajectory.json", trajectory=leaky)

    def test_scan_dir_covers_files_outside_the_log_dir(self):
        extra = {"config/settings.json": '{"api_key": "stub-key"}'}
        self.assertEqual(self.run_main(extra_files=extra), 0)  # not searched unless named
        self.assert_leak("settings.json", extra_files=extra, extra_args=["--scan-dir", "{out}"])

    def test_a_custom_secret(self):
        self.assertEqual(self.run_main(extra_args=["--secret", "sk-fake-123"]), 0)
        self.assert_leak("ish-code.log", extra_files={"logs/ish-code.log": "sk-fake-123"}, extra_args=["--secret", "sk-fake-123"])

    def test_a_missing_stderr_capture_fails(self):
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(self.run_main(extra_args=["--stderr", "{out}/nope.txt"]), 1)


if __name__ == "__main__":
    unittest.main()
