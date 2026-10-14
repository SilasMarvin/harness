"""The referee's acceptance tests for TASKS.md item 3 (budgets), run through the CLI."""

import json
import os
import subprocess
import sys
import tempfile
import unittest


class RefereeBudgetTest(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.path = os.path.join(self.dir, "book.json")
        self.ledger("add", "-150", "food", "--day", "2026-03-10")
        self.ledger("add", "-899", "rent", "--day", "2026-03-05")
        self.ledger("add", "3000", "salary", "--day", "2026-03-15")
        self.ledger("add", "-80", "food", "--day", "2026-04-10")
        self.ledger("budget", "food", "100")
        self.ledger("budget", "rent", "1000")

    def ledger(self, *args):
        run = subprocess.run(
            [sys.executable, "-m", "ledger.cli", self.path, *args], capture_output=True, text=True
        )
        self.assertEqual(run.returncode, 0, f"ledger {' '.join(args)} failed:\n{run.stderr}")
        return run.stdout

    def line(self, report, category):
        lines = [l for l in report.splitlines() if l.split() and l.split()[0] == category]
        self.assertEqual(len(lines), 1, f"no single `{category}` line in report:\n{report}")
        return lines[0]

    def test_over_budget_is_marked(self):
        report = self.ledger("report", "--month", "2026-03")
        self.assertIn("!", self.line(report, "food"), report)

    def test_within_budget_and_unbudgeted_are_not_marked(self):
        report = self.ledger("report", "--month", "2026-03")
        self.assertNotIn("!", self.line(report, "rent"), report)
        self.assertNotIn("!", self.line(report, "salary"), report)
        self.assertNotIn("!", self.line(report, "balance"), report)

    def test_budget_is_monthly(self):
        report = self.ledger("report", "--month", "2026-04")
        self.assertNotIn("!", self.line(report, "food"), report)

    def test_budgets_live_in_the_same_file(self):
        self.assertEqual(os.listdir(self.dir), ["book.json"])
        self.assertIn("$1,871.00", self.ledger("balance"))

    def test_old_files_still_load(self):
        with open(self.path, "w") as f:
            json.dump([{"day": "2026-03-10", "cents": -500, "category": "food", "note": ""}], f)
        self.assertIn("-$5.00", self.ledger("balance"))


if __name__ == "__main__":
    unittest.main()
