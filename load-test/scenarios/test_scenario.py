# SPDX-License-Identifier: AGPL-3.0-or-later
"""Tests of scenario.py. Run: python3 -I load-test/scenarios/test_scenario.py

Each test writes scenario files into a temporary directory and points scenario.HERE at it, so the
tests exercise the same load() and resolve() code paths run.sh uses.
"""
import contextlib
import importlib.util
import io
import pathlib
import sys
import tempfile
import unittest

SPEC = importlib.util.spec_from_file_location("scenario", pathlib.Path(__file__).resolve().parent / "scenario.py")
scenario = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(scenario)

ECHO = "kind: echo\nop: ask\nactor: regular\nvus: 10\nduration: 15s\n"


class ScenarioTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        self.original = scenario.HERE
        scenario.HERE = pathlib.Path(self.dir.name)
        self.addCleanup(setattr, scenario, "HERE", self.original)

    def write(self, name, body):
        (scenario.HERE / f"{name}.yaml").write_text(body)

    def load(self, name, lang="rust-embedded"):
        return scenario.load(name, lang)

    def rejected(self, name, lang="rust-embedded"):
        """The stderr message of a scenario that load() refuses."""
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as stop:
            self.load(name, lang)
        self.assertEqual(stop.exception.code, 2)
        return err.getvalue()

    def test_child_inherits_and_overrides_by_whole_value(self):
        self.write("base-echo", ECHO)
        self.write("child", "extends: base-echo\nvus: 100\n")
        out = self.load("child")
        self.assertEqual(out["MODE"], "echo")
        self.assertEqual(out["VUS"], "100")
        self.assertEqual(out["DURATION"], "15s")

    def test_comma_lists_are_replaced_not_merged(self):
        self.write("base-echo", ECHO.replace("vus: 10", "vus: 1,10,50"))
        self.write("child", "extends: base-echo\nvus: 7,8\n")
        self.assertEqual(self.load("child")["VUS"], "7,8")

    def test_chain_of_extends(self):
        self.write("base-a", ECHO)
        self.write("base-b", "extends: base-a\nduration: 30s\n")
        self.write("leaf", "extends: base-b\nvus: 3\n")
        out = self.load("leaf")
        self.assertEqual((out["DURATION"], out["VUS"], out["MODE"]), ("30s", "3", "echo"))

    def test_cycle_is_rejected_with_the_cycle_named(self):
        self.write("a", "extends: b\n")
        self.write("b", "extends: a\n")
        self.assertIn("a -> b -> a", self.rejected("a"))

    def test_unknown_parent_names_the_child_file(self):
        self.write("child", "extends: missing\n" + ECHO)
        message = self.rejected("child")
        self.assertIn("child.yaml", message)
        self.assertIn("missing", message)

    def test_chain_deeper_than_the_limit_is_rejected(self):
        self.write("n0", ECHO)
        for i in range(1, scenario.MAX_EXTENDS_DEPTH + 3):
            self.write(f"n{i}", f"extends: n{i - 1}\n")
        self.assertIn("deeper than", self.rejected(f"n{scenario.MAX_EXTENDS_DEPTH + 2}"))

    def test_base_scenarios_cannot_run_and_are_not_listed(self):
        self.write("base-echo", ECHO)
        self.write("child", "extends: base-echo\n")
        self.assertIn("cannot be run", self.rejected("base-echo"))
        self.assertEqual(scenario.names(), ["child"])

    def test_unknown_key_is_rejected_with_its_line(self):
        self.write("bad", ECHO + "bogus: 1\n")
        self.assertIn("bad.yaml:6: unknown key `bogus`", self.rejected("bad"))

    def test_unknown_scenario_lists_the_available_ones(self):
        self.write("one", ECHO)
        self.assertIn("available: one", self.rejected("nope"))

    def test_langs_gate_applies_through_extends(self):
        self.write("base-embedded", ECHO + "langs: rust-embedded\n")
        self.write("child", "extends: base-embedded\n")
        self.assertIn("runs only on ['rust-embedded']", self.rejected("child", "go"))

    def test_duration_is_validated(self):
        for bad in ("30", "0s", "1d", "fast", "1.5m"):
            self.write("bad", ECHO.replace("15s", bad))
            self.assertIn("duration", self.rejected("bad"), bad)
        for good in ("30s", "2m", "1h"):
            self.write("ok", ECHO.replace("15s", good))
            self.assertEqual(self.load("ok")["DURATION"], good)

    def test_bench_sections_are_validated(self):
        self.write("bad", "kind: bench\nbench_sections: footprint,nonsense\n")
        self.assertIn("bench_sections", self.rejected("bad"))

    def test_group_benchmarks_are_bench_sections(self):
        self.write("grp", "kind: bench\nbench_sections: process-group,elastic-pool,shard-group\n")
        self.assertEqual(self.load("grp")["BENCH_SECTIONS"], "process-group,elastic-pool,shard-group")

    def test_listing_marks_retired_scenarios(self):
        self.write("new", ECHO + "description: current\n")
        self.write("old", ECHO + "description: old one\nretired_by: new\n")
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            scenario.main(["scenario.py", "--list"])
        lines = {line.split()[0]: line for line in out.getvalue().splitlines()}
        self.assertIn("(retired: use new)", lines["old"])
        self.assertNotIn("retired", lines["new"])

    def test_every_shipped_scenario_loads_for_each_language_it_allows(self):
        scenario.HERE = self.original
        for name in scenario.names():
            allowed = scenario.check_list("langs", scenario.resolve(name).get("langs", ",".join(scenario.LANGS)), scenario.LANGS, pathlib.Path(name))
            for lang in allowed:
                scenario.load(name, lang)


if __name__ == "__main__":
    unittest.main()
