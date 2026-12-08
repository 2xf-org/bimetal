// Tax amounts of `money`, whose types this package imports instead of
// declaring its own, on the Node.js addon.

import assert from "node:assert/strict";
import { it } from "node:test";

import { add, type Money } from "money";
import { TaxError, apply, type Rate } from "tax";

const VAT: Rate = { name: "VAT", percent: 20, source: { law: "VAT Act", sections: [1, 2] } };

it("returns amounts of money", () => {
  const amount: Money = add({ cents: 400n, currency: "eur" }, { cents: 600n, currency: "eur" });
  const taxed = apply(amount, VAT);
  assert.deepEqual(taxed, { net: amount, tax: { cents: 200n, currency: "eur" }, gross: { cents: 1200n, currency: "eur" } });
});

it("raises its own error", () => {
  assert.throws(
    () => apply({ cents: 1n, currency: "usd" }, { ...VAT, percent: 101 }),
    (error: unknown) => error instanceof TaxError && error.code === "invalid_rate",
  );
});
