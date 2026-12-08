//! Amounts of money, which `tax` and `invoices` take and return in their own
//! APIs. Their packages import these models and this error from this
//! application's packages instead of generating them again.

use bimetal::Model;
use serde::{Deserialize, Serialize};

/// A currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Model)]
#[serde(rename_all = "snake_case")]
pub enum Currency {
    Eur,
    Usd,
}

/// An amount in cents of a currency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Model)]
pub struct Money {
    pub cents: i64,
    pub currency: Currency,
}

/// A change to a price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Model)]
#[serde(rename_all = "snake_case")]
pub enum Adjustment {
    /// Take an amount off.
    Discount(Money),
    /// Take a percentage off, rounding the price down.
    Percent(u32),
    /// Charge nothing.
    Waived,
}

/// Why amounts could not be combined.
#[derive(Debug, thiserror::Error, bimetal::Error)]
pub enum MoneyError {
    #[error("cannot combine {left:?} with {right:?}")]
    CurrencyMismatch { left: Currency, right: Currency },
    #[error("the amount is too large")]
    Overflow,
}

impl Money {
    /// Return this amount plus `other`.
    pub fn plus(self, other: Self) -> Result<Self, MoneyError> {
        if self.currency != other.currency {
            return Err(MoneyError::CurrencyMismatch {
                left: self.currency,
                right: other.currency,
            });
        }
        let cents = self
            .cents
            .checked_add(other.cents)
            .ok_or(MoneyError::Overflow)?;
        Ok(Self { cents, ..self })
    }

    /// Return this amount after `adjustment`.
    pub fn adjusted(self, adjustment: &Adjustment) -> Result<Self, MoneyError> {
        let cents = match adjustment {
            Adjustment::Discount(discount) => {
                let negated = Self {
                    cents: discount.cents.checked_neg().ok_or(MoneyError::Overflow)?,
                    ..*discount
                };
                return self.plus(negated);
            }
            Adjustment::Percent(percent) => self
                .cents
                .checked_mul(100 - i64::from((*percent).min(100)))
                .ok_or(MoneyError::Overflow)?
                .div_euclid(100),
            Adjustment::Waived => 0,
        };
        Ok(Self { cents, ..self })
    }
}

/// The sum of `left` and `right`.
#[bimetal::export]
pub fn add(left: Money, right: Money) -> Result<Money, MoneyError> {
    left.plus(right)
}
