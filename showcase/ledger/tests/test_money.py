import unittest

from ledger import Money, parse_money


class MoneyTest(unittest.TestCase):
    def test_parse(self):
        self.assertEqual(parse_money("$1,234.50"), Money(123450))
        self.assertEqual(parse_money("12"), Money(1200))
        self.assertEqual(parse_money("-3.5"), Money(-350))

    def test_format(self):
        self.assertEqual(str(Money(123450)), "$1,234.50")
        self.assertEqual(str(Money(-5)), "-$0.05")

    def test_arithmetic(self):
        self.assertEqual(Money(100) + Money(250) - Money(50), Money(300))


if __name__ == "__main__":
    unittest.main()
