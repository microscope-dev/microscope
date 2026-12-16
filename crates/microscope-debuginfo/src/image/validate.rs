//! Upfront structural and cross-table validation for [`Image`].
//!
//! Runs once when loading from disk or sealing a newly built image, allowing
//! all view types to assume valid string/path pools, spans, sort orders, and
//! enum discriminants.

use rayon::prelude::*;

use super::format::TableKind;
use super::lines::{
    self, ControlBoundary, FileRecord, LineExtra, LineRange, LineRow, LineSequence, RowAddress,
    StatementKey, row_flags,
};

use super::{Image, NONE, Placed, strings};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImageError {
    #[error("the image is larger than an image may be")]
    TooLarge,

    #[error("the image is truncated")]
    Truncated,

    #[error("the bytes are not an image")]
    NotAnImage,

    #[error("the image's format version is {found}, not {expected}")]
    Format { found: u32, expected: u32 },

    #[error("the image was normalized by revision {found}, not {expected}")]
    Normalization { found: u32, expected: u32 },

    #[error("the image's records are laid out differently")]
    Layout,

    #[error("the image's checksum does not match its contents")]
    Checksum,

    #[error("the image is malformed: {0}")]
    Malformed(String),
}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: super::backing::MAX_INPUT,
        }
    }
}

type Validation = fn(&Image) -> Result<(), String>;

fn malformed(text: impl Into<String>) -> ImageError {
    ImageError::Malformed(text.into())
}

pub(super) fn structure(
    bytes: &[u8],
    limits: Limits,
) -> Result<[Option<Placed>; TableKind::COUNT], ImageError> {
    super::container::structure::<super::DebugImage, { TableKind::COUNT }>(bytes, limits)
}

pub(super) fn sealed_structure(
    bytes: &[u8],
    limits: Limits,
) -> Result<[Option<Placed>; TableKind::COUNT], ImageError> {
    super::container::sealed_structure::<super::DebugImage, { TableKind::COUNT }>(bytes, limits)
}

pub(super) fn contents(image: &Image) -> Result<(), ImageError> {
    let strings = image.bytes(TableKind::Strings);
    if !strings::valid_pool(strings, true) {
        return Err(malformed("the string pool is not NUL-terminated UTF-8"));
    }

    let paths = image.bytes(TableKind::Paths);
    if !strings::valid_pool(paths, false) {
        return Err(malformed("the path pool is not NUL-terminated"));
    }

    let files = image.table::<FileRecord>();
    if files
        .iter()
        .any(|file| !strings::valid_reference(paths, file.path.get(), false))
    {
        return Err(malformed("a file names no path"));
    }

    let parallel = image.as_bytes().len() >= PARALLEL_VALIDATION;
    let lines = || {
        let _phase = microscope_infra::span!("validate.lines");
        let tables = Lines {
            addresses: image.table(),
            rows: image.table(),
            extras: image.table(),
            sequences: image.table(),
            ranges: image.table(),
            parallel,
        };

        let checks: [&(dyn Fn() -> Result<(), ImageError> + Sync); 6] = [
            &|| tables.rows(files.len()),
            &|| tables.extras(),
            &|| tables.sequences(),
            &|| tables.ranges(),
            &|| tables.statements(image.table()),
            &|| tables.boundaries(image.table()),
        ];
        if parallel {
            let results: Vec<_> = checks.par_iter().map(|check| check()).collect();
            results.into_iter().collect()
        } else {
            checks.iter().try_for_each(|check| check())
        }
    };

    let families: [(&'static str, Validation); 15] = [
        ("validate.symbols", super::symbols::validate),
        ("validate.functions", super::functions::validate),
        ("validate.unwind", super::unwind::validate),
        ("validate.facts", super::facts::validate),
        ("validate.packages", super::packages::validate),
        ("validate.types", super::types::validate),
        ("validate.locations", super::locations::validate),
        ("validate.variables", super::variables::validate),
        ("validate.calls", super::calls::validate),
        ("validate.type_facts", super::type_facts::validate),
        ("validate.resumes", super::resumes::validate),
        ("validate.declarations", super::declarations::validate),
        ("validate.python", super::python::validate),
        ("validate.v8", super::v8::validate),
        ("validate.extensions", super::extensions::validate),
    ];
    let family = |&(name, validate): &(&'static str, Validation)| {
        let _phase = microscope_infra::timings::span(
            name,
            None,
            None,
            microscope_probes::zone!("validate family"),
        );
        validate(image).map_err(malformed)
    };

    if !parallel {
        lines()?;
        return families.iter().try_for_each(family);
    }

    let (lines, families) = rayon::join(lines, || {
        families.par_iter().map(family).collect::<Vec<_>>()
    });
    lines?;
    families.into_iter().collect()
}

/// Skip Rayon fan-out on small images where thread scheduling costs more than sequential checks.
const PARALLEL_VALIDATION: usize = 1 << 20;

struct Lines<'a> {
    addresses: &'a [RowAddress],
    rows: &'a [LineRow],
    extras: &'a [LineExtra],
    sequences: &'a [LineSequence],
    ranges: &'a [LineRange],

    parallel: bool,
}

