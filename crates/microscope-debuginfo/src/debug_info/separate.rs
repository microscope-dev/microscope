//! Discovery and verification of separate and supplementary debug files.
//!
//! Resolves `.build-id`, `.gnu_debuglink`, `debuginfod`, `.gnu_debugaltlink` (`dwz`),
//! and DWARF 5 `.debug_sup` files, verifying build IDs, CRC-32 checksums, and
//! architecture before accepting a candidate.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use object::{Object, ObjectSection};

use microscope_core::DebugFileOptions;

const SYSTEM_DEBUG_DIRECTORY: &str = "/usr/lib/debug";

const DEFAULT_DEBUGINFOD_TIMEOUT: Duration = Duration::from_secs(90);

const DOWNLOAD_LIMIT: u64 = 4 << 30;

#[derive(Debug, Clone, Default)]
pub struct DebugFileSearch {
    directories: Vec<PathBuf>,
    servers: Vec<String>,
    credentials: Option<Box<(String, String)>>,
    cache: Option<PathBuf>,
    timeout: Option<Duration>,
    extensions: std::sync::Arc<[std::sync::Arc<dyn crate::extension::ImageExtension>]>,
}

pub struct DebugFile {
    pub path: PathBuf,
    pub data: Vec<u8>,
}

/// Result of searching for a separate debug file.
///
/// `rejected` records the first mismatched candidate only when no valid match
/// is found, so callers can explain why a nearby `.debug` file was skipped.
#[derive(Default)]
pub struct Search {
    pub found: Option<DebugFile>,

    pub rejected: Option<(DebugFile, String)>,
}

pub enum Supplementary {
    None,
    Found(DebugFile),

    Missing(String),
}

impl DebugFileSearch {
    pub fn new(options: &DebugFileOptions) -> Self {
        // Under nextest, avoid picking up host debug directories or debuginfod
        // environment variables unless explicitly requested.
        let machine = std::env::var_os("NEXTEST_RUN_ID").is_none();
        let mut directories = options.directories.clone();
        if machine {
            if let Some(listed) = std::env::var_os("NIX_DEBUG_INFO_DIRS") {
                directories.extend(std::env::split_paths(&listed));
            }

            directories.push(PathBuf::from(SYSTEM_DEBUG_DIRECTORY));
        }

        let mut seen = std::collections::BTreeSet::new();
        directories.retain(|directory| {
            !directory.as_os_str().is_empty() && seen.insert(directory.clone())
        });
        let mut credentials = None;
        let servers = if options.debuginfod {
            let mut list = options.debuginfod_urls.clone().unwrap_or_else(|| {
                std::env::var("DEBUGINFOD_URLS")
                    .ok()
                    .filter(|_| machine)
                    .map(|urls| urls.split_whitespace().map(str::to_owned).collect())
                    .unwrap_or_default()
            });
            let allow_creds = machine
                || std::env::var_os(microscope_infra::credentials::CREDENTIALS_ENV)
                    .is_some_and(|v| !v.is_empty());
            if allow_creds && let Some(creds) = microscope_infra::credentials::load() {
                let origin = microscope_infra::credentials::normalize_origin(&creds.server);
                if !list
                    .iter()
                    .any(|u| microscope_infra::credentials::normalize_origin(u) == origin)
                {
                    list.insert(0, creds.server);
                }
                credentials = Some(Box::new((origin, creds.token)));
            }
            list
        } else {
            Vec::new()
        };

        let timeout = std::env::var("DEBUGINFOD_TIMEOUT")
            .ok()
            .and_then(|seconds| seconds.trim().parse().ok())
            .map_or(DEFAULT_DEBUGINFOD_TIMEOUT, Duration::from_secs);

        Self {
            directories,
            servers,
            credentials,
            cache: options
                .debuginfod_cache
                .clone()
                .or_else(|| default_cache().filter(|_| machine)),
            timeout: Some(timeout),
            extensions: std::sync::Arc::from([]),
        }
    }

    #[must_use]
    pub fn with_extensions(
        mut self,
        extensions: impl Into<std::sync::Arc<[std::sync::Arc<dyn crate::extension::ImageExtension>]>>,
    ) -> Self {
        self.extensions = extensions.into();
        self
    }

