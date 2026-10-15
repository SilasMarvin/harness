"""ledger CLI: python3 -m ledger.cli FILE {add,balance,report} ..."""

import argparse
import json
from datetime import date

from .book import Book
from .money import Money, parse_money


def load(path: str) -> Book:
    try:
        with open(path) as f:
            rows = json.load(f)
    except FileNotFoundError:
        return Book()
    book = Book()
    for r in rows:
        book.add(date.fromisoformat(r["day"]), Money(r["cents"]), r["category"], r.get("note", ""))
    return book


def save(path: str, book: Book) -> None:
    rows = [
        {"day": e.day.isoformat(), "cents": e.amount.cents, "category": e.category, "note": e.note}
        for e in book.entries
    ]
    with open(path, "w") as f:
        json.dump(rows, f, indent=1)


def main(argv=None) -> None:
    p = argparse.ArgumentParser(prog="ledger")
    p.add_argument("file")
    sub = p.add_subparsers(dest="cmd", required=True)
    a = sub.add_parser("add")
    a.add_argument("amount")
    a.add_argument("category")
    a.add_argument("--day", default=date.today().isoformat())
    a.add_argument("--note", default="")
    sub.add_parser("balance")
    r = sub.add_parser("report")
    r.add_argument("--month", help="YYYY-MM")
    args = p.parse_args(argv)

    book = load(args.file)
    if args.cmd == "add":
        book.add(date.fromisoformat(args.day), parse_money(args.amount), args.category, args.note)
        save(args.file, book)
    elif args.cmd == "balance":
        print(book.balance())
    elif args.cmd == "report":
        if args.month:
            y, m = map(int, args.month.split("-"))
            book = book.month(y, m)
        print(book.report())


if __name__ == "__main__":
    main()
