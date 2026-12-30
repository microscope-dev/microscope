//! Validated, zero-copy binary cache of per-module debug facts.
//!
//! Each `Image` stores flat `zerocopy` tables over an `AlignedBytes` buffer so
//! symbols, line programs, functions, types, variables, unwind data, and
//! runtime layouts can be memory-mapped and queried without deserialization.

pub mod backing;
pub mod calls;
pub mod container;
pub mod declarations;
pub mod extensions;
pub mod facts;
pub mod format;
pub mod functions;
pub mod index;
pub mod lines;
pub mod locations;
pub mod packages;
pub mod paged;
pub mod resumes;
mod schema;
pub mod symbols;
pub mod type_facts;
pub mod types;
pub mod unwind;
mod validate;
pub mod variables;

pub mod fuzz;
#[cfg(test)]
pub(super) mod sample;
#[cfg(test)]
mod tests;

use std::marker::PhantomData;
use std::ops::Range;
use std::sync::OnceLock;

use zerocopy::little_endian::U32;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

pub use backing::AlignedBytes;
pub use format::TableKind;
pub use microscope_primitives::NONE;
pub use microscope_primitives::strings::{
    self, PathId, Paths, PathsBuilder, Strings, StringsBuilder,
};
pub use validate::{ImageError, Limits};

pub const MAX_ROWS: u64 = NONE as u64;

#[derive(Debug, Clone, Copy)]
pub struct Placed {
    pub offset: usize,
    pub length: usize,
}

use container::{Format, TableBytes, Tables};

fn ids(rows: usize) -> Range<u32> {
    let end = u32::try_from(rows).unwrap_or(NONE);
    debug_assert!(end < NONE, "a table of {rows} rows passed validation");
    0..end
}

/// Index range `(first, count)` covering `first..first + count` in a companion table of `T`.
///
/// Image validation verifies every stored span with [`Span::within`] against
/// its target table so view methods can slice without runtime bounds checks.
#[repr(C)]
#[derive(FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
pub struct Span<T> {
    first: U32,
    count: U32,
    rows: PhantomData<T>,
}

impl<T> Span<T> {
    pub const EMPTY: Self = Self::new(0, 0);

    #[must_use]
    pub const fn new(first: u32, count: u32) -> Self {
        Self {
            first: U32::new(first),
            count: U32::new(count),
            rows: PhantomData,
        }
    }

    #[must_use]
    pub const fn first(self) -> u32 {
        self.first.get()
    }

    #[must_use]
    pub const fn count(self) -> u32 {
        self.count.get()
    }

    #[must_use]
    pub const fn range(self) -> Range<usize> {
        let first = self.first.get() as usize;
        first..first + self.count.get() as usize
    }

    #[must_use]
    pub fn within(self, length: usize) -> bool {
        (self.first.get() as usize)
            .checked_add(self.count.get() as usize)
            .is_some_and(|end| end <= length)
    }

    #[must_use]
    pub const fn cast<U>(self) -> Span<U> {
        Span::new(self.first.get(), self.count.get())
    }

    #[must_use]
    #[expect(
        clippy::indexing_slicing,
        reason = "views call this only on spans of validated records, and each family's \
                  validation checks its spans with `within` against the table they name"
    )]
    pub fn rows(self, table: &[T]) -> &[T] {
        debug_assert!(
            self.within(table.len()),
            "{self:?} lies outside a table of {} rows",
            table.len()
        );
        &table[self.range()]
    }
}

impl<T> Clone for Span<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Span<T> {}

impl<T> PartialEq for Span<T> {
    fn eq(&self, other: &Self) -> bool {
        (self.first, self.count) == (other.first, other.count)
    }
}

impl<T> Eq for Span<T> {}

impl<T> std::hash::Hash for Span<T> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self.first, self.count).hash(state);
    }
}

impl<T> std::fmt::Debug for Span<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Span({}+{})", self.first.get(), self.count.get())
    }
}

pub trait Record: FromBytes + IntoBytes + KnownLayout + Immutable + Unaligned {
    const KIND: TableKind;
}

/// Fixed-size table row reused across multiple [`TableKind`]s.
///
/// Callers pass the [`TableKind`] explicitly, and [`Image::shared`] asserts
/// `NAME` against `schema::record(kind)` to prevent mismatched table reads.
pub trait SharedRecord: FromBytes + IntoBytes + KnownLayout + Immutable + Unaligned {
    const NAME: &'static str;
}

#[must_use]
pub fn revisions() -> [u64; 3] {
    [
        format::FORMAT_VERSION.into(),
        format::NORMALIZATION_REVISION.into(),
        schema::layout_fingerprint(),
    ]
}

#[derive(Debug, Default)]
struct ImageCaches {
    packages: OnceLock<packages::PackagesBlob>,
    declarations: OnceLock<declarations::DeclarationsBlob>,
    resumes: OnceLock<resumes::ResumesBlob>,
    type_facts: OnceLock<type_facts::TypeFactsBlob>,
    calls: OnceLock<calls::CallsBlob>,
    facts: OnceLock<facts::FactsBlob>,
    locations: OnceLock<locations::LocationsBlob>,
    variables: OnceLock<variables::VariablesBlob>,
    types: OnceLock<types::TypesBlob>,
}

