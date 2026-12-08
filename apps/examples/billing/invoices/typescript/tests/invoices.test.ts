// Issue invoices whose amounts, rates and errors come from the npm packages of
// `money` and `tax`, which this package names as peer dependencies.

import assert from "node:assert/strict";
import { it } from "node:test";

import { InvoiceError, issue, subtotal, taxed, type Line } from "invoices";
import { MoneyError, add, type Money } from "money";
import { TaxError, apply, type Rate } from "tax";

const VAT: Rate = { name: "VAT", percent: 20, source: { law: "VAT Act", sections: [1, 2] } };

function euros(cents: bigint): Money {
  return { cents, currency: "eur" };
}

const LINES: Line[] = [
  { description: "Design", price: euros(10_000n), adjustment: { percent: 10 } },
  { description: "Travel", price: euros(2_000n), adjustment: { discount: euros(500n) } },
  { description: "Coffee", price: euros(300n), adjustment: "waived" },
  { description: "Hosting", price: euros(1_000n), adjustment: null },
];

it("issues an invoice of the other packages' types", () => {
  const invoice = issue(LINES, VAT);
  assert.deepEqual(invoice.lines, LINES);
  assert.deepEqual(invoice.rate, VAT);
  assert.deepEqual(invoice.total, { net: euros(11_500n), tax: euros(2_300n), gross: euros(13_800n) });
});

it("takes what the other packages return", () => {
  const amount = add(euros(100n), euros(200n));
  assert.deepEqual(taxed(amount, VAT), apply(amount, VAT));
});

it("raises the errors of the other packages", () => {
  const dollars: Line = { description: "Import", price: { cents: 1n, currency: "usd" }, adjustment: null };
  assert.throws(
    () => subtotal([LINES[0]!, dollars]),
    (error: unknown) => error instanceof MoneyError && error.code === "currency_mismatch",
  );
  assert.throws(
    () => taxed(euros(1n), { ...VAT, percent: 101 }),
    (error: unknown) => error instanceof TaxError && error.code === "invalid_rate",
  );
});

it("raises its own error", () => {
  assert.throws(
    () => issue([], VAT),
    (error: unknown) => error instanceof InvoiceError && error.code === "empty",
  );
});
