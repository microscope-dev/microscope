//! One function whose loop does nothing but call small functions of std.
use std::hint::black_box;

#[inline(never)]
fn mixed(rounds: u64) -> u64 {
    let mut state = 1_u64;
    for round in 0..rounds {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .rotate_left(7)
            .wrapping_add(round);
    }
    state
}

fn main() {
    black_box(mixed(black_box(400_000_000)));
}
