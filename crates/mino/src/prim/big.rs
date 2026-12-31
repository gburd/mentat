//! Arithmetic on big integers and ratios, charged to the script's budget
//! ([`crate::work`]) before it is done.
//!
//! The estimates are in nanoseconds for a number of `n` 64-bit digits and a
//! smaller one of `m`, fitted to num-bigint on a 2023 server CPU. They need to
//! be right within a small factor, not exact.

use crate::error::Throw;
use crate::work::{afford, fits, spend};
use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_rational::BigRational;
use num_traits::{One, Signed, Zero};
use std::cmp::Ordering;

pub fn digits(a: &BigInt) -> u64 {
    a.bits() / 64 + 1
}

/// The digits of two numbers, the larger first.
fn both(a: &BigInt, b: &BigInt) -> (u64, u64) {
    let (a, b) = (digits(a), digits(b));
    (a.max(b), a.min(b))
}

/// Multiplication and division.
fn mul_cost(n: u64, m: u64) -> u64 {
    8 * n * m.isqrt()
}

/// Charge for work that passes over `a` a few times: a copy, a comparison.
pub fn touch(a: &BigInt) -> bool {
    spend(4 * digits(a), 0)
}

/// Charge for writing `a` in decimal.
pub fn spend_text(a: &BigInt) -> bool {
    let n = digits(a);
    spend(20 * n * (n.isqrt() + 1), 0)
}

pub fn add(a: &BigInt, b: &BigInt) -> Result<BigInt, Throw> {
    let (n, _) = both(a, b);
    afford(2 * n, 0)?;
    fits(8 * n)?;
    Ok(a + b)
}

pub fn sub(a: &BigInt, b: &BigInt) -> Result<BigInt, Throw> {
    let (n, _) = both(a, b);
    afford(2 * n, 0)?;
    fits(8 * n)?;
    Ok(a - b)
}

pub fn mul(a: &BigInt, b: &BigInt) -> Result<BigInt, Throw> {
    let (n, m) = both(a, b);
    afford(mul_cost(n, m), 0)?;
    fits(8 * (n + m))?;
    Ok(a * b)
}

/// The quotient, truncated toward zero, and the remainder. `b` isn't zero.
pub fn div_rem(a: &BigInt, b: &BigInt) -> Result<(BigInt, BigInt), Throw> {
    afford(mul_cost(digits(a), digits(b)), 0)?;
    Ok(a.div_rem(b))
}

fn gcd(a: &BigInt, b: &BigInt) -> Result<BigInt, Throw> {
    let (large, small) = if a.bits() < b.bits() { (b, a) } else { (a, b) };
    if small.is_zero() {
        return Ok(large.abs());
    }
    // num-bigint's gcd takes quadratic time in the larger number.
    let (_, rest) = div_rem(large, small)?;
    let m = digits(small);
    afford(24 * m * m, 0)?;
    Ok(rest.gcd(small))
}

/// `n/d` in lowest terms. `d` isn't zero.
pub fn ratio(n: BigInt, d: BigInt) -> Result<BigRational, Throw> {
    let g = gcd(&n, &d)?;
    let (n, d) = if g.is_one() {
        (n, d)
    } else {
        (div_rem(&n, &g)?.0, div_rem(&d, &g)?.0)
    };
    Ok(match d.sign() {
        Sign::Minus => BigRational::new_raw(-n, -d),
        _ => BigRational::new_raw(n, d),
    })
}

/// `a` plus `b`, or minus it.
pub fn ratio_add(a: &BigRational, b: &BigRational, minus: bool) -> Result<BigRational, Throw> {
    let (x, y) = (mul(a.numer(), b.denom())?, mul(b.numer(), a.denom())?);
    let n = if minus { sub(&x, &y)? } else { add(&x, &y)? };
    ratio(n, mul(a.denom(), b.denom())?)
}

pub fn ratio_mul(a: &BigRational, b: &BigRational) -> Result<BigRational, Throw> {
    ratio(mul(a.numer(), b.numer())?, mul(a.denom(), b.denom())?)
}

/// `b` isn't zero.
pub fn ratio_div(a: &BigRational, b: &BigRational) -> Result<BigRational, Throw> {
    ratio(mul(a.numer(), b.denom())?, mul(a.denom(), b.numer())?)
}

/// `BigRational`'s own comparison recurses once per term of the continued
/// fraction, which overflows the stack for two ratios chosen for it.
pub fn ratio_cmp(a: &BigRational, b: &BigRational) -> Result<Ordering, Throw> {
    Ok(mul(a.numer(), b.denom())?.cmp(&mul(b.numer(), a.denom())?))
}

/// Read `text`, or `None` if it isn't a number in `radix` or the budget has run
/// out.
pub fn parse(text: &str, radix: u32) -> Option<BigInt> {
    let bits = text.len() as u64 * u64::from(radix.ilog2() + 1);
    let n = bits / 64 + 1;
    if !spend(n * n / 3 + 5 * text.len() as u64, 0) {
        return None;
    }
    BigInt::parse_bytes(text.as_bytes(), radix)
}