#[derive(Debug)]
pub struct Image {
    bytes: AlignedBytes,
    tables: [Option<Placed>; TableKind::COUNT],
    target: microscope_core::TargetDescription,
    caches: ImageCaches,
}

impl Image {
    pub fn from_bytes(bytes: AlignedBytes, limits: Limits) -> Result<Self, ImageError> {
        Self::checked(bytes, limits, true)
    }

    fn from_sealed(bytes: AlignedBytes, limits: Limits) -> Result<Self, ImageError> {
        Self::checked(bytes, limits, false)
    }

    fn checked(bytes: AlignedBytes, limits: Limits, checksum: bool) -> Result<Self, ImageError> {
        let tables = if checksum {
            validate::structure(&bytes, limits)?
        } else {
            validate::sealed_structure(&bytes, limits)?
        };
        let target = container::target(&bytes)?;
        let image = Self {
            bytes,
            tables,
            target,
            caches: ImageCaches::default(),
        };

        let small = image.as_bytes().len() < validate::PARALLEL_VALIDATION;
        let validate_work = || validate::contents(&image);
        if small {
            microscope_infra::pool::install_small(validate_work)
        } else {
            microscope_infra::pool::install(validate_work)
        }
        .map_err(|error| ImageError::Malformed(error.to_string()))??;
        // Drop pages touched during validation so cold tables stay paged out until queried.
        image.bytes.release();
        Ok(image)
    }

    #[must_use]
    pub const fn target(&self) -> microscope_core::TargetDescription {
        self.target
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.as_bytes()
    }

    #[must_use]
    pub fn table<T: Record>(&self) -> &[T] {
        let Some(placed) = self.placed(T::KIND) else {
            return &[];
        };

        self.rows(placed)
    }

    #[must_use]
    pub fn shared<T: SharedRecord>(&self, kind: TableKind) -> &[T] {
        assert_eq!(
            schema::record(kind),
            T::NAME,
            "{kind:?} holds another record"
        );
        let Some(placed) = self.placed(kind) else {
            return &[];
        };

        self.rows(placed)
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`TableKind::index` is below `TableKind::COUNT` for every kind"
    )]
    const fn placed(&self, kind: TableKind) -> Option<Placed> {
        self.tables[kind.index()]
    }

    fn rows<T: FromBytes + Immutable + KnownLayout>(&self, placed: Placed) -> &[T] {
        let rows = self
            .bytes
            .get(placed.offset..placed.offset + placed.length)
            .and_then(|bytes| <[T]>::ref_from_bytes(bytes).ok());
        debug_assert!(
            rows.is_some(),
            "validation checked every table's length and stride"
        );

        rows.unwrap_or_default()
    }

    #[must_use]
    pub fn strings(&self) -> Strings<'_> {
        Strings(self.bytes(TableKind::Strings))
    }

    #[must_use]
    pub fn bytes(&self, kind: TableKind) -> &[u8] {
        let Some(placed) = self.placed(kind) else {
            return &[];
        };

        let bytes = self.bytes.get(placed.offset..placed.offset + placed.length);
        debug_assert!(
            bytes.is_some(),
            "validation checked every table lies within the image"
        );

        bytes.unwrap_or_default()
    }

    const fn caches(&self) -> &ImageCaches {
        &self.caches
    }

    pub(super) fn access_rkyv<T>(&self, kind: TableKind) -> Result<Option<&T::Archived>, String>
    where
        T: rkyv::Archive,
        T::Archived: for<'b> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'b, rkyv::rancor::Error>,
            >,
    {
        let Some(placed) = self.placed(kind) else {
            return Ok(None);
        };
        let bytes = self
            .bytes
            .get(placed.offset..placed.offset + placed.length)
            .ok_or_else(|| format!("{kind:?} lies outside the image"))?;
        rkyv::access::<T::Archived, rkyv::rancor::Error>(bytes)
            .map(Some)
            .map_err(|error| format!("{kind:?} is malformed: {error}"))
    }

    pub fn validate_rkyv<T>(&self, kind: TableKind) -> Result<(), String>
    where
        T: rkyv::Archive,
        T::Archived: for<'b> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'b, rkyv::rancor::Error>,
            >,
    {
        self.access_rkyv::<T>(kind).map(|_| ())
    }

    #[must_use]
    pub fn decode_rkyv<T>(&self, kind: TableKind) -> Option<T>
    where
        T: rkyv::Archive,
        T::Archived: for<'b> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'b, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
    {
        let bytes = self.bytes(kind);
        if bytes.is_empty() {
            return None;
        }
        rkyv::from_bytes::<T, rkyv::rancor::Error>(bytes).ok()
    }
}

