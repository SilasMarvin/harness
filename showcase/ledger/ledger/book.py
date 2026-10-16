from dataclasses import dataclass, field
from datetime import date

from .money import Money


@dataclass
class Entry:
    day: date
    amount: Money
    category: str
    note: str = ""


@dataclass
class Book:
    entries: list = field(default_factory=list)

    def add(self, day: date, amount: Money, category: str, note: str = "") -> Entry:
        entry = Entry(day, amount, category, note)
        self.entries.append(entry)
        return entry

    def balance(self) -> Money:
        total = Money(0)
        for e in self.entries:
            total = total + e.amount
        return total

    def by_category(self) -> dict:
        totals = {}
        for e in self.entries:
            totals[e.category] = totals.get(e.category, Money(0)) + e.amount
        return totals

    def month(self, year: int, month: int) -> "Book":
        """Entries in the given calendar month."""
        start = date(year, month, 1)
        end = date(year + month // 12, month % 12 + 1, 1)
        return Book([e for e in self.entries if start < e.day < end])

    def report(self) -> str:
        lines = [f"{cat:<12} {amt}" for cat, amt in sorted(self.by_category().items())]
        lines.append(f"{'balance':<12} {self.balance()}")
        return "\n".join(lines)
