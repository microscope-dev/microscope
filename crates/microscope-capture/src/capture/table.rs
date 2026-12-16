//! Declarative Struct-of-Arrays (`SoA`) table generator for [`crate::capture::Capture`].
//!
//! Each table stores native-endian columns (`Vec<T>`) with zero padding or
//! wire-endian wrappers, while exposing a `Copy` row value, a zero-copy
//! borrowed column-slice view, and uniform sizing / iteration helpers.

/// Generic index-based iterator over any `SoA` column view.
#[derive(Debug, Clone)]
pub struct ViewIter<V> {
    view: V,
    range: std::ops::Range<usize>,
}

/// Internal trait powering [`ViewIter`] for macro-generated `SoA` views.
pub trait SoaView: Copy {
    type Row: Copy;
    fn view_len(self) -> usize;
    fn view_row(self, index: usize) -> Self::Row;
}

impl<V: SoaView> ViewIter<V> {
    #[must_use]
    pub fn new(view: V) -> Self {
        let len = view.view_len();
        Self {
            view,
            range: 0..len,
        }
    }
}

impl<V: SoaView> Iterator for ViewIter<V> {
    type Item = V::Row;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.range.next().map(|index| self.view.view_row(index))
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.range.size_hint()
    }
}

impl<V: SoaView> DoubleEndedIterator for ViewIter<V> {
    #[inline]
    fn next_back(&mut self) -> Option<Self::Item> {
        self.range
            .next_back()
            .map(|index| self.view.view_row(index))
    }
}

impl<V: SoaView> ExactSizeIterator for ViewIter<V> {
    #[inline]
    fn len(&self) -> usize {
        self.range.len()
    }
}

impl<V: SoaView> std::iter::FusedIterator for ViewIter<V> {}