    #[must_use]
    pub fn extensions(&self) -> &[std::sync::Arc<dyn crate::extension::ImageExtension>] {
        &self.extensions
    }

    pub fn find<'data, R: object::ReadRef<'data>>(
        &self,
        path: &Path,
        object: &object::File<'data, R>,
    ) -> Search {
        if has_dwarf(object) {
            return Search::default();
        }
        let build_id_owned = super::macho::object_build_id(object).filter(|id| id.len() > 1);
        let debuglink = object.gnu_debuglink().ok().flatten();
        self.find_by_header(
            path,
            object.format() == object::BinaryFormat::MachO,
            object.architecture(),
            build_id_owned.as_deref(),
            debuglink,
        )
    }

    #[must_use]
    pub fn find_elf_meta(&self, path: &Path, meta: &super::elf::ElfHeaderMeta) -> Search {
        if meta.has_dwarf {
            return Search::default();
        }
        let build_id = meta.build_id.as_deref().filter(|id| id.len() > 1);
        let debuglink = meta
            .gnu_debuglink
            .as_ref()
            .map(|(name, crc)| (name.as_slice(), *crc));
        self.find_by_header(path, false, meta.architecture, build_id, debuglink)
    }

    fn find_by_header(
        &self,
        path: &Path,
        is_macho: bool,
        arch: object::Architecture,
        build_id: Option<&[u8]>,
        debuglink: Option<(&[u8], u32)>,
    ) -> Search {
        let describes = |data: &[u8]| mismatch(arch, data, build_id, None).is_none();
        let rejected = std::cell::RefCell::new(None);

        let consider = |candidate: &Path, checksum: Option<u32>| {
            let data = crate::image::backing::read_named(candidate).ok()?;
            let file = DebugFile {
                path: candidate.to_path_buf(),
                data,
            };

            match mismatch(arch, &file.data, build_id, checksum) {
                None => Some(file),
                Some(reason) => {
                    rejected.borrow_mut().get_or_insert((file, reason));
                    None
                }
            }
        };

        let found = self.find_named(path, is_macho, build_id, debuglink, consider);
        let found = found.or_else(|| build_id.and_then(|id| self.download(id, describes)));

        Search {
            rejected: found.is_none().then(|| rejected.take()).flatten(),
            found,
        }
    }

    #[must_use]
    pub fn with_build_id(&self, build_id: &[u8]) -> Option<DebugFile> {
        if build_id.len() < 2 {
            return None;
        }

        let describes = |data: &[u8]| {
            parse_debug_object(data)
                .ok()
                .and_then(|file| super::macho::object_build_id(&file))
                .as_deref()
                == Some(build_id)
        };

        self.by_build_id(build_id, describes)
            .or_else(|| self.download(build_id, describes))
    }

    fn find_named(
        &self,
        path: &Path,
        is_macho: bool,
        build_id: Option<&[u8]>,
        debuglink: Option<(&[u8], u32)>,
        consider: impl Fn(&Path, Option<u32>) -> Option<DebugFile>,
    ) -> Option<DebugFile> {
        if is_macho && let Some(found) = self.find_dsym(path, build_id, &consider) {
            return Some(found);
        }

        if let Some(id) = build_id {
            let hex = hex(id);
            let found = self.directories.iter().find_map(|directory| {
                consider(
                    &directory
                        .join(".build-id")
                        .join(&hex[..2])
                        .join(format!("{}.debug", &hex[2..])),
                    None,
                )
            });
            if found.is_some() {
                return found;
            }
        }

        if let Some((name, checksum)) = debuglink {
            let name = Path::new(OsStr::from_bytes(name));

            if name.file_name() == Some(name.as_os_str())
                && let Some(directory) = path.parent()
            {
                let mut candidates =
                    vec![directory.join(name), directory.join(".debug").join(name)];
                let relative = directory.strip_prefix("/").unwrap_or(directory);

                candidates.extend(
                    self.directories
                        .iter()
                        .map(|root| root.join(relative).join(name)),
                );
                for candidate in candidates {
                    if candidate == path {
                        continue;
                    }

                    if let Some(file) = consider(&candidate, Some(checksum)) {
                        return Some(file);
                    }
                }
            }
        }

        None
    }

