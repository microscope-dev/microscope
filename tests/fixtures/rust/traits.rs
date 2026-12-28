//! Trait objects of two types whose methods compile to the same code, and of
//! one whose trait has no methods.
use std::hint::black_box;

trait Numbered {
    fn number(&self) -> u32;
}

trait Marker {}

struct User {
    id: u32,
    age: u32,
}

struct Order {
    id: u32,
    lines: u32,
}

impl Numbered for User {
    fn number(&self) -> u32 {
        self.id
    }
}

impl Numbered for Order {
    fn number(&self) -> u32 {
        self.id
    }
}

struct Mark {
    at: u32,
}

impl Marker for Mark {}

impl Drop for Mark {
    fn drop(&mut self) {
        black_box(self.at);
    }
}

#[inline(never)]
fn stop(user: &dyn Numbered, order: &(dyn Numbered + Send), mark: &dyn Marker) -> u32 {
    // VIEW: user => User {id: 1, age: 2}
    // VIEW: order => Order {id: 3, lines: 4}
    // VIEW: mark => Mark {at: 5}
    black_box(mark);
    black_box(user).number() + black_box(order).number()
}

fn main() {
    let (user, order) = (User { id: 1, age: 2 }, Order { id: 3, lines: 4 });
    let sum = stop(
        black_box(&user),
        black_box(&order),
        black_box(&Mark { at: 5 }),
    );
    black_box(sum + user.age + order.lines);
}