macro_rules! define_soa_table {
    (
        $(#[$row_meta:meta])*
        pub struct $row:ident / $table:ident / $view:ident {
            $first_col:ident : $first_ty:ty,
            $($col:ident : $ty:ty,)*
        }
    ) => {
        $(#[$row_meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $row {
            pub $first_col: $first_ty,
            $(pub $col: $ty,)*
        }

        #[derive(Debug, Clone, Default, PartialEq, Eq)]
        pub struct $table {
            pub $first_col: Vec<$first_ty>,
            $(pub $col: Vec<$ty>,)*
        }

        #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
        pub struct $view<'a> {
            pub $first_col: &'a [$first_ty],
            $(pub $col: &'a [$ty],)*
        }

        impl $table {
            pub const ROW_BYTES: usize =
                size_of::<$first_ty>() $(+ size_of::<$ty>())*;

            #[must_use]
            pub const fn new() -> Self {
                Self {
                    $first_col: Vec::new(),
                    $($col: Vec::new(),)*
                }
            }

            #[must_use]
            pub fn with_capacity(capacity: usize) -> Self {
                Self {
                    $first_col: Vec::with_capacity(capacity),
                    $($col: Vec::with_capacity(capacity),)*
                }
            }

            #[must_use]
            pub const fn len(&self) -> usize {
                self.$first_col.len()
            }

            #[must_use]
            pub const fn is_empty(&self) -> bool {
                self.$first_col.is_empty()
            }

            #[must_use]
            pub const fn columns_aligned(&self) -> bool {
                let len = self.$first_col.len();
                true $(&& self.$col.len() == len)*
            }

            pub fn clear(&mut self) {
                self.$first_col.clear();
                $(self.$col.clear();)*
            }

            pub fn truncate(&mut self, len: usize) {
                self.$first_col.truncate(len);
                $(self.$col.truncate(len);)*
            }

            pub fn reserve(&mut self, additional: usize) {
                self.$first_col.reserve(additional);
                $(self.$col.reserve(additional);)*
            }

            pub fn push(&mut self, row: $row) {
                self.$first_col.push(row.$first_col);
                $(self.$col.push(row.$col);)*
            }

            pub fn swap(&mut self, a: usize, b: usize) {
                self.$first_col.swap(a, b);
                $(self.$col.swap(a, b);)*
            }

            #[must_use]
            pub fn get(&self, index: usize) -> Option<$row> {
                Some($row {
                    $first_col: *self.$first_col.get(index)?,
                    $($col: *self.$col.get(index)?,)*
                })
            }

            #[expect(
                clippy::indexing_slicing,
                reason = "caller or Capture::validate verified index is in bounds across aligned columns"
            )]
            #[must_use]
            pub fn row(&self, index: usize) -> $row {
                $row {
                    $first_col: self.$first_col[index],
                    $($col: self.$col[index],)*
                }
            }

            #[expect(
                clippy::indexing_slicing,
                reason = "caller verified index is in bounds across aligned columns"
            )]
            pub fn set(&mut self, index: usize, row: $row) {
                self.$first_col[index] = row.$first_col;
                $(self.$col[index] = row.$col;)*
            }

            #[must_use]
            pub fn first(&self) -> Option<$row> {
                self.get(0)
            }

            #[must_use]
            pub fn last(&self) -> Option<$row> {
                let index = self.len().checked_sub(1)?;
                self.get(index)
            }

            #[must_use]
            pub fn as_view(&self) -> $view<'_> {
                $view {
                    $first_col: &self.$first_col,
                    $($col: &self.$col,)*
                }
            }

            #[expect(
                clippy::indexing_slicing,
                reason = "caller or Capture::validate verified range is in bounds across aligned columns"
            )]
            #[must_use]
            pub fn slice(&self, range: std::ops::Range<usize>) -> $view<'_> {
                $view {
                    $first_col: &self.$first_col[range.clone()],
                    $($col: &self.$col[range.clone()],)*
                }
            }

            #[must_use]
            pub fn get_slice(&self, range: std::ops::Range<usize>) -> Option<$view<'_>> {
                Some($view {
                    $first_col: self.$first_col.get(range.clone())?,
                    $($col: self.$col.get(range.clone())?,)*
                })
            }

            #[must_use]
            pub fn iter(&self) -> $crate::capture::table::ViewIter<$view<'_>> {
                self.as_view().iter()
            }

            pub fn extend_from_table(&mut self, other: &Self) {
                self.$first_col.extend_from_slice(&other.$first_col);
                $(self.$col.extend_from_slice(&other.$col);)*
            }

            pub fn extend_from_view(&mut self, other: $view<'_>) {
                self.$first_col.extend_from_slice(other.$first_col);
                $(self.$col.extend_from_slice(other.$col);)*
            }

            #[must_use]
            pub const fn byte_size(&self) -> usize {
                self.len().saturating_mul(Self::ROW_BYTES)
            }

            pub fn push_column_bytes<'a>(&'a self, out: &mut Vec<(usize, &'a [u8])>) {
                let bytes = <[$first_ty] as zerocopy::IntoBytes>::as_bytes(&self.$first_col);
                if !bytes.is_empty() {
                    out.push((size_of::<$first_ty>(), bytes));
                }
                $(
                    let bytes = <[$ty] as zerocopy::IntoBytes>::as_bytes(&self.$col);
                    if !bytes.is_empty() {
                        out.push((size_of::<$ty>(), bytes));
                    }
                )*
            }
        }

        impl FromIterator<$row> for $table {
            fn from_iter<I: IntoIterator<Item = $row>>(iter: I) -> Self {
                let iter = iter.into_iter();
                let (lower, _) = iter.size_hint();
                let mut table = Self::with_capacity(lower);
                for row in iter {
                    table.push(row);
                }
                table
            }
        }

        impl Extend<$row> for $table {
            fn extend<I: IntoIterator<Item = $row>>(&mut self, iter: I) {
                let iter = iter.into_iter();
                let (lower, _) = iter.size_hint();
                self.reserve(lower);
                for row in iter {
                    self.push(row);
                }
            }
        }

        impl<'a> IntoIterator for &'a $table {
            type Item = $row;
            type IntoIter = $crate::capture::table::ViewIter<$view<'a>>;

            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        impl<'a> $crate::capture::table::SoaView for $view<'a> {
            type Row = $row;

            #[inline]
            fn view_len(self) -> usize {
                self.len()
            }

            #[inline]
            fn view_row(self, index: usize) -> Self::Row {
                self.row(index)
            }
        }

        impl<'a> IntoIterator for $view<'a> {
            type Item = $row;
            type IntoIter = $crate::capture::table::ViewIter<$view<'a>>;

            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        impl<'a> IntoIterator for &$view<'a> {
            type Item = $row;
            type IntoIter = $crate::capture::table::ViewIter<$view<'a>>;

            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        impl<'a> $view<'a> {
            #[must_use]
            pub const fn len(&self) -> usize {
                self.$first_col.len()
            }

            #[must_use]
            pub const fn is_empty(&self) -> bool {
                self.$first_col.is_empty()
            }

            #[must_use]
            pub const fn columns_aligned(&self) -> bool {
                let len = self.$first_col.len();
                true $(&& self.$col.len() == len)*
            }

            #[must_use]
            pub fn get(&self, index: usize) -> Option<$row> {
                Some($row {
                    $first_col: *self.$first_col.get(index)?,
                    $($col: *self.$col.get(index)?,)*
                })
            }

            #[expect(
                clippy::indexing_slicing,
                reason = "caller or Capture::validate verified index is in bounds across aligned columns"
            )]
            #[must_use]
            pub const fn row(&self, index: usize) -> $row {
                $row {
                    $first_col: self.$first_col[index],
                    $($col: self.$col[index],)*
                }
            }

            #[must_use]
            pub fn first(&self) -> Option<$row> {
                self.get(0)
            }

            #[must_use]
            pub fn last(&self) -> Option<$row> {
                let index = self.len().checked_sub(1)?;
                self.get(index)
            }

            #[expect(
                clippy::indexing_slicing,
                reason = "caller or Capture::validate verified range is in bounds across aligned columns"
            )]
            #[must_use]
            pub fn slice(&self, range: std::ops::Range<usize>) -> Self {
                Self {
                    $first_col: &self.$first_col[range.clone()],
                    $($col: &self.$col[range.clone()],)*
                }
            }

            #[must_use]
            pub fn get_slice(&self, range: std::ops::Range<usize>) -> Option<Self> {
                Some(Self {
                    $first_col: self.$first_col.get(range.clone())?,
                    $($col: self.$col.get(range.clone())?,)*
                })
            }

            #[must_use]
            pub fn iter(&self) -> $crate::capture::table::ViewIter<Self> {
                $crate::capture::table::ViewIter::new(*self)
            }

            #[must_use]
            pub fn partition_point(&self, mut pred: impl FnMut($row) -> bool) -> usize {
                let mut left = 0;
                let mut right = self.len();
                while left < right {
                    let mid = left + (right - left) / 2;
                    if pred(self.row(mid)) {
                        left = mid + 1;
                    } else {
                        right = mid;
                    }
                }
                left
            }

            #[must_use]
            pub fn to_owned_table(&self) -> $table {
                $table {
                    $first_col: self.$first_col.to_vec(),
                    $($col: self.$col.to_vec(),)*
                }
            }
        }
    };
}

pub(crate) use define_soa_table;
