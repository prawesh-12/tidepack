#![expect(
    clippy::unwrap_used,
    reason = "test assertions may panic when the arithmetic is wrong"
)]

use num_bigint::BigUint;
use num_traits::ToPrimitive;
use proptest::prelude::*;
use tidepack_chunk::field::{P, add_mod_p, mul_mod_p, sub_mod_p};

fn modulus() -> BigUint {
    (BigUint::from(1u8) << 127) - BigUint::from(1u8)
}

fn as_big(value: u128) -> BigUint {
    BigUint::from(value)
}

fn as_u128(value: BigUint) -> u128 {
    value.to_u128().unwrap()
}

fn element() -> impl Strategy<Value = u128> {
    prop_oneof![
        Just(0u128),
        Just(1u128),
        Just(P - 1),
        Just(1u128 << 64),
        Just(1u128 << 126),
        Just(P),
        any::<u128>().prop_map(|value| value % P),
    ]
}

proptest! {
    #[test]
    fn field_ops_match_bigint(left in element(), right in element()) {
        let p = modulus();
        let a = as_big(left);
        let b = as_big(right);

        prop_assert_eq!(add_mod_p(left, right), as_u128((&a + &b) % &p));
        prop_assert_eq!(sub_mod_p(left, right), as_u128((&a + &p - &b) % &p));
        prop_assert_eq!(mul_mod_p(left, right), as_u128((&a * &b) % &p));
    }
}
