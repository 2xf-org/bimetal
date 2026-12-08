//! Invoices, whose prices are amounts of `money` and whose totals `tax`
//! computes. This application's packages import the models and errors of
//! both from their packages, so a `Money` from any of the three is the same
//! class.

use bimetal::Model;
use money::{Adjustment, Money, MoneyError};
use serde::{Deserialize, Serialize};
use tax::{Rate, TaxError, Taxed};

/// One thing that an invoice charges for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Model)]
pub struct Line {
    pub description: String,
    pub price: Money,
    pub adjustment: Option<Adjustment>,
}

/// Lines, with the rate that taxes them and what they come to.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Model)]
pub struct Invoice {
    pub lines: Vec<Line>,
    pub rate: Rate,
    pub total: Taxed,
}

/// Why an invoice could not be issued.
#[derive(Debug, thiserror::Error, bimetal::Error)]
pub enum InvoiceError {
    #[error("an invoice needs a line")]
    Empty,
    #[error("{reason}")]
    Rejected { reason: String },
}

/// What `lines` come to before tax, after their adjustments.
#[bimetal::export]
pub fn subtotal(lines: Vec<Line>) -> Result<Money, MoneyError> {
    let mut prices = lines.iter().map(|line| match &line.adjustment {
        Some(adjustment) => line.price.adjusted(adjustment),
        None => Ok(line.price),
    });
    let first = prices.next().unwrap_or(Err(MoneyError::Overflow))?;
    prices.try_fold(first, |total, price| total.plus(price?))
}

/// Tax `amount` at `rate`, as `tax` does.
#[bimetal::export]
pub fn taxed(amount: Money, rate: Rate) -> Result<Taxed, TaxError> {
    tax::apply(amount, rate)
}

/// Issue an invoice for `lines`, taxed at `rate`.
#[bimetal::export]
pub fn issue(lines: Vec<Line>, rate: Rate) -> Result<Invoice, InvoiceError> {
    if lines.is_empty() {
        return Err(InvoiceError::Empty);
    }
    let rejected = |reason: String| InvoiceError::Rejected { reason };
    let subtotal = subtotal(lines.clone()).map_err(|error| rejected(error.to_string()))?;
    let total = tax::apply(subtotal, rate.clone()).map_err(|error| rejected(error.to_string()))?;
    Ok(Invoice { lines, rate, total })
}