    fn find_dsym(
        &self,
        path: &Path,
        build_id: Option<&[u8]>,
        consider: &impl Fn(&Path, Option<u32>) -> Option<DebugFile>,
    ) -> Option<DebugFile> {
        let file_name = path.file_name()?;
        let mut dsym_bundle = file_name.to_os_string();
        dsym_bundle.push(".dSYM");

        let mut candidates = Vec::new();
        if let Some(parent) = path.parent() {
            candidates.push(
                parent
                    .join(&dsym_bundle)
                    .join("Contents/Resources/DWARF")
                    .join(file_name),
            );
        }

        // Check beside enclosing `.app` or `.framework` bundles.
        for ancestor in path.ancestors().skip(1) {
            let Some(ext) = ancestor.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if matches!(ext, "app" | "framework")
                && let (Some(bundle_name), Some(bundle_parent)) =
                    (ancestor.file_name(), ancestor.parent())
            {
                let mut bundle_dsym = bundle_name.to_os_string();
                bundle_dsym.push(".dSYM");
                candidates.push(
                    bundle_parent
                        .join(bundle_dsym)
                        .join("Contents/Resources/DWARF")
                        .join(file_name),
                );
            }
        }

        for directory in &self.directories {
            candidates.push(
                directory
                    .join(&dsym_bundle)
                    .join("Contents/Resources/DWARF")
                    .join(file_name),
            );
            if let Some(id) = build_id {
                candidates.push(
                    directory
                        .join(format!("{}.dSYM", hex(id)))
                        .join("Contents/Resources/DWARF")
                        .join(file_name),
                );
            }
        }

        for candidate in candidates {
            if candidate == path {
                continue;
            }
            if let Some(file) = consider(&candidate, None) {
                return Some(file);
            }
        }

        None
    }

    pub fn supplementary<'data, R: object::ReadRef<'data>>(
        &self,
        path: &Path,
        object: &object::File<'data, R>,
    ) -> Supplementary {
        let link = match supplementary_link(object) {
            Ok(Some(link)) => link,
            Ok(None) => return Supplementary::None,
            Err(reason) => return Supplementary::Missing(reason),
        };

        let name = Path::new(OsStr::from_bytes(&link.name));
        let build_id = link.id.as_slice();
        let named = if link.standard {
            format!(
                "its supplementary file {} (checksum {})",
                name.display(),
                hex(build_id)
            )
        } else {
            format!(
                "its dwz supplementary file {} (build-id {})",
                name.display(),
                hex(build_id)
            )
        };

        if build_id.len() < 2 {
            return Supplementary::Missing(format!("{named} has no identifier to check"));
        }

        let describes = |data: &[u8]| supplementary_file_of(object, data, &link);
        let named_path = if name.as_os_str().is_empty() {
            None
        } else if name.is_absolute() {
            Some(name.to_path_buf())
        } else {
            fs::canonicalize(path)
                .ok()
                .and_then(|path| Some(path.parent()?.join(name)))
        };

        let found = named_path
            .and_then(|path| read_if(&path, describes))
            .or_else(|| self.by_build_id(build_id, describes))
            .or_else(|| {
                let within = name.to_str()?.split_once("/.dwz/")?.1;
                self.directories
                    .iter()
                    .find_map(|directory| read_if(&directory.join(".dwz").join(within), describes))
            })
            .or_else(|| self.download(build_id, describes));

        found.map_or_else(
            || Supplementary::Missing(format!("{named} was not found")),
            Supplementary::Found,
        )
    }

    fn by_build_id(
        &self,
        build_id: &[u8],
        describes: impl Fn(&[u8]) -> bool + Copy,
    ) -> Option<DebugFile> {
        let hex = hex(build_id);
        self.directories.iter().find_map(|directory| {
            let candidate = directory
                .join(".build-id")
                .join(&hex[..2])
                .join(format!("{}.debug", &hex[2..]));
            read_if(&candidate, describes)
        })
    }

