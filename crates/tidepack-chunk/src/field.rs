//! Arithmetic in the field of integers modulo the Mersenne prime 2^127 − 1.
//!
//! Elements are `u128` values in `[0, P)`. Reductions use masks rather than
//! branches so the same instructions run for every value.

/// `P = 2^127 - 1`.
pub const P: u128 = (1u128 << 127) - 1;

fn reduce(mut value: u128) -> u128 {
    // value is at most 2P, so at most two conditional subtractions are needed.
    for _ in 0..2 {
        let mask = 0u128.wrapping_sub(u128::from(value >= P));
        value = value.wrapping_sub(P & mask);
    }
    value
}

pub fn add_mod_p(left: u128, right: u128) -> u128 {
    reduce(left + right)
}

pub fn sub_mod_p(left: u128, right: u128) -> u128 {
    let borrow = u128::from(left < right);
    let mask = 0u128.wrapping_sub(borrow);
    reduce(left.wrapping_sub(right).wrapping_add(P & mask))
}

/// Multiply two field elements.
///
/// The 256-bit product is formed from four `u64 × u64` products widened to `u128`. Then
/// `2^127 ≡ 1 (mod P)` folds the high half onto the low half:
/// `x mod P = (x & P) + (x >> 127)`, applied twice, followed by a conditional
/// subtract. Operands are below `P < 2^127`, so the product is below `2^254`
/// and both halves fit in a `u128`.
pub fn mul_mod_p(left: u128, right: u128) -> u128 {
    let a0 = left as u64;
    let a1 = (left >> 64) as u64;
    let b0 = right as u64;
    let b1 = (right >> 64) as u64;

    let low_low = u128::from(a0) * u128::from(b0);
    let low_high = u128::from(a0) * u128::from(b1);
    let high_low = u128::from(a1) * u128::from(b0);
    let high_high = u128::from(a1) * u128::from(b1);

    let (low_high_lo, low_high_hi) = split(low_high);
    let (high_low_lo, high_low_hi) = split(high_low);
    let (high_high_lo, high_high_hi) = split(high_high);

    // Limb 1: carry out of limb 0 plus the low halves of the cross products.
    let t1 = u128::from((low_low >> 64) as u64) + u128::from(low_high_lo) + u128::from(high_low_lo);
    // Limb 2: high halves of the cross products plus the low half of a1·b1.
    let t2 =
        u128::from(low_high_hi) + u128::from(high_low_hi) + u128::from(high_high_lo) + (t1 >> 64);
    // Limb 3: the high half of a1·b1 plus the final carry.
    let p3 = u128::from(high_high_hi) + (t2 >> 64);

    let low = u128::from(low_low as u64) | (t1 << 64);
    let high = (t2 & u128::from(u64::MAX)) | (p3 << 64);

    let folded_low = low & P;
    let folded_high = (low >> 127) | (high << 1);
    reduce(folded_low + folded_high)
}

fn split(value: u128) -> (u64, u64) {
    (value as u64, (value >> 64) as u64)
}

/// `base^exponent mod P` by square and multiply.
pub fn pow_mod_p(base: u128, exponent: u64) -> u128 {
    let mut result = 1u128;
    let mut factor = base;
    let mut exponent = exponent;
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = mul_mod_p(result, factor);
        }
        factor = mul_mod_p(factor, factor);
        exponent >>= 1;
    }
    result
}
