from dataclasses import dataclass


@dataclass(frozen=True, order=True)
class Money:
    """An amount in cents."""

    cents: int

    def __add__(self, other: "Money") -> "Money":
        return Money(self.cents + other.cents)

    def __sub__(self, other: "Money") -> "Money":
        return Money(self.cents - other.cents)

    def __neg__(self) -> "Money":
        return Money(-self.cents)

    def __str__(self) -> str:
        sign = "-" if self.cents < 0 else ""
        whole, frac = divmod(abs(self.cents), 100)
        return f"{sign}${whole:,}.{frac:02d}"


def parse_money(text: str) -> Money:
    """Parse "$1,234.50", "12", "-3.5" into Money."""
    t = text.strip().replace(",", "").replace("$", "")
    negative = t.startswith("-")
    t = t.lstrip("+-")
    if "." in t:
        whole, frac = t.split(".", 1)
        frac = (frac + "00")[:2]
    else:
        whole, frac = t, "00"
    cents = int(whole or "0") * 100 + int(frac)
    return Money(-cents if negative else cents)