    fn download(
        &self,
        build_id: &[u8],
        describes: impl Fn(&[u8]) -> bool + Copy,
    ) -> Option<DebugFile> {
        if self.servers.is_empty() {
            return None;
        }

        let hex = hex(build_id);
        // Scope authenticated downloads by (origin, token) hash under `auth/` with
        // owner-only permissions so private symbols never leak into the shared cache.
        let auth_cached = self.credentials.as_ref().and_then(|creds| {
            self.cache.as_ref().map(|cache| {
                cache
                    .join("auth")
                    .join(auth_cache_scope(&creds.0, &creds.1))
                    .join(&hex)
                    .join("debuginfo")
            })
        });
        if let Some(file) = auth_cached
            .as_deref()
            .and_then(|cached| read_if(cached, describes))
        {
            return Some(file);
        }

        let public_cached = self
            .cache
            .as_ref()
            .map(|cache| cache.join(&hex).join("debuginfo"));
        if let Some(file) = public_cached
            .as_deref()
            .and_then(|cached| read_if(cached, describes))
        {
            return Some(file);
        }

        let mut provider = rustls::crypto::aws_lc_rs::default_provider();
        provider
            .cipher_suites
            .retain(|suite| suite.version() == &rustls::version::TLS13);
        let tls = ureq::tls::TlsConfig::builder()
            .provider(ureq::tls::TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(std::sync::Arc::new(provider))
            .build();
        let agent = ureq::Agent::config_builder()
            .timeout_global(self.timeout)
            .tls_config(tls)
            .build()
            .new_agent();

        for server in &self.servers {
            let url = format!("{}/buildid/{hex}/debuginfo", server.trim_end_matches('/'));
            let (request, authenticated) = if let Some(creds) = &self.credentials
                && microscope_infra::credentials::normalize_origin(server) == creds.0
            {
                (
                    agent
                        .get(&url)
                        .header("authorization", &format!("Bearer {}", creds.1)),
                    true,
                )
            } else {
                (agent.get(&url), false)
            };
            let Ok(mut response) = request.call() else {
                continue;
            };

            let Ok(data) = response
                .body_mut()
                .with_config()
                .limit(DOWNLOAD_LIMIT)
                .read_to_vec()
            else {
                continue;
            };

            if !describes(&data) {
                continue;
            }

            let target = if authenticated {
                auth_cached.as_deref()
            } else {
                public_cached.as_deref()
            };
            let path = target
                .filter(|cached| {
                    if authenticated {
                        keep_private(cached, &data)
                    } else {
                        keep(cached, &data)
                    }
                })
                .map_or_else(|| PathBuf::from(&url), Path::to_path_buf);

            return Some(DebugFile { path, data });
        }

        None
    }
}

fn default_cache() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DEBUGINFOD_CACHE_PATH") {
        return Some(PathBuf::from(path));
    }

    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;

    Some(base.join("debuginfod_client"))
}

fn auth_cache_scope(origin: &str, token: &str) -> String {
    use aws_lc_rs::digest::{Context, SHA256};
    let mut ctx = Context::new(&SHA256);
    ctx.update(origin.as_bytes());
    ctx.update(b"\0");
    ctx.update(token.as_bytes());
    let digest = ctx.finish();
    let bytes = digest.as_ref();
    hex(bytes.get(..12).unwrap_or(bytes))
}

fn create_owner_only_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
    if path.exists() {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)
}

fn keep_private(path: &Path, data: &[u8]) -> bool {
    use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let Some(directory) = path.parent() else {
        return false;
    };
    if let Some(scope_dir) = directory.parent() {
        if let Some(auth_dir) = scope_dir.parent()
            && create_owner_only_dir(auth_dir).is_err()
        {
            return false;
        }
        if create_owner_only_dir(scope_dir).is_err() {
            return false;
        }
    }
    if create_owner_only_dir(directory).is_err() {
        return false;
    }

    let rng = SystemRandom::new();
    for _ in 0..8 {
        let mut raw = [0_u8; 8];
        if rng.fill(&mut raw).is_err() {
            return false;
        }
        let partial = directory.join(format!(".debuginfo.{}.partial", hex(&raw)));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&partial);
        let mut file = match file {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        };
        let kept = file
            .write_all(data)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                fs::rename(&partial, path)
            });
        if kept.is_err() {
            let _ = fs::remove_file(&partial);
        }
        return kept.is_ok();
    }
    false
}

