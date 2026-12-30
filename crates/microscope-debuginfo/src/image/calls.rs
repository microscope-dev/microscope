//! DWARF call-site metadata (`DW_TAG_call_site`) for entry-value recovery and tail-call chains.

use std::sync::Arc;

use super::locations::{ExpressionId, LocationListId};
use super::strings::{StrId, Strings, StringsBuilder};
use super::variables::{Metadata, MetadataAbsence};
use super::{Builder, Image, NONE, TableKind};
use crate::debug_info::TailJump;
use microscope_core::ImageAddress;

#[derive(Debug, Clone)]
pub struct CallingFunction {
    pub name: Option<Arc<str>>,
    pub frame_base: Metadata<LocationListId>,

    pub tail_calls_described: bool,
    pub tail_calls: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteTarget {
    Code(ImageAddress),
    Symbol(Arc<str>),

    Computed(Result<LocationListId, Arc<str>>),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteParameter {
    pub register: Option<u16>,

    pub parameter: Option<u64>,
    pub value: Option<ExpressionId>,

    pub data_value: Option<ExpressionId>,
}

#[derive(Debug, Clone)]
pub struct CallSite {
    pub function: u32,

    pub return_address: Option<ImageAddress>,
    pub target: SiteTarget,

    pub enters: Option<u32>,

    pub jump: Option<TailJump>,
    pub parameters: Vec<SiteParameter>,
    pub malformed: Option<Arc<str>>,
}

#[derive(Debug, Clone, Default)]
pub struct Calls {
    pub functions: Vec<CallingFunction>,
    pub sites: Vec<CallSite>,
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct CallsBlob {
    pub functions: Vec<CallingFunctionEntry>,
    pub tail_calls: Vec<u32>,
    pub sites: Vec<CallSiteEntry>,
    pub parameters: Vec<SiteParameterEntry>,
    pub returns: Vec<(u64, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct CallingFunctionEntry {
    pub name: Option<u32>,
    pub frame_base: FrameBaseEntry,
    pub tail_calls_first: u32,
    pub tail_calls_count: u32,
    pub tail_calls_described: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum FrameBaseEntry {
    Location(u32),
    NoLocation,
    NoFrameBase,
    NotApplicable,
    Malformed(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct CallSiteEntry {
    pub function: u32,
    pub return_address: Option<u64>,
    pub target: SiteTargetEntry,
    pub enters: Option<u32>,
    pub jump: Option<(u64, u64)>,
    pub parameters_first: u32,
    pub parameters_count: u32,
    pub malformed: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) enum SiteTargetEntry {
    Unknown,
    Code(u64),
    Symbol(u32),
    Computed(u32),
    ComputedMalformed(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct SiteParameterEntry {
    pub register: Option<u16>,
    pub parameter: Option<u64>,
    pub value: Option<u32>,
    pub data_value: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the call sites do not fit an image")]
pub struct TooMany;

fn number(count: usize) -> Result<u32, TooMany> {
    u32::try_from(count)
        .ok()
        .filter(|count| *count < NONE)
        .ok_or(TooMany)
}

fn text(strings: &mut StringsBuilder, text: &str) -> Result<u32, TooMany> {
    strings.push(text).map(|id| id.0).ok_or(TooMany)
}

fn slice_bounds(first: u32, count: u32, len: usize) -> bool {
    (first as usize)
        .checked_add(count as usize)
        .is_some_and(|end| end <= len)
}

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    calls: &Calls,
) -> Result<(), TooMany> {
    if calls.functions.is_empty() && calls.sites.is_empty() {
        return Ok(());
    }

    let mut functions = Vec::with_capacity(calls.functions.len());
    let mut tail_calls = Vec::new();
    for function in &calls.functions {
        let frame_base = match &function.frame_base {
            Metadata::Value(list) => FrameBaseEntry::Location(list.0),
            Metadata::Absent(MetadataAbsence::NoLocation) => FrameBaseEntry::NoLocation,
            Metadata::Absent(MetadataAbsence::NoFrameBase) => FrameBaseEntry::NoFrameBase,
            Metadata::Absent(MetadataAbsence::NotApplicable) => FrameBaseEntry::NotApplicable,
            Metadata::Malformed(why) => FrameBaseEntry::Malformed(text(strings, why)?),
        };
        functions.push(CallingFunctionEntry {
            name: function
                .name
                .as_deref()
                .map(|name| text(strings, name))
                .transpose()?,
            frame_base,
            tail_calls_first: number(tail_calls.len())?,
            tail_calls_count: number(function.tail_calls.len())?,
            tail_calls_described: function.tail_calls_described,
        });
        tail_calls.extend_from_slice(&function.tail_calls);
        number(tail_calls.len())?;
    }

    let mut sites = Vec::with_capacity(calls.sites.len());
    let mut parameters = Vec::new();
    let mut returns = Vec::new();
    for (index, site) in calls.sites.iter().enumerate() {
        if let Some(address) = site.return_address {
            returns.push((address.get(), number(index)?));
        }

        let target = match &site.target {
            SiteTarget::Unknown => SiteTargetEntry::Unknown,
            SiteTarget::Code(address) => SiteTargetEntry::Code(address.get()),
            SiteTarget::Symbol(name) => SiteTargetEntry::Symbol(text(strings, name)?),
            SiteTarget::Computed(Ok(list)) => SiteTargetEntry::Computed(list.0),
            SiteTarget::Computed(Err(why)) => {
                SiteTargetEntry::ComputedMalformed(text(strings, why)?)
            }
        };

        sites.push(CallSiteEntry {
            function: site.function,
            return_address: site.return_address.map(ImageAddress::get),
            target,
            enters: site.enters,
            jump: site
                .jump
                .map(|jump| (jump.instruction.get(), jump.lookup.get())),
            parameters_first: number(parameters.len())?,
            parameters_count: number(site.parameters.len())?,
            malformed: site
                .malformed
                .as_deref()
                .map(|why| text(strings, why))
                .transpose()?,
        });
        parameters.extend(site.parameters.iter().map(|parameter| SiteParameterEntry {
            register: parameter.register,
            parameter: parameter.parameter,
            value: parameter.value.map(|id| id.0),
            data_value: parameter.data_value.map(|id| id.0),
        }));
        number(parameters.len())?;
    }

    returns.sort_unstable();
    builder
        .rkyv(
            TableKind::Calls,
            &CallsBlob {
                functions,
                tail_calls,
                sites,
                parameters,
                returns,
            },
        )
        .map_err(|_| TooMany)?;

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SiteId(pub u32);

#[derive(Debug, Clone, Copy)]
pub struct CallView<'a> {
    strings: Strings<'a>,
    data: &'a CallsBlob,
}

impl<'a> CallView<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .calls
            .get_or_init(|| image.decode_rkyv(TableKind::Calls).unwrap_or_default());
        Self {
            strings: image.strings(),
            data,
        }
    }

    #[must_use]
    pub const fn function_count(self) -> usize {
        self.data.functions.len()
    }

    #[must_use]
    pub const fn site_count(self) -> usize {
        self.data.sites.len()
    }

    #[must_use]
    pub fn function(self, function: u32) -> Calling<'a> {
        const UNDESCRIBED: CallingFunctionEntry = CallingFunctionEntry {
            name: None,
            frame_base: FrameBaseEntry::NoFrameBase,
            tail_calls_first: 0,
            tail_calls_count: 0,
            tail_calls_described: false,
        };

        Calling {
            view: self,
            record: self
                .data
                .functions
                .get(function as usize)
                .unwrap_or(&UNDESCRIBED),
        }
    }

    #[must_use]
    pub fn site(self, id: SiteId) -> Option<Site<'a>> {
        Some(Site {
            view: self,
            record: self.data.sites.get(id.0 as usize)?,
        })
    }

    pub fn returning_to(self, address: ImageAddress) -> impl Iterator<Item = SiteId> + 'a {
        let first = self
            .data
            .returns
            .partition_point(|&(key, _)| key < address.get());
        self.data
            .returns
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(move |&&(key, _)| key == address.get())
            .map(|&(_, value)| SiteId(value))
    }

    fn text(self, id: u32) -> Arc<str> {
        self.strings.get(StrId(id)).into()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Calling<'a> {
    view: CallView<'a>,
    record: &'a CallingFunctionEntry,
}

impl<'a> Calling<'a> {
    #[must_use]
    pub fn name(self) -> Option<Arc<str>> {
        self.record.name.map(|name| self.view.text(name))
    }

    #[must_use]
    pub fn frame_base(self) -> Metadata<LocationListId> {
        match self.record.frame_base {
            FrameBaseEntry::Location(list) => Metadata::Value(LocationListId(list)),
            FrameBaseEntry::NoLocation => Metadata::Absent(MetadataAbsence::NoLocation),
            FrameBaseEntry::NoFrameBase => Metadata::Absent(MetadataAbsence::NoFrameBase),
            FrameBaseEntry::NotApplicable => Metadata::Absent(MetadataAbsence::NotApplicable),
            FrameBaseEntry::Malformed(why) => Metadata::Malformed(self.view.text(why)),
        }
    }

    #[must_use]
    pub const fn tail_calls_described(self) -> bool {
        self.record.tail_calls_described
    }

    #[must_use]
    pub fn tail_calls(self) -> impl ExactSizeIterator<Item = SiteId> + 'a {
        let first = self.record.tail_calls_first as usize;
        let end = first + self.record.tail_calls_count as usize;
        self.view
            .data
            .tail_calls
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .map(|&site| SiteId(site))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Site<'a> {
    view: CallView<'a>,
    record: &'a CallSiteEntry,
}

impl<'a> Site<'a> {
    #[must_use]
    pub const fn function(self) -> u32 {
        self.record.function
    }

    #[must_use]
    pub fn return_address(self) -> Option<ImageAddress> {
        self.record.return_address.map(ImageAddress::new)
    }

    #[must_use]
    pub fn target(self) -> SiteTarget {
        match self.record.target {
            SiteTargetEntry::Unknown => SiteTarget::Unknown,
            SiteTargetEntry::Code(address) => SiteTarget::Code(ImageAddress::new(address)),
            SiteTargetEntry::Symbol(name) => SiteTarget::Symbol(self.view.text(name)),
            SiteTargetEntry::Computed(list) => SiteTarget::Computed(Ok(LocationListId(list))),
            SiteTargetEntry::ComputedMalformed(why) => {
                SiteTarget::Computed(Err(self.view.text(why)))
            }
        }
    }

    #[must_use]
    pub const fn enters(self) -> Option<u32> {
        self.record.enters
    }

    #[must_use]
    pub const fn jump(self) -> Option<TailJump> {
        match self.record.jump {
            Some((instruction, lookup)) => Some(TailJump {
                instruction: ImageAddress::new(instruction),
                lookup: ImageAddress::new(lookup),
            }),
            None => None,
        }
    }

    #[must_use]
    pub fn parameters(self) -> impl ExactSizeIterator<Item = SiteParameter> + 'a {
        let first = self.record.parameters_first as usize;
        let end = first + self.record.parameters_count as usize;
        self.view
            .data
            .parameters
            .get(first..end)
            .unwrap_or_default()
            .iter()
            .map(|parameter| SiteParameter {
                register: parameter.register,
                parameter: parameter.parameter,
                value: parameter.value.map(ExpressionId),
                data_value: parameter.data_value.map(ExpressionId),
            })
    }

    #[must_use]
    pub fn malformed(self) -> Option<Arc<str>> {
        self.record.malformed.map(|why| self.view.text(why))
    }
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<CallsBlob>(TableKind::Calls)? else {
        return Ok(());
    };
    let lists = image.table::<super::locations::LocationListRecord>().len();
    let expressions = image.table::<super::locations::ExpressionRecord>().len();
    let strings = image.strings();
    let functions = blob.functions.len();
    let sites = blob.sites.len();

    if !blob.functions.iter().all(|function| {
        function
            .name
            .as_ref()
            .is_none_or(|id| strings.contains(StrId(id.to_native())))
            && match &function.frame_base {
                ArchivedFrameBaseEntry::Location(list) => (list.to_native() as usize) < lists,
                ArchivedFrameBaseEntry::NoLocation
                | ArchivedFrameBaseEntry::NoFrameBase
                | ArchivedFrameBaseEntry::NotApplicable => true,
                ArchivedFrameBaseEntry::Malformed(why) => strings.contains(StrId(why.to_native())),
            }
            && slice_bounds(
                function.tail_calls_first.to_native(),
                function.tail_calls_count.to_native(),
                blob.tail_calls.len(),
            )
    }) {
        return Err("a calling function is malformed".into());
    }

    if !blob
        .tail_calls
        .iter()
        .all(|site| (site.to_native() as usize) < sites)
    {
        return Err("a tail call names no site".into());
    }

    if !blob.parameters.iter().all(|parameter| {
        parameter
            .value
            .as_ref()
            .is_none_or(|id| (id.to_native() as usize) < expressions)
            && parameter
                .data_value
                .as_ref()
                .is_none_or(|id| (id.to_native() as usize) < expressions)
    }) {
        return Err("a call site's parameter is malformed".into());
    }

    if !blob.sites.iter().all(|site| {
        (site.function.to_native() as usize) < functions
            && site
                .enters
                .as_ref()
                .is_none_or(|id| (id.to_native() as usize) < functions)
            && slice_bounds(
                site.parameters_first.to_native(),
                site.parameters_count.to_native(),
                blob.parameters.len(),
            )
            && site
                .malformed
                .as_ref()
                .is_none_or(|id| strings.contains(StrId(id.to_native())))
            && match &site.target {
                ArchivedSiteTargetEntry::Unknown | ArchivedSiteTargetEntry::Code(_) => true,
                ArchivedSiteTargetEntry::Symbol(id)
                | ArchivedSiteTargetEntry::ComputedMalformed(id) => {
                    strings.contains(StrId(id.to_native()))
                }
                ArchivedSiteTargetEntry::Computed(list) => (list.to_native() as usize) < lists,
            }
    }) {
        return Err("a call site is malformed".into());
    }

    if !blob.returns.is_sorted_by(|earlier, later| {
        (earlier.0.to_native(), earlier.1.to_native()) < (later.0.to_native(), later.1.to_native())
    }) || !blob.returns.iter().all(|entry| {
        blob.sites
            .get(entry.1.to_native() as usize)
            .is_some_and(|site| {
                site.return_address
                    .as_ref()
                    .is_some_and(|addr| addr.to_native() == entry.0.to_native())
            })
    }) || blob
        .sites
        .iter()
        .filter(|site| site.return_address.as_ref().is_some())
        .count()
        != blob.returns.len()
    {
        return Err("the index of where calls return is malformed".into());
    }

    Ok(())
}