pub struct Builder<'a> {
    target: microscope_core::TargetDescription,
    tables: Tables<'a, DebugImage>,
}

#[derive(Debug)]
pub struct DebugImage;

impl Format for DebugImage {
    type Kind = TableKind;
    const MAGIC: [u8; 8] = format::MAGIC;
    const REVISION: u32 = format::NORMALIZATION_REVISION;
    const KINDS: usize = TableKind::COUNT;

    fn fingerprint() -> u64 {
        schema::layout_fingerprint()
    }

    fn kind(number: u32) -> Option<TableKind> {
        TableKind::from_number(number)
    }

    fn number(kind: TableKind) -> u32 {
        kind as u32
    }

    fn index(kind: TableKind) -> usize {
        kind.index()
    }

    fn stride(kind: TableKind) -> usize {
        schema::stride(kind)
    }
}

impl<'a> Builder<'a> {
    #[must_use]
    pub const fn new(target: microscope_core::TargetDescription) -> Self {
        Self {
            target,
            tables: Tables::new(),
        }
    }

    pub fn table<T: Record>(&mut self, rows: &'a [T]) -> &mut Self {
        if !rows.is_empty() {
            self.add(
                T::KIND,
                size_of::<T>(),
                rows.len(),
                TableBytes::Borrowed(rows.as_bytes()),
            );
        }

        self
    }

    pub fn owned_table<T: Record + Send + 'a>(&mut self, rows: Vec<T>) -> &mut Self {
        if !rows.is_empty() {
            let count = rows.len();
            self.add(
                T::KIND,
                size_of::<T>(),
                count,
                TableBytes::Owned(Box::new(rows)),
            );
        }

        self
    }

    pub fn shared<T: SharedRecord>(&mut self, kind: TableKind, rows: &'a [T]) -> &mut Self {
        assert_eq!(
            schema::record(kind),
            T::NAME,
            "{kind:?} holds another record"
        );
        if !rows.is_empty() {
            self.add(
                kind,
                size_of::<T>(),
                rows.len(),
                TableBytes::Borrowed(rows.as_bytes()),
            );
        }

        self
    }

    pub fn owned_shared<T: SharedRecord + Send + 'a>(
        &mut self,
        kind: TableKind,
        rows: Vec<T>,
    ) -> &mut Self {
        assert_eq!(
            schema::record(kind),
            T::NAME,
            "{kind:?} holds another record"
        );
        if !rows.is_empty() {
            let count = rows.len();
            self.add(
                kind,
                size_of::<T>(),
                count,
                TableBytes::Owned(Box::new(rows)),
            );
        }

        self
    }

    pub fn bytes(&mut self, kind: TableKind, bytes: Vec<u8>) -> &mut Self {
        if !bytes.is_empty() {
            let length = bytes.len();
            self.add(kind, 1, length, TableBytes::Owned(Box::new(bytes)));
        }

        self
    }

    pub fn rkyv<T>(&mut self, kind: TableKind, value: &T) -> Result<&mut Self, ImageError>
    where
        T: for<'b> rkyv::Serialize<
                rkyv::api::high::HighSerializer<
                    rkyv::util::AlignedVec,
                    rkyv::ser::allocator::ArenaHandle<'b>,
                    rkyv::rancor::Error,
                >,
            >,
    {
        self.rkyv_with_capacity(kind, value, 0)
    }

    pub fn rkyv_with_capacity<T>(
        &mut self,
        kind: TableKind,
        value: &T,
        capacity: usize,
    ) -> Result<&mut Self, ImageError>
    where
        T: for<'b> rkyv::Serialize<
                rkyv::api::high::HighSerializer<
                    rkyv::util::AlignedVec,
                    rkyv::ser::allocator::ArenaHandle<'b>,
                    rkyv::rancor::Error,
                >,
            >,
    {
        let bytes = rkyv::api::high::to_bytes_in::<_, rkyv::rancor::Error>(
            value,
            rkyv::util::AlignedVec::with_capacity(capacity),
        )
        .map_err(|error| ImageError::Malformed(error.to_string()))?;
        if !bytes.is_empty() {
            let length = bytes.len();
            self.add(kind, 1, length, TableBytes::Owned(Box::new(bytes)));
        }

        Ok(self)
    }

    pub fn absorb(&mut self, other: Self) -> &mut Self {
        self.tables.absorb(other.tables);
        self
    }

    fn add(&mut self, kind: TableKind, stride: usize, count: usize, bytes: TableBytes<'a>) {
        self.tables.add(kind, stride, count, bytes);
    }

    pub fn seal(self, limits: Limits) -> Result<Image, ImageError> {
        let small = self.tables.total_bytes() < validate::PARALLEL_VALIDATION;
        let work = || Image::from_sealed(self.tables.seal(self.target)?, limits);
        if small {
            microscope_infra::pool::install_small(work)
        } else {
            microscope_infra::pool::install(work)
        }
        .map_err(|error| ImageError::Malformed(error.to_string()))?
    }
}
