extern crate rust_helper;

#[derive(Debug)]
struct Item {
    id: u32,
    weight: i64,
}

#[inline(never)]
fn leaf_eval(item: &Item, bonus: i64) -> i64 {
    rust_helper::helper_scale(i64::from(item.id) + item.weight, bonus)
}

#[inline(never)]
fn middle_eval(seed: u32) -> i64 {
    let item = Item {
        id: seed,
        weight: i64::from(seed) * 2,
    };
    leaf_eval(&item, 5)
}

fn main() {
    let seed = std::env::args().len() as u32 + 7;
    println!("{}", middle_eval(seed));
}
