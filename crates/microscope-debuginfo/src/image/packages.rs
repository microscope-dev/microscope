use rayon::slice::ParallelSliceMut as _;

use super::index;
use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, TableKind};
use microscope_core::FunctionId;

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct PackagesBlob {
    pub packages: Vec<PackageEntry>,
    pub packaged: Vec<Option<(u32, u32)>>,
    pub locals: Vec<LocalNameEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct PackageEntry {
    pub path: u32,
    pub name: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct LocalNameEntry {
    pub hash: u32,
    pub name: u32,
    pub value: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the packages do not fit an image")]
pub struct TooMany;

pub fn add_to<'s>(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    packages: impl IntoIterator<Item = (&'s str, &'s str)>,
    names: &[Option<(&str, String)>],
) -> Result<(), TooMany> {
    let mut push = |text: &str| strings.push(text).ok_or(TooMany);

    let mut paths = packages.into_iter().collect::<Vec<_>>();
    paths.reverse();
    paths.sort_by_key(|(path, _)| *path);
    paths.dedup_by_key(|(path, _)| *path);
    let packages = paths
        .into_iter()
        .map(|(path, name)| {
            Ok(PackageEntry {
                path: push(path)?.0,
                name: push(name)?.0,
            })
        })
        .collect::<Result<Vec<_>, TooMany>>()?;

    let mut locals = Vec::new();
    let mut records = Vec::with_capacity(names.len());
    for (function, name) in names.iter().enumerate() {
        records.push(match name {
            Some((package, local)) => {
                let local_id = push(local)?;
                let function = u32::try_from(function).map_err(|_| TooMany)?;
                locals.push(LocalNameEntry {
                    hash: index::hash(local.as_bytes()),
                    name: local_id.0,
                    value: function,
                });
                Some((push(package)?.0, local_id.0))
            }
            None => None,
        });
    }

    if packages.is_empty() && locals.is_empty() {
        return Ok(());
    }

    locals.par_sort_unstable_by_key(|entry| (entry.hash, entry.value, entry.name));
    locals.dedup_by_key(|entry| (entry.hash, entry.value, entry.name));

    builder
        .rkyv(
            TableKind::Packages,
            &PackagesBlob {
                packages,
                packaged: records,
                locals,
            },
        )
        .map_err(|_| TooMany)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct PackageView<'a> {
    strings: Strings<'a>,
    data: &'a PackagesBlob,
}

impl<'a> PackageView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .packages
            .get_or_init(|| image.decode_rkyv(TableKind::Packages).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub const fn packaged_len(self) -> usize {
        self.data.packaged.len()
    }

    #[must_use]
    pub fn package_name(self, path: &str) -> Option<&'a str> {
        let index = self
            .data
            .packages
            .binary_search_by(|package| {
                self.strings.bytes(StrId(package.path)).cmp(path.as_bytes())
            })
            .ok()?;
        Some(self.strings.get(StrId(self.data.packages.get(index)?.name)))
    }

    #[must_use]
    pub fn packaged_name(self, function: FunctionId) -> Option<(&'a str, &'a str)> {
        let (package, local) = (*self.data.packaged.get(function.index())?)?;
        Some((
            self.strings.get(StrId(package)),
            self.strings.get(StrId(local)),
        ))
    }

    pub fn with_local_name(self, local: &str) -> impl Iterator<Item = FunctionId> + 'a {
        let wanted = index::hash(local.as_bytes());
        let first = self
            .data
            .locals
            .partition_point(|entry| entry.hash < wanted);
        let rest = self.data.locals.get(first..).unwrap_or_default();
        let matching = rest
            .get(..rest.partition_point(|entry| entry.hash == wanted))
            .unwrap_or_default();
        let local = local.as_bytes().to_vec();
        matching
            .iter()
            .filter(move |entry| self.strings.bytes(StrId(entry.name)) == local)
            .map(|entry| FunctionId::new(entry.value))
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<PackagesBlob>(TableKind::Packages)? else {
        return Ok(());
    };
    let strings = image.strings();
    if !blob.packages.iter().all(|package| {
        strings.contains(StrId(package.path.to_native()))
            && strings.contains(StrId(package.name.to_native()))
    }) || !blob.packages.is_sorted_by(|earlier, later| {
        strings.bytes(StrId(earlier.path.to_native()))
            < strings.bytes(StrId(later.path.to_native()))
    }) {
        return Err("a package is malformed or out of order".into());
    }

    let functions = image.table::<super::functions::FunctionRecord>().len();
    let records = blob.packaged.as_slice();
    if !(records.is_empty() || records.len() == functions)
        || !records.iter().all(|record| {
            record.as_ref().is_none_or(|pair| {
                strings.contains(StrId(pair.0.to_native()))
                    && strings.contains(StrId(pair.1.to_native()))
            })
        })
    {
        return Err("a packaged name is malformed".into());
    }

    let locals = blob.locals.as_slice();
    let named = records
        .iter()
        .filter(|record| record.as_ref().is_some())
        .count();
    let mut seen = vec![false; records.len()];
    let valid_locals = locals.iter().all(|entry| {
        let name = StrId(entry.name.to_native());
        let value = entry.value.to_native() as usize;
        strings.contains(name)
            && value < records.len()
            && entry.hash.to_native() == index::hash(strings.bytes(name))
    }) && locals.is_sorted_by(|earlier, later| {
        (
            earlier.hash.to_native(),
            earlier.value.to_native(),
            earlier.name.to_native(),
        ) < (
            later.hash.to_native(),
            later.value.to_native(),
            later.name.to_native(),
        )
    });
    if !valid_locals
        || locals.len() != named
        || !locals.iter().all(|entry| {
            let function = entry.value.to_native() as usize;
            seen.get_mut(function)
                .is_some_and(|seen| !std::mem::replace(seen, true))
                && records
                    .get(function)
                    .and_then(|record| record.as_ref())
                    .is_some_and(|pair| pair.1.to_native() == entry.name.to_native())
        })
    {
        return Err("the local name index disagrees".into());
    }

    Ok(())
}
