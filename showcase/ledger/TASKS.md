# Open tasks

1. Bug: `report --month` drops entries on the first day of the month. A rent payment on
   2026-04-01 does not show in April's report.
2. Feature: `report --csv` prints the report as CSV (`category,amount`), amounts as plain
   decimals (`-899.00`), with the balance as the last row.
3. Feature: budgets. `ledger FILE budget CATEGORY AMOUNT` sets a monthly budget for a category,
   stored in the same file; `report --month` marks categories over budget with `!`.
4. Feature: multiple currencies. Entries may carry a currency (`EUR 12.50`); a conversion table
   in the file converts to USD for balances and reports.
