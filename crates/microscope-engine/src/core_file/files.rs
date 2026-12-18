use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use object::ReadCache;

use super::elf::elf_build_id;
use super::macho::macho_uuid_from_reader;
use crate::{Error, Result};

pub(crate) struct ModuleFile {
    pub(crate) path: PathBuf,
    pub(crate) data: Vec<u8>,
    pub(crate) inode: u64,
    pub(crate) searched: bool,
}

pub(crate) struct ModuleLocator {
    sysroot: Option<Sysroot>,
    directories: Vec<ModuleDirectory>,
}

struct Sysroot {
    path: PathBuf,
    directory: OwnedFd,
}

struct ModuleDirectory {
    path: PathBuf,
    build_ids: OnceCell<BTreeMap<Vec<u8>, Vec<PathBuf>>>,
}

impl ModuleLocator {
    pub(crate) fn new(sysroot: Option<&Path>, directories: &[PathBuf]) -> Result<Self> {
        let unusable = |path: &Path, error| Error::CoreModuleSearch {
            path: path.to_owned(),
            error,
        };

        let sysroot = sysroot
            .map(|path| {
                crate::backend::open_sysroot(path)
                    .map(|directory| Sysroot {
                        path: path.to_owned(),
                        directory,
                    })
                    .map_err(|error| unusable(path, error))
            })
            .transpose()?;

        let directories = directories
            .iter()
            .map(|path| match fs::metadata(path) {
                Ok(metadata) if metadata.is_dir() => Ok(ModuleDirectory {
                    path: path.clone(),
                    build_ids: OnceCell::new(),
                }),
                Ok(_) => Err(unusable(
                    path,
                    io::Error::from(io::ErrorKind::NotADirectory),
                )),
                Err(error) => Err(unusable(path, error)),
            })
            .collect::<Result<_>>()?;

        Ok(Self {
            sysroot,
            directories,
        })
    }

    pub(crate) fn named<'a>(
        &'a self,
        recorded: &'a Path,
    ) -> impl Iterator<Item = Result<ModuleFile>> + 'a {
        let rooted = std::iter::once_with(move || {
            self.sysroot
                .as_ref()
                .map_or_else(|| open(recorded, false), |sysroot| sysroot.open(recorded))
        });
        let named = recorded.file_name().into_iter().flat_map(move |name| {
            self.directories
                .iter()
                .map(move |directory| open(&directory.path.join(name), true))
        });
        rooted.chain(named).filter_map(Result::transpose)
    }

    pub(crate) fn with_build_id<'a>(
        &'a self,
        build_id: &'a [u8],
    ) -> impl Iterator<Item = Result<ModuleFile>> + 'a {
        self.directories
            .iter()
            .flat_map(move |directory| {
                directory
                    .build_ids()
                    .get(build_id)
                    .into_iter()
                    .flatten()
                    .map(|path| open(path, true))
            })
            .filter_map(Result::transpose)
    }

    pub(crate) fn absence(&self) -> String {
        let mut text = self.sysroot.as_ref().map_or_else(
            || "no longer exists".to_owned(),
            |sysroot| {
                format!(
                    "does not exist under the sysroot {}",
                    sysroot.path.display()
                )
            },
        );
        if !self.directories.is_empty() {
            text.push_str(", and no module path holds a file matching it");
        }

        text
    }
}

impl Sysroot {
    fn open(&self, recorded: &Path) -> Result<Option<ModuleFile>> {
        let display = self
            .path
            .join(recorded.strip_prefix("/").unwrap_or(recorded));
        let opened = crate::backend::open_in_sysroot(&self.directory, &self.path, recorded);
        read_opened(&display, opened, false)
    }
}

impl ModuleDirectory {
    fn build_ids(&self) -> &BTreeMap<Vec<u8>, Vec<PathBuf>> {
        self.build_ids.get_or_init(|| {
            let mut paths = fs::read_dir(&self.path)
                .into_iter()
                .flatten()
                .filter_map(|entry| Some(entry.ok()?.path()))
                .collect::<Vec<_>>();
            paths.sort();
            let mut build_ids = BTreeMap::<_, Vec<_>>::new();
            for path in paths {
                if let Some(build_id) = file_build_id(&path) {
                    build_ids.entry(build_id).or_default().push(path);
                }
            }

            build_ids
        })
    }
}

fn file_build_id(path: &Path) -> Option<Vec<u8>> {
    let (file, _, read_path) = crate::backend::open_regular_path(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }

    let cache = ReadCache::new(File::open(&read_path).ok()?);
    if let Some(id) = elf_build_id(&cache) {
        return Some(id.to_vec());
    }
    macho_uuid_from_reader(&cache, file.metadata().ok()?.len()).map(|uuid| uuid.to_vec())
}

pub(crate) fn open_explicit(path: &Path) -> Result<ModuleFile> {
    open(path, false)?.ok_or_else(|| Error::CoreModuleRead {
        path: path.to_owned(),
        error: io::Error::from(io::ErrorKind::NotFound),
    })
}

fn open(path: &Path, searched: bool) -> Result<Option<ModuleFile>> {
    read_opened(path, crate::backend::open_regular_path(path), searched)
}

fn read_opened(
    display: &Path,
    opened: io::Result<(File, PathBuf, PathBuf)>,
    searched: bool,
) -> Result<Option<ModuleFile>> {
    let unreadable = |error| Error::CoreModuleRead {
        path: display.to_owned(),
        error,
    };

    let (file, canonical_path, read_path) = match opened {
        Ok(opened) => opened,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(unreadable(error)),
    };

    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() && searched {
        return Ok(None);
    }

    if !metadata.is_file() {
        return Err(unreadable(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        )));
    }

    let (data, _) = crate::image::backing::read_input(&read_path).map_err(unreadable)?;

    Ok(Some(ModuleFile {
        path: canonical_path,
        data,
        inode: metadata.ino(),
        searched,
    }))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