fn keep(path: &Path, data: &[u8]) -> bool {
    let Some(directory) = path.parent() else {
        return false;
    };

    let partial = directory.join(format!(".debuginfo.{}.partial", std::process::id()));
    let kept = fs::create_dir_all(directory)
        .and_then(|()| fs::write(&partial, data))
        .and_then(|()| fs::rename(&partial, path));
    if kept.is_err() {
        let _ = fs::remove_file(&partial);
    }

    kept.is_ok()
}

fn read_if(path: &Path, describes: impl Fn(&[u8]) -> bool) -> Option<DebugFile> {
    let data = crate::image::backing::read_named(path).ok()?;
    describes(&data).then(|| DebugFile {
        path: path.to_path_buf(),
        data,
    })
}

fn parse_debug_object(data: &[u8]) -> Result<object::File<'_>, String> {
    let slice = if super::macho::is_macho_magic(data) {
        super::macho::extract_macho_slice(data).map_err(|error| error.to_string())?
    } else {
        data
    };
    object::File::parse(slice).map_err(|_| "it is not an ELF or Mach-O file".to_owned())
}

fn mismatch(
    arch: object::Architecture,
    data: &[u8],
    build_id: Option<&[u8]>,
    checksum: Option<u32>,
) -> Option<String> {
    if let Some(checksum) = checksum {
        let actual = crc32(data);
        if actual != checksum {
            return Some(format!(
                "its CRC-32 is {actual:#010x}, not the {checksum:#010x} the module's debug link \
                 records: it is from another build, or has changed since"
            ));
        }
    }

    let debug = match parse_debug_object(data) {
        Ok(debug) => debug,
        Err(reason) => return Some(reason),
    };

    if debug.architecture() != arch {
        return Some("it describes another architecture's code".to_owned());
    }

    let actual = super::macho::object_build_id(&debug);

    match build_id {
        Some(id) if checksum.is_none() && actual.as_deref() != Some(id) => Some(format!(
            "its build-id is {}, not the module's {}, so it is from another build",
            actual.as_deref().map_or_else(|| "missing".to_owned(), hex),
            hex(id)
        )),
        _ => None,
    }
}

struct SupplementaryLink {
    name: Vec<u8>,
    id: Vec<u8>,

    standard: bool,
}

fn supplementary_link<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Result<Option<SupplementaryLink>, String> {
    if let Some((name, id)) = object
        .gnu_debugaltlink()
        .map_err(|error| error.to_string())?
    {
        return Ok(Some(SupplementaryLink {
            name: name.to_vec(),
            id: id.to_vec(),
            standard: false,
        }));
    }

    Ok(debug_sup(object)?
        .filter(|sup| !sup.supplementary)
        .map(|sup| SupplementaryLink {
            name: sup.name,
            id: sup.checksum,
            standard: true,
        }))
}

struct DebugSup {
    supplementary: bool,

    name: Vec<u8>,

    checksum: Vec<u8>,
}

fn debug_sup<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Result<Option<DebugSup>, String> {
    use gimli::Reader as _;

    let Some(section) = object
        .sections()
        .find(|section| section.name_bytes() == Ok(b".debug_sup"))
    else {
        return Ok(None);
    };

    let malformed = |error: &dyn std::fmt::Display| format!("its .debug_sup is malformed: {error}");
    let data = super::compressed::read_one(Some(section), super::compressed::MOST_PER_FILE)
        .map_err(|error| malformed(&error))?;
    let endian = if object.is_little_endian() {
        gimli::RunTimeEndian::Little
    } else {
        gimli::RunTimeEndian::Big
    };

    let mut reader = gimli::EndianSlice::new(&data, endian);
    let read = |reader: &mut gimli::EndianSlice<'_, gimli::RunTimeEndian>| {
        let version = reader.read_u16()?;
        let supplementary = reader.read_u8()?;
        let name = reader.read_null_terminated_slice()?;
        let length = reader.read_uleb128()?;
        let checksum =
            reader.split(usize::try_from(length).map_err(|_| gimli::Error::BadUnsignedLeb128)?)?;
        Ok::<_, gimli::Error>((
            version,
            supplementary,
            name.slice().to_vec(),
            checksum.slice().to_vec(),
        ))
    };

    let (version, supplementary, name, checksum) =
        read(&mut reader).map_err(|error| malformed(&error))?;
    if version != 5 {
        return Err(format!(
            "its .debug_sup has version {version}, which microscope does not read"
        ));
    }

    Ok(Some(DebugSup {
        supplementary: supplementary != 0,
        name,
        checksum,
    }))
}

