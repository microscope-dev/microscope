//! Fields and elements behind std's smart pointers.
#![expect(dead_code, reason = "the debugger reads the fields")]

use std::hint::black_box;
use std::rc::Rc;
use std::sync::Arc;

struct Node {
    number: i32,
    pair: (i16, i16),
    // `Arc`, `Rc` and `Box` have a field with this name, or a `0`, as well.
    ptr: i64,
}

const fn node(number: i32) -> Node {
    Node {
        number,
        pair: (3, 4),
        ptr: 5,
    }
}

fn main() {
    let shared = Arc::new(node(1));
    let counted = Rc::new(node(2));
    let owned = Box::new(node(3));
    let nested = Arc::new(Rc::new(node(4)));
    let by_reference = &shared;
    let row = Box::new([7, 8, 9]);
    black_box((&shared, &counted, &owned, &nested, by_reference, &row)); // STOP: pointers
}
