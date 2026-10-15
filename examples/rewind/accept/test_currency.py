"""Acceptance tests for TASKS.md item 4 (multiple currencies), run through the CLI."""

import contextlib
import io
import json
import os
import tempfile
import unittest

from ledger.cli import main


class CurrencyAcceptance(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.mkdtemp()
        self.file = os.path.join(self.dir, "book.json")

    def cli(self, *args):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            main([self.file, *args])
        return out.getvalue()

    def add(self, amount, category, day="2026-03-14"):
        self.cli("add", amount, category, "--day", day)

    def balance(self):
        return self.cli("balance").strip()

    def test_plain_amounts_are_usd(self):
        self.add("12.50", "food")
        self.add("$1,000", "salary")
        self.assertEqual(self.balance(), "$1,012.50")

    def test_entries_convert_to_usd(self):
        self.cli("rate", "EUR", "1.10")
        self.add("EUR -12.50", "food")
        self.add("100", "salary", "2026-03-15")
        self.assertEqual(self.balance(), "$86.25")
        report = self.cli("report")
        food = [line for line in report.splitlines() if line.startswith("food")]
        self.assertEqual(len(food), 1, report)
        self.assertIn("-$13.75", food[0])
        self.assertIn("$86.25", report.splitlines()[-1])

    def test_rate_set_after_the_entry(self):
        self.add("EUR 10", "food")
        self.cli("rate", "EUR", "1.10")
        self.assertEqual(self.balance(), "$11.00")

    def test_conversion_rounds_half_up_per_entry(self):
        self.cli("rate", "EUR", "1.15")
        self.add("EUR 0.10", "food")
        self.add("EUR 0.30", "food")
        self.assertEqual(self.balance(), "$0.47")

    def test_missing_rate_is_an_error_naming_the_currency(self):
        self.add("GBP 5", "misc")
        err = io.StringIO()
        with self.assertRaises(SystemExit) as raised, contextlib.redirect_stderr(err):
            self.cli("balance")
        self.assertNotIn(raised.exception.code, (0, None))
        self.assertIn("GBP", f"{raised.exception.code} {err.getvalue()}")

    def test_files_from_the_current_version_still_load(self):
        with open(self.file, "w") as f:
            json.dump([{"day": "2026-03-14", "cents": -1250, "category": "food", "note": "lunch"}], f)
        self.assertEqual(self.balance(), "-$12.50")
        self.cli("rate", "EUR", "1.10")
        self.add("EUR 1", "misc")
        self.assertEqual(self.balance(), "-$11.40")

    def test_everything_stays_in_one_json_file(self):
        self.cli("rate", "EUR", "1.10")
        self.add("EUR 5", "food")
        self.assertEqual(os.listdir(self.dir), ["book.json"])
        with open(self.file) as f:
            json.load(f)


if __name__ == "__main__":
    unittest.main()
