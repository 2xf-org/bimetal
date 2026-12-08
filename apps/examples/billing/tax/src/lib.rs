//! Sales tax on amounts of `money`, whose models this application's packages
//! import from that application's.

use bimetal::Model;
use money::Money;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tax rate, with what the tax office publishes about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Model)]
pub struct Rate {
    pub name: String,
    pub percent: u32,
    pub source: Value,
}

/// An amount with its tax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Model)]
pub struct Taxed {
    pub net: Money,
    pub tax: Money,
    pub gross: Money,
}

/// Why an amount could not be taxed.
#[derive(Debug, thiserror::Error, bimetal::Error)]
pub enum TaxError {
    #[error("{percent}% is more than the whole amount")]
    InvalidRate { percent: u32 },
    #[error("the tax is too large")]
    Overflow,
}

/// Tax `amount` at `rate`, rounding the tax down.
#[bimetal::export]
pub fn apply(amount: Money, rate: Rate) -> Result<Taxed, TaxError> {
    if rate.percent > 100 {
        return Err(TaxError::InvalidRate {
            percent: rate.percent,
        });
    }
    let cents = amount
        .cents
        .checked_mul(i64::from(rate.percent))
        .ok_or(TaxError::Overflow)?
        .div_euclid(100);
    let tax = Money { cents, ..amount };
    let gross = amount.plus(tax).map_err(|_| TaxError::Overflow)?;
    Ok(Taxed {
        net: amount,
        tax,
        gross,
    })
}
