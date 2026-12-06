//! Deferred symbolization for recordings captured with `symbols_later`,
//! verifying on-disk binaries by content digest before falling back to build-ID
//! lookup.

use std::path::PathBuf;

use super::Profile;
use super::record::OwnedLine;
use crate::capture::CaptureBuilder;
use crate::capture::records::{FrameKind, NONE};
use crate::debug_info::{DebugFileSearch, DebugInfo, SymbolizedModule};
use crate::{ImageAddress, ModuleImage, ModuleImageId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleSymbols {
    pub module: String,

    pub source: Result<PathBuf, String>,

    pub frames: u64,
}

impl Profile {
    fn unsymbolized_modules(&self) -> Vec<u32> {
        let capture = &self.capture;
        let mut modules = capture
            .frames
            .iter()
            .enumerate()
            .filter(|(frame, row)| {
                row.kind == FrameKind::Native as u8
                    && row.module.get() != NONE
                    && capture
                        .frame_symbols
                        .get(*frame)
                        .is_none_or(|range| range.count.get() == 0)
            })
            .map(|(_, row)| row.module.get())
            .filter(|&module| {
                capture
                    .modules
                    .get(module as usize)
                    .is_some_and(|row| !capture.string(row.path.get()).starts_with('['))
            })
            .collect::<Vec<_>>();
        modules.sort_unstable();
        modules.dedup();
        modules
    }

    #[must_use]
    pub fn symbols_later(&self) -> bool {
        self.capture.setting("symbols") == Some("later")
    }

    pub fn symbolize(&mut self, options: &crate::DebugFileOptions) -> Vec<ModuleSymbols> {
        let modules = self.unsymbolized_modules();
        if modules.is_empty() {
            return Vec::new();
        }

        let _span = crate::span!("profile symbolize");
        let search = &DebugFileSearch::new(options);
        let capture = &self.capture;
        let mut builder = CaptureBuilder::new();
        builder.absorb(capture);
        let mut found = Vec::with_capacity(modules.len());

        for module in modules {
            let Some(row) = capture.modules.get(module as usize) else {
                continue;
            };
            let path = capture.string(row.path.get()).to_owned();
            let build_id = (row.build_id.get() != NONE).then(|| capture.string(row.build_id.get()));
            let new = builder.module(&path, build_id, row.digest, row.size.get());
            let frames = unsymbolized_module_frames(&builder, new);
            if frames.is_empty() {
                continue;
            }
            let pcs: Vec<ImageAddress> = frames
                .iter()
                .map(|&(_, addr)| ImageAddress::new(addr))
                .collect();
            let located = symbolize_located(&path, build_id, row.digest, &pcs, None, search);
            let count = located.as_ref().map_or(0, |(_, symbolized)| {
                apply_symbolized_module(&mut builder, new, &frames, symbolized)
            });
            found.push(ModuleSymbols {
                module: path,
                source: located.map(|(file, _)| file),
                frames: count,
            });
        }

        builder.setting("symbols", "recorded");
        self.capture = std::sync::Arc::new(builder.finish());
        found
    }
}

fn unsymbolized_module_frames(builder: &CaptureBuilder, module: u32) -> Vec<(u32, u64)> {
    builder
        .frames()
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.kind == FrameKind::Native as u8 && frame.module.get() == module)
        .filter_map(|(index, frame)| Some((u32::try_from(index).ok()?, frame.address.get())))
        .filter(|&(frame, _)| !builder.symbolized(frame))
        .collect()
}

fn apply_symbolized_module(
    builder: &mut CaptureBuilder,
    module: u32,
    frames: &[(u32, u64)],
    symbolized: &SymbolizedModule,
) -> u64 {
    let mut count = 0;
    for &(frame, address) in frames {
        let Some(lines) = symbolized.lines.get(&ImageAddress::new(address)) else {
            continue;
        };
        if lines.is_empty() {
            continue;
        }
        let inputs: Vec<_> = lines.iter().map(OwnedLine::input).collect();
        builder.symbolize(frame, module, &inputs);
        count += 1;
    }
    count
}

pub fn symbolize_located(
    path: &str,
    build_id: Option<&str>,
    digest: [u8; 16],
    addresses: &[ImageAddress],
    existing: Option<&ModuleImage>,
    search: &DebugFileSearch,
) -> Result<(PathBuf, SymbolizedModule), String> {
    let path = PathBuf::from(path);
    let mut why = match crate::debug_info::elf_file::open_checked(&path).and_then(|(file, len)| {
        let actual = crate::debug_info::elf_file::streaming_digest(&file, len)?;
        Ok((file, len, actual))
    }) {
        Ok((file, len, actual)) if actual == digest => {
            return crate::debug_info::symbolize_module_file(
                &path, &file, len, digest, addresses, existing, search,
            )
            .map(|symbolized| (path, symbolized))
            .map_err(|error| error.to_string());
        }
        Ok(_) => "its file has changed since it was recorded".to_owned(),
        Err(_) => "its file is gone".to_owned(),
    };

    let Some(build_id) = build_id.and_then(unhex) else {
        why.push_str(", and it has no build id");
        return Err(why);
    };

    let Some(file) = search.with_build_id(&build_id) else {
        why.push_str(", and no debug directory or server has its build id");
        return Err(why);
    };

    crate::debug_info::symbolize_module_bytes(&file.path, &file.data, addresses, existing, search)
        .map(|symbolized| (file.path, symbolized))
        .map_err(|error| error.to_string())
}

pub fn locate(
    path: &str,
    build_id: Option<&str>,
    digest: [u8; 16],
    id: ModuleImageId,
    search: &DebugFileSearch,
) -> Result<(PathBuf, DebugInfo), String> {
    let path = PathBuf::from(path);
    let mut why = match crate::image::backing::read_input(&path) {
        Ok((data, _)) if twox_hash::XxHash3_128::oneshot(&data).to_le_bytes() == digest => {
            return crate::debug_info::load_module_bytes(&path, &data, id, search)
                .map(|info| (path, info))
                .map_err(|error| error.to_string());
        }
        Ok(_) => "its file has changed since it was recorded".to_owned(),
        Err(_) => "its file is gone".to_owned(),
    };

    let Some(build_id) = build_id.and_then(unhex) else {
        why.push_str(", and it has no build id");
        return Err(why);
    };

    let Some(file) = search.with_build_id(&build_id) else {
        why.push_str(", and no debug directory or server has its build id");
        return Err(why);
    };

    crate::debug_info::load_module_bytes(&file.path, &file.data, id, search)
        .map(|info| (file.path, info))
        .map_err(|error| error.to_string())
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    (text.len().is_multiple_of(2) && !text.is_empty()).then_some(())?;
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernels_own_mappings_are_not_looked_for() {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(crate::model::Pid::new(1), crate::model::Tid::new(1), 0);
        let frames: Vec<u32> = ["[vdso]", "/gone/basic"]
            .into_iter()
            .map(|path| {
                let module = builder.module(path, None, [0; 16], 4096);
                builder.frame(FrameKind::Native, module, 0x10, 0)
            })
            .collect();
        let stack = builder.stack(&frames);
        builder.sample(thread, 0, 1, stack, NONE);
        let mut profile = Profile::from_capture(builder.finish());

        let found: Vec<_> = profile
            .symbolize(&crate::DebugFileOptions::default())
            .into_iter()
            .map(|module| module.module)
            .collect();
        assert_eq!(found, ["/gone/basic"]);
    }
}
