"""
Tax amounts of `money`, whose classes this package imports instead of declaring its own.
"""

from __future__ import annotations

import unittest

import money
from tax import Rate, TaxError, apply

VAT = Rate(name="VAT", percent=20, source={"law": "VAT Act", "sections": [1, 2]})


class TaxTest(unittest.TestCase):
    def test_returns_the_amounts_of_money(self) -> None:
        taxed = apply(money.Money(cents=1000, currency=money.Currency.Eur), VAT)
        self.assertIsInstance(taxed.gross, money.Money)
        self.assertEqual(taxed.tax, money.Money(cents=200, currency=money.Currency.Eur))
        self.assertEqual(taxed.gross.cents, 1200)

    def test_raises_its_own_error(self) -> None:
        with self.assertRaises(TaxError) as raised:
            apply(money.Money(cents=1, currency=money.Currency.Usd), VAT.model_copy(update={"percent": 101}))
        self.assertEqual(raised.exception.code, "invalid_rate")


if __name__ == "__main__":
    unittest.main()
