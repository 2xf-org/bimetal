// Add amounts through the generated npm package, which `tax` and `invoices`
// import their amounts from. `tsc` also checks this file against the generated
// declarations.

import assert from "node:assert/strict";
import { it } from "node:test";

import { Currency, MoneyError, add } from "money";

it("adds amounts of one currency", () => {
  const total = add({ cents: 150n, currency: Currency.Eur }, { cents: 250n, currency: Currency.Eur });
  assert.deepEqual(total, { cents: 400n, currency: "eur" });
});

it("refuses to add two currencies", () => {
  assert.throws(
    () => add({ cents: 1n, currency: "eur" }, { cents: 1n, currency: "usd" }),
    (error: unknown) => error instanceof MoneyError && error.code === "currency_mismatch",
  );
});