fn supplementary_file_of<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    data: &[u8],
    link: &SupplementaryLink,
) -> bool {
    let Ok(candidate) = parse_debug_object(data) else {
        return false;
    };

    if candidate.architecture() != object.architecture() {
        return false;
    }

    let build_id = super::macho::object_build_id(&candidate);
    if !link.standard {
        return build_id.as_deref() == Some(link.id.as_slice());
    }

    build_id.as_deref() == Some(link.id.as_slice())
        || debug_sup(&candidate)
            .ok()
            .flatten()
            .is_some_and(|sup| sup.supplementary && sup.checksum == link.id)
}

pub fn has_dwarf<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    [
        ".debug_info",
        "__debug_info",
        ".zdebug_info",
        "__zdebug_info",
    ]
    .into_iter()
    .any(|name| {
        object.section_by_name(name).is_some_and(|section| {
            section.kind() != object::SectionKind::UninitializedData && section.size() > 0
        })
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
    };

    use super::*;

    fn spawn_header_capture_server(
        status: u16,
        body: Vec<u8>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0_u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_clone.lock().unwrap().push(req);
                let header = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[test]
    fn debuginfod_sends_bearer_only_to_matching_credentials_origin() {
        let (third_party_url, third_party_reqs) = spawn_header_capture_server(404, Vec::new());
        let (authed_url, authed_reqs) = spawn_header_capture_server(200, b"PAYLOAD".to_vec());

        let tmp =
            std::env::temp_dir().join(format!("ms-debuginfod-auth-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);

        let search = DebugFileSearch {
            directories: Vec::new(),
            servers: vec![third_party_url, authed_url.clone()],
            credentials: Some(Box::new((
                microscope_infra::credentials::normalize_origin(&authed_url),
                "msu_secret_debuginfod_token".to_owned(),
            ))),
            cache: Some(tmp.join("cache")),
            timeout: Some(Duration::from_secs(5)),
            extensions: std::sync::Arc::from([]),
        };
        let found = search
            .download(&[0xaa, 0xbb, 0xcc, 0xdd], |data| data == b"PAYLOAD")
            .unwrap();
        let cached_mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(&found.path).unwrap().permissions(),
        ) & 0o777;
        let cached_in_auth = found.path.starts_with(tmp.join("cache").join("auth"));
        let shared_exists = tmp
            .join("cache")
            .join("aabbccdd")
            .join("debuginfo")
            .exists();
        let _ = fs::remove_dir_all(&tmp);

        assert!(
            cached_in_auth,
            "private download must be scoped under auth/: {:?}",
            found.path
        );
        assert!(
            !shared_exists,
            "private download must not be written to shared cache"
        );
        assert_eq!(cached_mode, 0o600);
        let tp = third_party_reqs.lock().unwrap().clone();
        assert_eq!(tp.len(), 1);
        assert!(
            !tp[0].to_ascii_lowercase().contains("authorization:"),
            "bearer token must NEVER be leaked to third-party debuginfod servers: {}",
            tp[0]
        );
        let au = authed_reqs.lock().unwrap().clone();
        assert_eq!(au.len(), 1);
        assert!(
            au[0]
                .to_ascii_lowercase()
                .contains("authorization: bearer msu_secret_debuginfod_token"),
            "bearer token must be sent to matching credentials origin: {}",
            au[0]
        );
    }
}
