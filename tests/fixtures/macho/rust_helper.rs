#[inline(never)]
pub fn helper_scale(base: i64, mult: i64) -> i64 {
    base.wrapping_mul(mult).wrapping_add(13)
}
