//! Quantiles by selection, not sorting.

/// The linear (type 7) quantile. Reorders `values`.
pub fn quantile(values: &mut [f64], p: f64) -> f64 {
    let n = values.len();
    if n == 0 {
        return f64::NAN;
    }
    let h = (n - 1) as f64 * p;
    let lo = h.floor() as usize;
    let below = select(values, lo);
    if lo + 1 >= n {
        return below;
    }
    let above = values[lo + 1..]
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    below + (h - lo as f64) * (above - below)
}

fn select(values: &mut [f64], k: usize) -> f64 {
    let (mut left, mut right) = (0, values.len() as isize - 1);
    let k = k as isize;
    while right > left {
        let pivot = values[(left + right) as usize >> 1];
        let (mut i, mut j) = (left, right);
        while i <= j {
            while values[i as usize] < pivot {
                i += 1;
            }
            while values[j as usize] > pivot {
                j -= 1;
            }
            if i <= j {
                values.swap(i as usize, j as usize);
                i += 1;
                j -= 1;
            }
        }
        if k <= j {
            right = j;
        } else if k >= i {
            left = i;
        } else {
            break;
        }
    }
    values[k as usize]
}