fn strictly_ordered<T: Sync, K: Ord>(items: &[T], key: impl Fn(&T) -> K + Sync) -> bool {
    items
        .par_windows(2)
        .with_min_len(1 << 14)
        .all(|pair| matches!(pair, [earlier, later] if key(earlier) < key(later)))
}

fn count<T: Sync>(items: &[T], counted: impl Fn(&T) -> bool + Sync) -> usize {
    items
        .par_iter()
        .with_min_len(1 << 14)
        .filter(|item| counted(item))
        .count()
}

impl Lines<'_> {
    fn rows(&self, files: usize) -> Result<(), ImageError> {
        if self.addresses.len() != self.rows.len() {
            return Err(malformed("rows and their addresses differ in number"));
        }

        let mut extras = 0;
        for row in self.rows {
            let file = row.file.get();
            if file != NONE && file as usize >= files {
                return Err(malformed("a row names a file that does not exist"));
            }

            if row.flags & !row_flags::ALL != 0 || row.reserved != 0 {
                return Err(malformed("a row has flags it does not define"));
            }

            let wide = row.line.get() == lines::WIDE_LINE || row.column.get() == lines::WIDE_COLUMN;
            if row.flags & row_flags::EXTRA != 0 {
                extras += 1;
            } else if wide {
                return Err(malformed("a row's wide line or column has no extra"));
            }
        }

        if extras != self.extras.len() {
            return Err(malformed("rows and their extras differ in number"));
        }

        Ok(())
    }

    fn extras(&self) -> Result<(), ImageError> {
        if !strictly_ordered(self.extras, |extra| extra.row.get()) {
            return Err(malformed("row extras are out of order"));
        }

        let agrees = |narrow: u64, wide: u64, whole: u64| {
            if narrow == wide {
                whole >= wide
            } else {
                whole == narrow
            }
        };

        for extra in self.extras {
            let row = self
                .rows
                .get(extra.row.get() as usize)
                .filter(|row| row.flags & row_flags::EXTRA != 0)
                .ok_or_else(|| malformed("an extra belongs to no row that has one"))?;
            let line = u64::from(row.line.get());
            let column = u64::from(row.column.get());
            if !agrees(line, u64::from(lines::WIDE_LINE), extra.line.get())
                || !agrees(column, u64::from(lines::WIDE_COLUMN), extra.column.get())
            {
                return Err(malformed("an extra disagrees with its row"));
            }

            let needed = row.line.get() == lines::WIDE_LINE
                || row.column.get() == lines::WIDE_COLUMN
                || extra.operation_index.get() != 0
                || extra.discriminator.get() != 0
                || extra.isa.get() != 0;
            if !needed {
                return Err(malformed("a row has an extra it does not need"));
            }
        }

        Ok(())
    }

    fn sequences(&self) -> Result<(), ImageError> {
        let mut next = 0_usize;
        for sequence in self.sequences {
            let (first, count) = (sequence.first.get() as usize, sequence.rows.get() as usize);
            if first != next || count == 0 {
                return Err(malformed("sequences do not cover the rows in order"));
            }

            next = first
                .checked_add(count)
                .filter(|end| *end <= self.rows.len())
                .ok_or_else(|| malformed("a sequence runs past the rows"))?;
            let (_, inner) = self
                .rows
                .get(first..next)
                .and_then(<[LineRow]>::split_last)
                .ok_or_else(|| malformed("a sequence runs past the rows"))?;
            if inner
                .iter()
                .any(|row| row.flags & row_flags::END_SEQUENCE != 0)
            {
                return Err(malformed("a sequence ends before its last row"));
            }
        }

        if next != self.rows.len() {
            return Err(malformed("rows lie outside every sequence"));
        }

        Ok(())
    }

    fn ranges(&self) -> Result<(), ImageError> {
        let located = |row: u32| self.rows.get(row as usize).is_some_and(lines::is_located);
        for range in self.ranges {
            if range.start.get() >= range.end.get()
                || range.statement > 1
                || !located(range.row.get())
            {
                return Err(malformed("a line range is empty or names no located row"));
            }
        }

        if !strictly_ordered(self.ranges, |range| {
            (range.start.get(), range.end.get(), range.row.get())
        }) {
            return Err(malformed("the line ranges are out of order"));
        }

        let mut prefix_max_end = 0;
        for range in self.ranges {
            prefix_max_end = prefix_max_end.max(range.end.get());
            if range.prefix_max_end.get() != prefix_max_end {
                return Err(malformed("the line ranges' running ends are wrong"));
            }
        }

        Ok(())
    }

    fn statements(&self, statements: &[StatementKey]) -> Result<(), ImageError> {
        let indexed = |row: &LineRow| {
            lines::is_public(row) && row.flags & row_flags::STATEMENT != 0 && lines::is_located(row)
        };

        if statements.len() != count(self.rows, indexed) {
            return Err(malformed("the statement index misses statements"));
        }

        if !strictly_ordered(statements, |key| {
            (key.file.get(), key.line.get(), key.row.get())
        }) {
            return Err(malformed("the statement index is out of order"));
        }

        let agrees = |key: &StatementKey| {
            let at = key.row.get() as usize;
            self.rows.get(at).is_some_and(|row| {
                indexed(row)
                    && row.file == key.file
                    && lines::row_line(self.rows, self.extras, at) == Some(key.line.get())
            })
        };
        let all = if self.parallel {
            statements.par_iter().with_min_len(1 << 14).all(agrees)
        } else {
            statements.iter().all(agrees)
        };
        if !all {
            return Err(malformed("the statement index disagrees with the rows"));
        }

        Ok(())
    }

    fn boundaries(&self, boundaries: &[ControlBoundary]) -> Result<(), ImageError> {
        let marks = |row: &LineRow| {
            lines::is_public(row)
                && row.flags & (row_flags::PROLOGUE_END | row_flags::EPILOGUE_BEGIN) != 0
        };

        if boundaries.len() != count(self.rows, marks) {
            return Err(malformed("the boundary index misses boundaries"));
        }

        if !boundaries.par_iter().with_min_len(1 << 14).all(|boundary| {
            self.rows
                .get(boundary.row.get() as usize)
                .is_some_and(marks)
        }) {
            return Err(malformed("the boundary index names a row that marks none"));
        }

        if !strictly_ordered(boundaries, |boundary| {
            let at = boundary.row.get();
            let address = self.addresses.get(at as usize);
            (address.map(|address| address.address.get()), at)
        }) {
            return Err(malformed("the boundary index is out of order"));
        }

        Ok(())
    }
}
