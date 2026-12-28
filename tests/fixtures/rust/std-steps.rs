//! Lines that call std, some of which calls back into this file.
//! `step` from `STEP: x` must reach `INTO: x` without a stop inside std.
use std::num::ParseIntError;

#[derive(Clone, Copy)]
struct Point {
    x: i32,
}

impl std::ops::Add for Point {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        let x = self.x + other.x; // INTO: operator
        Self { x }
    }
}

struct Countdown(u32);

impl Iterator for Countdown {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        self.0 = self.0.checked_sub(1)?; // INTO: iterator
        Some(self.0)
    }
}

struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        println!("dropped"); // INTO: drop
    }
}

trait Shape {
    fn area(&self) -> i32;
}

impl Shape for Point {
    fn area(&self) -> i32 {
        self.x * 2 // INTO: dynamic
    }
}

fn parsed(text: &str) -> Result<i32, ParseIntError> {
    let number = text.parse::<i32>()?; // STEP: question
    Ok(number + 1) // INTO: question
}

fn main() {
    let point = Point { x: 1 };
    let sum = point + point; // STEP: operator
    let shape: Box<dyn Shape> = Box::new(sum);
    let area = shape.area(); // STEP: dynamic

    let half = Some(area).map(|number| {
        number / 2 // INTO: closure
    });
    let doubled: Vec<i32> = (0..3)
        .map(|number| {
            number * area // INTO: collect
        })
        .collect(); // STEP: collect
    let mut total = 0;
    for number in &doubled {
        total += number; // INTO: loop
    }
    for number in Countdown(2) {
        total += i32::try_from(number).unwrap_or(0);
    }
    {
        let _guard = Guard;
        total += 1; // STEP: drop
    }

    println!("{total} {half:?} {:?}", parsed("7")); // STEP: print
    let count = std::hint::black_box(200_000_u32); // INTO: print
    let mut numbers: Vec<u32> = (0..count)
        .map(|number| number.wrapping_mul(2_654_435_761))
        .collect();
    numbers.sort(); // STEP: sort
    assert!(numbers.is_sorted()); // INTO: sort
}
