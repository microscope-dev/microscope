//! A growable sequence stored in pages that never move.
//!
//! A `Vec` that grows copies every element it holds and briefly needs its old
//! and new buffers at once. Loading a large program builds millions of
//! records this way, so they are kept in pages instead: a full page is never
//! reallocated, and appending another sequence adopts its pages whole.

use rayon::prelude::*;

/// Pages grow from this many bytes up to `MAX_PAGE_BYTES`, so a small
/// sequence stays small and a large one has few pages to search.
const MIN_PAGE_BYTES: usize = 4 << 10;
const MAX_PAGE_BYTES: usize = 1 << 20;

pub struct Paged<T> {
    pages: Vec<Vec<T>>,

    /// The index of each page's first element, ascending.
    starts: Vec<usize>,
    len: usize,
}

impl<T> Default for Paged<T> {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            starts: Vec::new(),
            len: 0,
        }
    }
}

impl<T> From<Vec<T>> for Paged<T> {
    /// Takes `values` as one page, without copying them.
    fn from(values: Vec<T>) -> Self {
        let len = values.len();
        if len == 0 {
            return Self::default();
        }

        Self {
            pages: vec![values],
            starts: vec![0],
            len,
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Paged<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl<T> Paged<T> {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn push(&mut self, value: T) {
        match self.pages.last_mut() {
            Some(page) if page.len() < page.capacity() => page.push(value),
            last => {
                let elements = |bytes: usize| (bytes / size_of::<T>().max(1)).max(1);
                let capacity = last.map_or_else(
                    || elements(MIN_PAGE_BYTES),
                    |page| {
                        page.capacity()
                            .saturating_mul(2)
                            .min(elements(MAX_PAGE_BYTES))
                    },
                );
                let mut page = Vec::with_capacity(capacity);
                page.push(value);
                self.starts.push(self.len);
                self.pages.push(page);
            }
        }

        self.len += 1;
    }

    /// Moves every element of `other` to the end of `self` without copying
    /// any of them.
    pub fn append(&mut self, other: &mut Self) {
        for page in other.pages.drain(..) {
            self.starts.push(self.len);
            self.len += page.len();
            self.pages.push(page);
        }

        other.starts.clear();
        other.len = 0;
    }

    pub fn truncate(&mut self, len: usize) {
        while let Some(&start) = self.starts.last()
            && start >= len
        {
            self.starts.pop();
            self.pages.pop();
        }

        if let Some(page) = self.pages.last_mut() {
            page.truncate(len - self.starts.last().copied().unwrap_or(0));
        }

        self.len = self.len.min(len);
    }

    fn locate(&self, index: usize) -> Option<(usize, usize)> {
        if index >= self.len {
            return None;
        }

        let page = match self.starts.last() {
            Some(&last) if index >= last => self.starts.len() - 1,
            _ => self.starts.partition_point(|&start| start <= index) - 1,
        };
        let offset = index - self.starts.get(page)?;
        debug_assert!(
            self.pages.get(page).is_some_and(|rows| offset < rows.len()),
            "element {index} is past its page"
        );
        Some((page, offset))
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&T> {
        let (page, offset) = self.locate(index)?;
        self.pages.get(page)?.get(offset)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        let (page, offset) = self.locate(index)?;
        self.pages.get_mut(page)?.get_mut(offset)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.pages.iter().flatten()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.pages.iter_mut().flatten()
    }

    /// The pages in order, for working on them in parallel.
    pub fn pages_mut(&mut self) -> &mut [Vec<T>] {
        &mut self.pages
    }
}

impl<T: Sync> Paged<T> {
    #[expect(
        clippy::indexing_slicing,
        reason = "every index below `len` is in a page, and `locate` finds its place there"
    )]
    #[must_use]
    pub fn par_iter(&self) -> impl IndexedParallelIterator<Item = &T> {
        (0..self.len).into_par_iter().map(|index| {
            let (page, offset) = self.locate(index).unwrap_or_default();
            &self.pages[page][offset]
        })
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::Paged;

    #[derive(Debug, Clone)]
    enum Step {
        Push(u32),
        Append(Vec<u32>),
        Truncate(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            8 => any::<u32>().prop_map(Step::Push),
            2 => proptest::collection::vec(any::<u32>(), 0..3000).prop_map(Step::Append),
            1 => (0_usize..6000).prop_map(Step::Truncate),
        ]
    }

    proptest! {
        /// Pages answer every read the `Vec` built by the same steps does.
        #[test]
        fn pages_hold_what_a_vec_holds(steps in proptest::collection::vec(step(), 0..200)) {
            let mut paged = Paged::default();
            let mut flat = Vec::new();

            for step in steps {
                match step {
                    Step::Push(value) => {
                        paged.push(value);
                        flat.push(value);
                    }
                    Step::Append(values) => {
                        let mut other = Paged::default();
                        for value in &values {
                            other.push(*value);
                        }
                        paged.append(&mut other);
                        prop_assert_eq!(other.len(), 0);
                        flat.extend(values);
                    }
                    Step::Truncate(len) => {
                        paged.truncate(len);
                        flat.truncate(len);
                    }
                }

                prop_assert_eq!(paged.len(), flat.len());
            }

            prop_assert!(paged.iter().eq(flat.iter()));
            for (index, value) in flat.iter().enumerate() {
                prop_assert_eq!(paged.get(index), Some(value));
            }
            prop_assert_eq!(paged.get(flat.len()), None);
        }
    }
}
