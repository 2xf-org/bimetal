"""
Issue invoices whose amounts, rates and errors come from the packages of `money` and `tax`.
"""

from __future__ import annotations

import typing
import unittest

import money
import tax
from invoices import Invoice, InvoiceError, Line, issue, subtotal, taxed

VAT = tax.Rate(name="VAT", percent=20, source={"law": "VAT Act", "sections": [1, 2]})


def euros(cents: int) -> money.Money:
    """
    Return `cents` euro cents.
    """
    return money.Money(cents=cents, currency=money.Currency.Eur)


LINES = [
    Line(description="Design", price=euros(10_000), adjustment=money.AdjustmentPercent(value=10)),
    Line(description="Travel", price=euros(2_000), adjustment=money.AdjustmentDiscount(value=euros(500))),
    Line(description="Coffee", price=euros(300), adjustment=money.AdjustmentWaived()),
    Line(description="Hosting", price=euros(1_000), adjustment=None),
]


class InvoicesTest(unittest.TestCase):
    def test_issues_an_invoice_of_upstream_classes(self) -> None:
        invoice = issue(LINES, VAT)
        self.assertIsInstance(invoice, Invoice)
        self.assertIsInstance(invoice.rate, tax.Rate)
        self.assertIsInstance(invoice.total, tax.Taxed)
        self.assertIsInstance(invoice.total.gross, money.Money)
        self.assertIsInstance(invoice.lines[1].adjustment, money.AdjustmentDiscount)
        self.assertEqual(invoice.lines, LINES)
        self.assertEqual(invoice.rate.source, {"law": "VAT Act", "sections": [1, 2]})
        self.assertEqual(invoice.total.net, euros(9_000 + 1_500 + 1_000))
        self.assertEqual(invoice.total.gross, euros(13_800))

    def test_takes_what_the_other_packages_return(self) -> None:
        amount = money.add(euros(100), euros(200))
        self.assertEqual(taxed(amount, VAT), tax.apply(amount, VAT))

    def test_raises_the_errors_of_the_other_packages(self) -> None:
        dollars = Line(description="Import", price=money.Money(cents=1, currency=money.Currency.Usd), adjustment=None)
        with self.assertRaises(money.MoneyError) as mismatch:
            subtotal([LINES[0], dollars])
        self.assertEqual(mismatch.exception.code, "currency_mismatch")
        with self.assertRaises(tax.TaxError) as invalid:
            taxed(euros(1), VAT.model_copy(update={"percent": 101}))
        self.assertEqual(invalid.exception.code, "invalid_rate")

    def test_dumps_the_models_of_other_packages_by_their_rules(self) -> None:
        # A dictionary for a model crosses as Pydantic's dump, in which the
        # JSON value of `tax.Rate` follows Bimetal's rules: bytes are a list.
        rate = typing.cast(tax.Rate, {"name": "VAT", "percent": 20, "source": {"seal": b"\x01\x02"}})
        lines = typing.cast(list[Line], [line.model_dump() for line in LINES])
        invoice = issue(lines, rate)
        self.assertEqual(invoice.rate.source, {"seal": [1, 2]})
        self.assertEqual(invoice.lines, LINES)

    def test_raises_its_own_error(self) -> None:
        with self.assertRaises(InvoiceError) as raised:
            issue([], VAT)
        self.assertEqual(raised.exception.code, "empty")


if __name__ == "__main__":
    unittest.main()
