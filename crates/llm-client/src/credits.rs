//! AI Hub billing. Prices are in credits; amounts are kept as integer units of 1/10,000 credit
//! so every price is exact.

use std::fmt;

/// Units per credit.
pub const UNITS_PER_CREDIT: u64 = 10_000;
/// New (uncached) input token: 0.001 credit.
pub const NEW_INPUT_TOKEN_UNITS: u64 = 10;
/// Cached input token: 0.0001 credit.
pub const CACHED_INPUT_TOKEN_UNITS: u64 = 1;
/// Output token, thinking included: 0.03 credit.
pub const OUTPUT_TOKEN_UNITS: u64 = 300;
/// One input image: 30 credits.
pub const IMAGE_UNITS: u64 = 30 * UNITS_PER_CREDIT;
/// Provider daily limit per key: 10,000 credits, reset every day.
pub const PROVIDER_DAILY_LIMIT: Credits = Credits(10_000 * UNITS_PER_CREDIT);

/// An amount of credits, in units of 1/10,000 credit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Credits(pub u64);

impl Credits {
    pub const ZERO: Self = Self(0);

    pub fn units(self) -> u64 {
        self.0
    }

    pub fn saturating_add(self, other: Self) -> Self {
        Self(self.0.saturating_add(other.0))
    }

    pub fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }

    /// Parses a non-negative decimal credit amount such as `9876.5` or `10000`.
    /// Digits past the 4th decimal are dropped (rounds down, which is the safe side for a
    /// remaining balance).
    pub fn parse_decimal(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (whole, frac) = raw.split_once('.').unwrap_or((raw, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if whole.is_empty() || !all_digits(whole) || !all_digits(frac) {
            return None;
        }
        let frac4: String = frac.chars().chain("0000".chars()).take(4).collect();
        let whole: u64 = whole.parse().ok()?;
        let frac4: u64 = frac4.parse().ok()?;
        whole
            .checked_mul(UNITS_PER_CREDIT)?
            .checked_add(frac4)
            .map(Self)
    }
}

impl fmt::Display for Credits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{:04}",
            self.0 / UNITS_PER_CREDIT,
            self.0 % UNITS_PER_CREDIT
        )
    }
}

/// Credits for one call.
pub fn credits_for(new_input: u64, cached_input: u64, output: u64, images: u64) -> Credits {
    let parts = [
        new_input.saturating_mul(NEW_INPUT_TOKEN_UNITS),
        cached_input.saturating_mul(CACHED_INPUT_TOKEN_UNITS),
        output.saturating_mul(OUTPUT_TOKEN_UNITS),
        images.saturating_mul(IMAGE_UNITS),
    ];
    Credits(parts.into_iter().fold(0, u64::saturating_add))
}
