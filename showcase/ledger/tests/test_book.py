import unittest
from datetime import date

from ledger import Book, Money


class BookTest(unittest.TestCase):
    def setUp(self):
        self.book = Book()
        self.book.add(date(2026, 3, 14), Money(-1250), "food", "lunch")
        self.book.add(date(2026, 3, 15), Money(300000), "salary")
        self.book.add(date(2026, 4, 2), Money(-89900), "rent")

    def test_balance(self):
        self.assertEqual(self.book.balance(), Money(208850))

    def test_by_category(self):
        self.assertEqual(self.book.by_category()["rent"], Money(-89900))

    def test_month(self):
        self.assertEqual(len(self.book.month(2026, 3).entries), 2)

    def test_report(self):
        self.assertIn("balance", self.book.report())


if __name__ == "__main__":
    unittest.main()
