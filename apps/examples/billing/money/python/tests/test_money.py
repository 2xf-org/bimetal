"""
Add amounts through the generated package, which `tax` and `invoices` import their amounts from.
"""

from __future__ import annotations

import unittest

from money import Currency, Money, MoneyError, add


class MoneyTest(unittest.TestCase):
    def test_adds_amounts_of_one_currency(self) -> None:
        total = add(Money(cents=150, currency=Currency.Eur), Money(cents=250, currency=Currency.Eur))
        self.assertEqual(total, Money(cents=400, currency=Currency.Eur))

    def test_refuses_to_add_two_currencies(self) -> None:
        with self.assertRaises(MoneyError) as raised:
            add(Money(cents=1, currency=Currency.Eur), Money(cents=1, currency=Currency.Usd))
        self.assertEqual(raised.exception.code, "currency_mismatch")


if __name__ == "__main__":
    unittest.main()
