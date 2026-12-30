use std::sync::Arc;

use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, TableKind};
use microscope_core::{AddressRange, CodeInstanceId, ImageAddress, ResumePoint, ResumePoints};

pub type Decoded = (CodeInstanceId, Result<ResumePoints, Arc<str>>);

pub type Held = ((u64, u64), Vec<AddressRange<ImageAddress>>);

#[derive(Debug, Clone, Default)]
pub struct Resumes {
    pub points: Vec<Decoded>,

    pub held: Vec<Held>,
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ResumesBlob {
    pub records: Vec<ResumeEntry>,
    pub held: Vec<HeldEntry>,
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ResumeEntry {
    pub instance: u32,
    pub body: ResumeBody,
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum ResumeBody {
    Valid {
        dispatch: Vec<(u64, u64)>,
        points: Vec<ResumePointEntry>,
    },
    Malformed(u32),
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ResumePointEntry {
    pub state: u64,
    pub address: u64,
    pub resumption: Vec<(u64, u64)>,
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct HeldEntry {
    pub offset: u64,
    pub state: u64,
    pub ranges: Vec<(u64, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the resume points do not fit an image")]
pub struct TooMany;

const fn to_range((start, end): (u64, u64)) -> AddressRange<ImageAddress> {
    AddressRange {
        start: ImageAddress::new(start),
        end: ImageAddress::new(end),
    }
}

fn encode_ranges(ranges: &[AddressRange<ImageAddress>]) -> Vec<(u64, u64)> {
    ranges
        .iter()
        .map(|range| (range.start.get(), range.end.get()))
        .collect()
}

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    resumes: &Resumes,
) -> Result<(), TooMany> {
    if resumes.points.is_empty() && resumes.held.is_empty() {
        return Ok(());
    }

    let mut sorted = resumes.points.iter().collect::<Vec<_>>();
    sorted.sort_by_key(|(instance, _)| *instance);
    let mut records = Vec::with_capacity(sorted.len());
    for (instance, decoded) in sorted {
        let body = match decoded {
            Ok(decoded) => ResumeBody::Valid {
                dispatch: encode_ranges(&decoded.dispatch),
                points: decoded
                    .points
                    .iter()
                    .map(|point| ResumePointEntry {
                        state: point.state,
                        address: point.address.get(),
                        resumption: encode_ranges(&point.resumption),
                    })
                    .collect(),
            },
            Err(why) => ResumeBody::Malformed(strings.push(why).ok_or(TooMany)?.0),
        };
        records.push(ResumeEntry {
            instance: instance.get(),
            body,
        });
    }

    let mut held = resumes.held.iter().rev().collect::<Vec<_>>();
    held.sort_by_key(|(key, _)| *key);
    held.dedup_by_key(|(key, _)| *key);
    let held = held
        .into_iter()
        .map(|((offset, state), code)| HeldEntry {
            offset: *offset,
            state: *state,
            ranges: encode_ranges(code),
        })
        .collect();

    builder
        .rkyv(TableKind::Resumes, &ResumesBlob { records, held })
        .map_err(|_| TooMany)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct ResumeView<'a> {
    strings: Strings<'a>,
    data: &'a ResumesBlob,
}

impl<'a> ResumeView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .resumes
            .get_or_init(|| image.decode_rkyv(TableKind::Resumes).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub fn resume_points(self, instance: CodeInstanceId) -> Option<Result<ResumePoints, Arc<str>>> {
        let found = self
            .data
            .records
            .binary_search_by_key(&instance.get(), |record| record.instance)
            .ok()?;
        let record = self.data.records.get(found)?;
        match &record.body {
            ResumeBody::Malformed(why) => Some(Err(self.strings.get(StrId(*why)).into())),
            ResumeBody::Valid { dispatch, points } => Some(Ok(ResumePoints {
                dispatch: dispatch.iter().copied().map(to_range).collect(),
                points: points
                    .iter()
                    .map(|point| ResumePoint {
                        state: point.state,
                        address: ImageAddress::new(point.address),
                        resumption: point.resumption.iter().copied().map(to_range).collect(),
                    })
                    .collect(),
            })),
        }
    }

    pub fn resume_code(
        self,
    ) -> impl Iterator<Item = (AddressRange<ImageAddress>, CodeInstanceId)> + 'a {
        self.data.records.iter().flat_map(|record| {
            let instance = CodeInstanceId::new(record.instance);
            let (dispatch, points): (&[(u64, u64)], &[ResumePointEntry]) = match &record.body {
                ResumeBody::Valid { dispatch, points } => (dispatch, points),
                ResumeBody::Malformed(_) => (&[], &[]),
            };

            dispatch
                .iter()
                .copied()
                .chain(
                    points
                        .iter()
                        .flat_map(|point| point.resumption.iter().copied()),
                )
                .map(to_range)
                .filter(|range| range.start < range.end)
                .map(move |range| (range, instance))
        })
    }

    #[must_use]
    pub fn held(
        self,
        offset: u64,
        state: u64,
    ) -> Option<impl ExactSizeIterator<Item = AddressRange<ImageAddress>> + 'a> {
        let found = self
            .data
            .held
            .binary_search_by_key(&(offset, state), |held| (held.offset, held.state))
            .ok()?;
        let held = self.data.held.get(found)?;
        Some(held.ranges.iter().copied().map(to_range))
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<ResumesBlob>(TableKind::Resumes)? else {
        return Ok(());
    };
    let strings = image.strings();
    let instances = image.table::<super::functions::InstanceRecord>().len();
    if !blob.records.iter().all(|record| {
        (record.instance.to_native() as usize) < instances
            && match &record.body {
                ArchivedResumeBody::Valid { .. } => true,
                ArchivedResumeBody::Malformed(why) => strings.contains(StrId(why.to_native())),
            }
    }) || !blob
        .records
        .is_sorted_by(|earlier, later| earlier.instance.to_native() < later.instance.to_native())
    {
        return Err("a coroutine's resume points are malformed".into());
    }

    if !blob.held.is_sorted_by(|earlier, later| {
        (earlier.offset.to_native(), earlier.state.to_native())
            < (later.offset.to_native(), later.state.to_native())
    }) {
        return Err("a held range is malformed".into());
    }

    Ok(())
}
