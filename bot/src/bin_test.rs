use alloy::primitives::{U256, U512};

fn u512_to_u256(val: U512) -> U256 {
    // A U512 has 8 u64 limbs. A U256 has 4 u64 limbs.
    // Assuming little-endian limbs which is standard for alloy Uint.
    let limbs = val.into_limbs();
    U256::from_limbs([limbs[0], limbs[1], limbs[2], limbs[3]])
}

fn main() {
    let n = U512::from(100u64);
    let res = u512_to_u256(n);
    println!("OK: {}", res);
}
