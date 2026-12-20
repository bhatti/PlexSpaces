# SPDX-License-Identifier: AGPL-3.0-or-later
"""Tests of summarize_matrix.py: the row of the requested VU step is taken, a gap is `n/a`."""
import tempfile
import unittest
from pathlib import Path

import summarize_matrix as sm

REPORT = """# ask on x

## Latency of one request

| actor | VUs | req/s | p50 | p99 |
|---|---|---|---|---|
| regular | 1 | 100 | 10µs | 90µs |
| regular | 10 | 900 | 12µs | 99µs |

## Resource footprint

| actor | VUs | RSS max | CPU per request |
|---|---|---|---|
| regular | 1 | 50 MB | 7µs |
| regular | 10 | 60 MB | 8µs |
"""


class SummarizeMatrix(unittest.TestCase):
    def test_takes_the_requested_vu_row_and_marks_a_missing_run(self):
        with tempfile.TemporaryDirectory() as run:
            Path(run, "report.md").write_text(REPORT)
            table = sm.summarize("10", [("a", run), ("b", run + "/missing")])
        lines = table.splitlines()
        self.assertEqual(lines[2], "| a | 900 | 12µs | 99µs | 60 MB | 8µs |")
        self.assertEqual(lines[3], "| b | n/a | n/a | n/a | n/a | n/a |")

    def test_a_step_the_run_did_not_have_is_not_a_zero(self):
        with tempfile.TemporaryDirectory() as run:
            Path(run, "report.md").write_text(REPORT)
            table = sm.summarize("1000", [("a", run)])
        self.assertEqual(table.splitlines()[2], "| a | n/a | n/a | n/a | n/a | n/a |")


if __name__ == "__main__":
    unittest.main()
