#!/usr/bin/env python3
"""No workflow or action pastes an output, an input or a ref into the text of a `run:` script: `${{ }}` is replaced before the
shell reads the script, so such a value would be run as part of it. It is passed through `env:` and read as a variable.

    python3 -m unittest -v scripts/test_workflow_run_expressions.py
"""

from __future__ import annotations

import pathlib
import re
import unittest

GITHUB = pathlib.Path(__file__).resolve().parents[1] / ".github"
RUN = re.compile(r"^(\s*(?:- +)?)run:(?:\s+(.*))?$")
EXPRESSION = re.compile(r"\$\{\{(.*?)\}\}", re.DOTALL)
# What a step, a job, a caller, a branch name or an event's sender chooses.
CHOSEN = re.compile(r"\boutputs\b|\binputs\b|\b(?:ref|ref_name|head_ref|base_ref)\b|\bgithub\.event\b")


def run_scripts(text: str) -> list[tuple[int, str]]:
    """(line, script) of every `run:`: the rest of its line and the lines indented under the key."""
    lines = text.split("\n")
    scripts = []
    index = 0
    while index < len(lines):
        found = RUN.match(lines[index])
        end = index + 1
        if found:
            column = len(found.group(1))
            while end < len(lines) and (not lines[end].strip() or len(lines[end]) - len(lines[end].lstrip()) > column):
                end += 1
            scripts.append((index + 1, "\n".join([found.group(2) or "", *lines[index + 1:end]])))
        index = end
    return scripts


def pasted(text: str) -> list[tuple[int, str]]:
    return [(line, expression.strip()) for line, script in run_scripts(text) for expression in EXPRESSION.findall(script)
            if CHOSEN.search(expression)]


class RunExpressionsTest(unittest.TestCase):
    def test_no_run_script_holds_an_output_an_input_or_a_ref(self):
        files = sorted([*GITHUB.glob("workflows/*.yml"), *GITHUB.glob("workflows/*.yaml"), *GITHUB.glob("actions/**/action.y*ml")])
        self.assertTrue(files)
        found = [f"{path.relative_to(GITHUB.parent)}: the run: at line {line} holds ${{{{ {expression} }}}}"
                 for path in files for line, expression in pasted(path.read_text(encoding="utf-8"))]
        self.assertEqual(found, [], "pass these through env:")

    def test_the_check_finds_them_in_both_forms_and_leaves_env_alone(self):
        for name in ("steps.a.outputs.b", "needs.a.outputs.b", "inputs.a", "github.event.inputs.a", "github.ref", "github.ref_name",
                     "github.head_ref", "github.event.pull_request.title", "fromJSON(needs.a.outputs.b).c"):
            expression = "${{ " + name + " }}"
            with self.subTest(name):
                self.assertEqual(pasted(f"      - run: echo {expression}\n"), [(1, name)])
                self.assertEqual(pasted(f"        run: |\n          set -e\n\n          echo '{expression}'\n"), [(1, name)])
                self.assertEqual(pasted(f"        env:\n          A: {expression}\n        run: |\n          echo \"$A\"\n"), [])
        self.assertEqual(pasted("      - run: echo ${{ matrix.platform }} ${{ runner.temp }} ${{ needs.a.result }}\n"), [])
        self.assertEqual(pasted("      - run: true\n        if: inputs.a\n        with:\n          a: ${{ inputs.a }}\n"), [])


if __name__ == "__main__":
    unittest.main()
