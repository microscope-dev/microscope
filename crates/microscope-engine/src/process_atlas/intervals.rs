//! Pure half-open address interval operations for process memory maps.

/// A mapped memory interval `[start, end)` that can be split or trimmed when a newer
/// mapping overwrites part of its address range.
pub trait IntervalMapped: Clone {
    fn start(&self) -> u64;
    fn end(&self) -> u64;
    fn set_start(&mut self, start: u64);
    fn set_end(&mut self, end: u64);
}

/// Removes `[start, end)` from every overlapping entry in `mapped`, splitting any entry
/// that strictly straddles `[start, end)` into left and right remnants.
pub fn uncover<T: IntervalMapped>(mapped: &mut Vec<T>, start: u64, end: u64) {
    let mut kept = Vec::with_capacity(mapped.len() + 1);

    for piece in mapped.drain(..) {
        if piece.end() <= start || piece.start() >= end {
            kept.push(piece);
            continue;
        }

        if piece.start() < start {
            let mut left = piece.clone();
            left.set_end(start);
            kept.push(left);
        }

        if piece.end() > end {
            let mut right = piece;
            right.set_start(end);
            kept.push(right);
        }
    }

    *mapped = kept;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct Piece {
        start: u64,
        end: u64,
        tag: u32,
    }

    impl IntervalMapped for Piece {
        fn start(&self) -> u64 {
            self.start
        }
        fn end(&self) -> u64 {
            self.end
        }
        fn set_start(&mut self, start: u64) {
            self.start = start;
        }
        fn set_end(&mut self, end: u64) {
            self.end = end;
        }
    }

    #[test]
    fn uncover_splits_straddling_and_trims_partial_overlaps() {
        let mut items = vec![
            Piece {
                start: 0x1000,
                end: 0x5000,
                tag: 1,
            },
            Piece {
                start: 0x6000,
                end: 0x8000,
                tag: 2,
            },
        ];
        uncover(&mut items, 0x2000, 0x3000);
        assert_eq!(
            items,
            vec![
                Piece {
                    start: 0x1000,
                    end: 0x2000,
                    tag: 1
                },
                Piece {
                    start: 0x3000,
                    end: 0x5000,
                    tag: 1
                },
                Piece {
                    start: 0x6000,
                    end: 0x8000,
                    tag: 2
                },
            ]
        );
        uncover(&mut items, 0x4000, 0x7000);
        assert_eq!(
            items,
            vec![
                Piece {
                    start: 0x1000,
                    end: 0x2000,
                    tag: 1
                },
                Piece {
                    start: 0x3000,
                    end: 0x4000,
                    tag: 1
                },
                Piece {
                    start: 0x7000,
                    end: 0x8000,
                    tag: 2
                },
            ]
        );
    }
}
