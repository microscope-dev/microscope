//! Methods that go by the name of their type, and by that of their trait.
use std::hint::black_box;

trait Shape<U> {
    fn area(&self, by: U) -> u32;
}

struct Square(u32);
struct Circle(u32);
struct Stack<T>(Vec<T>);

impl Shape<u32> for Square {
    fn area(&self, by: u32) -> u32 {
        self.0 * by // NAME: Square::area
    }
}

impl Shape<u32> for Circle {
    fn area(&self, by: u32) -> u32 {
        self.0 * 3 * by // NAME: Circle::area
    }
}

impl<T: Copy> Shape<T> for Stack<T> {
    fn area(&self, _: T) -> u32 {
        self.0.len() as u32 // NAME: Stack::area
    }
}

impl<T> Stack<T> {
    fn push(&mut self, item: T) {
        self.0.push(item); // NAME: Stack::push
    }
}

fn main() {
    let mut stack = Stack(vec![1_u8]);
    stack.push(2);
    black_box(stack.area(3) + Square(2).area(1) + Circle(1).area(2));
}
