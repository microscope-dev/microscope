//! Catches one panic for each byte on standard input, as Tokio does for a task.
use std::io::Read as _;

fn main() {
    println!("READY");
    for _ in std::io::stdin().bytes() {
        let caught = std::panic::catch_unwind(|| panic!("a bad request")); // PANIC: caught
        println!("caught {}", caught.is_err());
    }
}
