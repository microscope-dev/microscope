use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::super::terminal::ColorChoice;
use super::{
    Config, ConfigError, DEFAULTS, Deserialize, FileKind, FollowMode, Launch, MAX_FILE_BYTES,
    Origin, Serialize, Step, Trust, explain, locate,
};
use microscope_engine::suggest;

#[derive(Clone, Debug)]
pub struct File {
    pub kind: FileKind,
    pub path: PathBuf,
    pub text: String,
    pub(super) table: toml::Table,
}

#[derive(Clone, Debug)]
pub struct Files {
    pub root: PathBuf,

    pub user: Option<PathBuf>,
    pub project: PathBuf,
    pub local: PathBuf,

    pub enabled: bool,

    pub read: Vec<File>,

    /// What `--set` sets over every file.
    pub overrides: Vec<Override>,
}

/// One `--set KEY=VALUE`: a setting's dotted path and its value.
#[derive(Clone, Debug, PartialEq)]
pub struct Override {
    path: Vec<String>,
    pub(super) value: toml::Value,
}

/// Sections `--set` cannot name: lists and tables a settings file holds.
const SET_IN_FILES: [&str; 5] = ["launch", "startup", "aliases", "projects", "source-map"];

/// Parses `--set KEY=VALUE`. VALUE is TOML where it parses as TOML, as
/// `8`, `true`, or `["a", "b"]`, and a string otherwise, so that
/// `disassembly.syntax=att` needs no quotes.
pub fn parse_override(text: &str) -> Result<Override, String> {
    let Some((key, raw)) = text.split_once('=') else {
        return Err(format!(
            "expected KEY=VALUE, as disassembly.syntax=att, found '{text}'"
        ));
    };

    let path: Vec<String> = key.trim().split('.').map(str::to_owned).collect();
    let named = |part: &String| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };

    if !path.iter().all(named) {
        return Err(format!(
            "'{key}' is not a setting's name, as disassembly.syntax"
        ));
    }

    if let Some(section) = path
        .first()
        .filter(|first| SET_IN_FILES.contains(&first.as_str()))
    {
        return Err(format!(
            "[{section}] is set in a settings file, not by --set"
        ));
    }

    let text = toml::Value::String(raw.to_owned());
    let typed = format!("value = {raw}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut table| table.remove("value"));

    // A value that reads as a number or a boolean may be meant as text, as
    // the 10 of `record.segment=10`: the text is tried where the value is
    // refused for its type, and the text's refusal says what is expected.
    let fits = |value: &toml::Value| -> Result<(), OverrideDeError> {
        let set = Override {
            path: path.clone(),
            value: value.clone(),
        };
        Config::deserialize(TypedTomlDeserializer(toml::Value::Table(overrides_table(
            &[set],
        ))))
        .map(drop)
    };

    let value = match typed.map(|typed| fits(&typed).map(|()| typed)) {
        Some(Ok(typed)) => typed,
        Some(Err(OverrideDeError::Other(refusal))) => return Err(refusal),
        typed => {
            fits(&text).map_err(|refusal| match (typed, refusal) {
                (Some(Err(typed)), OverrideDeError::InvalidType(_)) => typed.into_message(),
                (_, refusal) => refusal.into_message(),
            })?;
            text
        }
    };

    Ok(Override { path, value })
}

/// Structured deserialization error distinguishing serde type mismatches from
/// semantic / unknown-field rejections without matching error message text.
#[derive(Debug, thiserror::Error)]
enum OverrideDeError {
    #[error("{0}")]
    InvalidType(String),
    #[error("{0}")]
    Other(String),
}

impl OverrideDeError {
    fn into_message(self) -> String {
        match self {
            Self::InvalidType(message) | Self::Other(message) => message,
        }
    }
}

impl serde::de::Error for OverrideDeError {
    fn custom<T: std::fmt::Display>(msg: T) -> Self {
        Self::Other(msg.to_string())
    }

    fn invalid_type(unexp: serde::de::Unexpected<'_>, exp: &dyn serde::de::Expected) -> Self {
        Self::InvalidType(format!("invalid type: {unexp}, expected {exp}"))
    }
}

struct TypedTomlDeserializer(toml::Value);

impl<'de> serde::Deserializer<'de> for TypedTomlDeserializer {
    type Error = OverrideDeError;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.0 {
            toml::Value::String(s) => visitor.visit_string(s),
            toml::Value::Integer(i) => visitor.visit_i64(i),
            toml::Value::Float(f) => visitor.visit_f64(f),
            toml::Value::Boolean(b) => visitor.visit_bool(b),
            toml::Value::Datetime(dt) => visitor.visit_string(dt.to_string()),
            toml::Value::Array(items) => visitor.visit_seq(TypedSeqAccess(items.into_iter())),
            toml::Value::Table(map) => visitor.visit_map(TypedMapAccess {
                iter: map.into_iter(),
                value: None,
            }),
        }
    }

    fn deserialize_option<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: serde::de::Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        match self.0 {
            toml::Value::String(s) => {
                use serde::de::IntoDeserializer as _;
                visitor.visit_enum(s.into_deserializer())
            }
            other => Self(other).deserialize_any(visitor),
        }
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

struct TypedSeqAccess(std::vec::IntoIter<toml::Value>);

impl<'de> serde::de::SeqAccess<'de> for TypedSeqAccess {
    type Error = OverrideDeError;

    fn next_element_seed<T: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        self.0
            .next()
            .map(|value| seed.deserialize(TypedTomlDeserializer(value)))
            .transpose()
    }
}

struct TypedMapAccess {
    iter: toml::map::IntoIter<String, toml::Value>,
    value: Option<toml::Value>,
}

impl<'de> serde::de::MapAccess<'de> for TypedMapAccess {
    type Error = OverrideDeError;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        match self.iter.next() {
            Some((key, value)) => {
                self.value = Some(value);
                seed.deserialize(TypedTomlDeserializer(toml::Value::String(key)))
                    .map(Some)
            }
            None => Ok(None),
        }
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let value = self
            .value
            .take()
            .ok_or_else(|| OverrideDeError::Other("missing map value".to_owned()))?;
        seed.deserialize(TypedTomlDeserializer(value))
    }
}

fn overrides_table(overrides: &[Override]) -> toml::Table {
    let mut table = toml::Table::new();

    for Override { path, value } in overrides {
        let Some((leaf, sections)) = path.split_last() else {
            continue;
        };

        // Nest the value in its sections, innermost first, and merge the
        // one-setting table that makes into the rest.
        let mut nested = toml::Table::new();
        nested.insert(leaf.clone(), value.clone());
        for name in sections.iter().rev() {
            let mut outer = toml::Table::new();
            outer.insert(name.clone(), toml::Value::Table(nested));
            nested = outer;
        }

        merge_table(
            &mut table,
            &nested,
            "",
            &Origin::Flag("--set"),
            &mut BTreeMap::new(),
        );
    }

    table
}

fn override_error(error: &toml::de::Error) -> ConfigError {
    ConfigError::new(None, format!("--set: {}", error.message()))
}

#[derive(Clone, Debug)]
pub enum UserFile {
    Disabled,

    Standard,

    Named(PathBuf),
}

impl UserFile {
    pub fn choose(no_config: bool, config: Option<&Path>) -> Self {
        if no_config {
            return Self::Disabled;
        }

        if let Some(path) = config {
            return Self::Named(path.to_path_buf());
        }

        match ENVIRONMENT.get().cloned().flatten() {
            Some(path) if path.is_empty() => Self::Disabled,
            Some(path) => Self::Named(PathBuf::from(path)),
            None => Self::Standard,
        }
    }
}

static ENVIRONMENT: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// Takes `MICROSCOPE_CONFIG` and `MICROSCOPE_TIMINGS` out of the environment,
/// keeping their values for [`UserFile::choose`] and [`timings_file`], so
/// that programs the debugger launches see the same environment, and so the
/// same stack layout, whatever they were set to.
///
/// # Safety
///
/// No other thread may read or write the environment meanwhile. `main`
/// calls this before microscope starts any other thread.
#[allow(unsafe_code, reason = "the environment can only be edited unsafely")]
pub unsafe fn take_environment() {
    const VARIABLE: &str = "MICROSCOPE_CONFIG";
    let _ = ENVIRONMENT.set(std::env::var_os(VARIABLE));

    let _ = TIMINGS.set(std::env::var_os(TIMINGS_VARIABLE));

    // SAFETY: the caller guarantees no other thread uses the environment.
    unsafe {
        std::env::remove_var(VARIABLE);
        std::env::remove_var(TIMINGS_VARIABLE);
    }
}

const TIMINGS_VARIABLE: &str = "MICROSCOPE_TIMINGS";

static TIMINGS: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// The file `MICROSCOPE_TIMINGS` names: where a debug session writes where
/// its time and memory went, as JSON with Chrome trace events.
pub fn timings_file() -> Option<PathBuf> {
    TIMINGS
        .get()
        .cloned()
        .flatten()
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

pub fn user_directory() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(config.join("microscope"))
}

pub fn state_directory() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|state| state.join("microscope"))
}

pub fn project_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|directory| directory.join(".microscope").is_dir() || directory.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

pub fn read_text(path: &Path) -> Result<Option<String>, String> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };

    let mut text = String::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| format!("{}: {error}", path.display()))?;

    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(format!(
            "{} is larger than {MAX_FILE_BYTES} bytes",
            path.display()
        ));
    }

    Ok(Some(text))
}

impl Files {
    /// Reads only the user's settings file (never project/local files), for
    /// user-only preferences such as `[record]`.
    pub fn read_user_config(
        user: &UserFile,
        overrides: &[Override],
    ) -> Result<Config, ConfigError> {
        let mut table = toml::Table::new();
        let mut origins = BTreeMap::new();

        let path = match user {
            UserFile::Disabled => None,
            UserFile::Standard => user_directory().map(|directory| directory.join("config.toml")),
            UserFile::Named(path) => Some(path.clone()),
        };

        if let Some(path) = path {
            match read_text(&path).map_err(|error| ConfigError::new(None, error))? {
                Some(text) => table = File::parse(FileKind::User, path, text)?.table,
                None if matches!(user, UserFile::Named(_)) => {
                    return Err(ConfigError::new(
                        Some(&path),
                        "settings file does not exist",
                    ));
                }
                None => {}
            }
        }

        merge_table(
            &mut table,
            &overrides_table(overrides),
            "",
            &Origin::Flag("--set"),
            &mut origins,
        );

        let overridden = !overrides.is_empty();
        table.try_into().map_err(|error: toml::de::Error| {
            if overridden {
                override_error(&error)
            } else {
                ConfigError::new(None, error.message())
            }
        })
    }

    pub fn read(start: &Path, user: &UserFile) -> Result<Self, ConfigError> {
        let root = project_root(start);
        let mut files = Self {
            project: root.join(".microscope/config.toml"),
            local: root.join(".microscope/config.local.toml"),
            root,
            user: match user {
                UserFile::Disabled => None,
                UserFile::Standard => {
                    user_directory().map(|directory| directory.join("config.toml"))
                }
                UserFile::Named(path) => Some(path.clone()),
            },
            enabled: !matches!(user, UserFile::Disabled),
            read: Vec::new(),
            overrides: Vec::new(),
        };

        if !files.enabled {
            return Ok(files);
        }

        let required = matches!(user, UserFile::Named(_));
        let candidates = [
            (FileKind::User, files.user.clone(), required),
            (FileKind::Project, Some(files.project.clone()), false),
            (FileKind::Local, Some(files.local.clone()), false),
        ];

        for (kind, path, required) in candidates {
            let Some(path) = path else { continue };
            match read_text(&path).map_err(|error| ConfigError::new(None, error))? {
                Some(text) => files.read.push(File::parse(kind, path, text)?),
                None if required => {
                    return Err(ConfigError::new(Some(&path), "the file does not exist"));
                }
                None => {}
            }
        }

        Ok(files)
    }

    #[must_use]
    pub fn with_overrides(mut self, overrides: &[Override]) -> Self {
        self.overrides = overrides.to_vec();
        self
    }

    pub fn acting(&self) -> Option<String> {
        let mut acting = toml::Table::new();

        for file in &self.read {
            if file.kind == FileKind::User {
                continue;
            }

            let subset = file
                .table
                .iter()
                .filter(|(key, _)| ACTING.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<toml::Table>();
            if !subset.is_empty() {
                acting.insert(file.kind.name().to_owned(), toml::Value::Table(subset));
            }
        }

        (!acting.is_empty()).then(|| {
            toml::to_string(&acting)
                .unwrap_or_else(|error| format!("the acting settings cannot be shown: {error}"))
        })
    }

    pub fn trust_policy(&self) -> Trust {
        self.read
            .iter()
            .find(|file| file.kind == FileKind::User)
            .and_then(|file| file.table.get("projects"))
            .and_then(|projects| projects.get("trust"))
            .and_then(|trust| trust.clone().try_into().ok())
            .unwrap_or_default()
    }

    pub fn settings(&self, trusted: bool) -> Result<Settings, ConfigError> {
        let mut merged = toml::Table::new();
        let mut origins = BTreeMap::new();
        let mut startup = Vec::new();

        for file in &self.read {
            let origin = Origin::File(file.kind, file.path.clone());
            let mut table = file.table.clone();
            if file.kind != FileKind::User && !trusted {
                table.retain(|key, _| !ACTING.contains(&key));
            }

            if let Some(commands) = table
                .get_mut("startup")
                .and_then(toml::Value::as_table_mut)
                .and_then(|startup| startup.remove("commands"))
            {
                let commands: Vec<String> =
                    commands.try_into().map_err(|error: toml::de::Error| {
                        ConfigError::new(Some(file.path.as_path()), error.message())
                    })?;
                for (index, text) in commands.into_iter().enumerate() {
                    startup.push(StartupCommand {
                        label: format!("{} [startup] command {}", file.path.display(), index + 1),
                        origin: origin.clone(),
                        text,
                    });
                }
            }

            if let Some(toml::Value::Array(launches)) = table.remove("launch") {
                merge_launches(&mut merged, launches, &origin, &mut origins)?;
            }

            merge_table(&mut merged, &table, "", &origin, &mut origins);
        }

        merge_table(
            &mut merged,
            &overrides_table(&self.overrides),
            "",
            &Origin::Flag("--set"),
            &mut origins,
        );

        let overridden = !self.overrides.is_empty();
        let config: Config =
            toml::Value::Table(merged)
                .try_into()
                .map_err(|error: toml::de::Error| {
                    if overridden {
                        override_error(&error)
                    } else {
                        ConfigError::new(None, error.message())
                    }
                })?;

        for launch in &config.launch {
            launch.check().map_err(|message| {
                let file = origins
                    .get(&format!("launch.{}", launch.name))
                    .and_then(|origin| match origin {
                        Origin::File(_, path) => Some(path.as_path()),
                        _ => None,
                    });
                ConfigError::new(file, message)
            })?;
        }

        Ok(Settings {
            config,
            root: self.root.clone(),
            startup,
            origins,
        })
    }
}

const ACTING: [&str; 3] = ["startup", "aliases", "launch"];

fn merge_table(
    target: &mut toml::Table,
    source: &toml::Table,
    prefix: &str,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) {
    for (key, value) in source {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };

        if let (Some(toml::Value::Table(existing)), toml::Value::Table(incoming)) =
            (target.get_mut(key), value)
        {
            merge_table(existing, incoming, &path, origin, origins);
            continue;
        }

        target.insert(key.clone(), value.clone());
        origins
            .retain(|recorded, _| recorded != &path && !recorded.starts_with(&format!("{path}.")));
        record_leaves(value, &path, origin, origins);
    }
}

fn record_leaves(
    value: &toml::Value,
    path: &str,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) {
    match value {
        toml::Value::Table(table) if !table.is_empty() => {
            for (key, value) in table {
                record_leaves(value, &format!("{path}.{key}"), origin, origins);
            }
        }
        _ => {
            origins.insert(path.to_owned(), origin.clone());
        }
    }
}

fn merge_launches(
    merged: &mut toml::Table,
    launches: Vec<toml::Value>,
    origin: &Origin,
    origins: &mut BTreeMap<String, Origin>,
) -> Result<(), ConfigError> {
    let Some(existing) = merged
        .entry("launch")
        .or_insert_with(|| toml::Value::Array(Vec::new()))
        .as_array_mut()
    else {
        return Err(ConfigError::new(
            None,
            "launch must be an array of tables, as in [[launch]]",
        ));
    };

    for launch in launches {
        let toml::Value::Table(launch) = launch else {
            continue;
        };

        let name = launch
            .get("name")
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let prefix = format!("launch.{name}");
        origins
            .entry(prefix.clone())
            .or_insert_with(|| origin.clone());
        let mut scratch = BTreeMap::new();

        if let Some(toml::Value::Table(same)) = existing
            .iter_mut()
            .find(|entry| entry.get("name").and_then(toml::Value::as_str) == Some(&name))
        {
            merge_table(same, &launch, &prefix, origin, &mut scratch);
        } else {
            merge_table(
                &mut toml::Table::new(),
                &launch,
                &prefix,
                origin,
                &mut scratch,
            );
            existing.push(toml::Value::Table(launch));
        }

        origins.extend(scratch);
    }

    Ok(())
}

impl File {
    pub(super) fn parse(kind: FileKind, path: PathBuf, text: String) -> Result<Self, ConfigError> {
        let document = toml::Deserializer::parse(&text).map_err(|error| {
            ConfigError::at(&path, &text, error.span(), error.message().trim_end())
        })?;

        if let Err(error) = serde_path_to_error::deserialize::<_, Config>(document) {
            let path_text = error.path().to_string();
            let path_text = if path_text == "." {
                String::new()
            } else {
                path_text
            };

            let inner = error.into_inner();
            return Err(ConfigError::at(
                &path,
                &text,
                inner.span(),
                explain(inner.message(), &path_text),
            ));
        }

        let table = text
            .parse::<toml::Table>()
            .map_err(|error| ConfigError::at(&path, &text, error.span(), error.message()))?;
        let file = Self {
            kind,
            path,
            text,
            table,
        };

        file.check()?;
        Ok(file)
    }

    fn error_at(&self, steps: &[Step<'_>], message: impl Into<String>) -> ConfigError {
        ConfigError::at(&self.path, &self.text, locate(&self.text, steps), message)
    }

    fn check(&self) -> Result<(), ConfigError> {
        let config: Config = self
            .table
            .clone()
            .try_into()
            .map_err(|error: toml::de::Error| {
                ConfigError::new(Some(&self.path), error.message())
            })?;

        if self.kind != FileKind::User && self.table.contains_key("projects") {
            return Err(self.error_at(
                &[Step::Key("projects")],
                "[projects] may be set only in the user's file, so a project cannot trust itself",
            ));
        }

        if self.kind != FileKind::User && self.table.contains_key("record") {
            return Err(self.error_at(
                &[Step::Key("record")],
                "[record] may be set only in the user's file, so a project cannot change recording privileges",
            ));
        }

        for name in config.signals.keys() {
            if microscope_engine::signal_named(name).is_none() {
                let names = microscope_engine::signal_codes()
                    .filter_map(microscope_engine::signal_name)
                    .collect::<Vec<_>>();
                let suggestion = suggest::did_you_mean(name, names.iter().map(String::as_str))
                    .map(|suggestion| format!("; {suggestion}"))
                    .unwrap_or_default();
                return Err(self.error_at(
                    &[Step::Key("signals"), Step::Key(name)],
                    format!("unknown signal '{name}' in [signals]{suggestion}"),
                ));
            }
        }

        for (alias, expansion) in &config.aliases {
            if let Err(message) = check_alias(alias, expansion) {
                return Err(self.error_at(&[Step::Key("aliases"), Step::Key(alias)], message));
            }
        }

        for (index, launch) in config.launch.iter().enumerate() {
            if launch.name.trim().is_empty() || launch.name.contains('.') {
                return Err(self.error_at(
                    &[Step::Key("launch"), Step::Index(index)],
                    "a launch configuration needs a name, without dots",
                ));
            }

            if config
                .launch
                .iter()
                .take(index)
                .any(|earlier| earlier.name == launch.name)
            {
                return Err(self.error_at(
                    &[Step::Key("launch"), Step::Index(index)],
                    format!("two launch configurations are named '{}'", launch.name),
                ));
            }
        }

        Ok(())
    }
}

fn check_alias(alias: &str, expansion: &str) -> Result<(), String> {
    use super::super::commands::{COMMANDS, command_named};
    if alias.is_empty() || alias.contains(char::is_whitespace) || alias.contains('/') {
        return Err(format!("the alias '{alias}' must be one word"));
    }

    if let Some(spec) = command_named(alias) {
        return Err(format!(
            "the alias '{alias}' would hide the command {}",
            spec.name
        ));
    }

    let first = expansion.split_whitespace().next().unwrap_or_default();
    let command = first.split_once('/').map_or(first, |(name, _)| name);
    if command_named(command).is_none() {
        let names = COMMANDS
            .iter()
            .flat_map(|spec| std::iter::once(spec.name).chain(spec.aliases.iter().copied()));
        let suggestion = suggest::did_you_mean(command, names)
            .map(|suggestion| format!("; {suggestion}"))
            .unwrap_or_default();
        return Err(format!(
            "the alias '{alias}' stands for '{expansion}', which does not start with a command{suggestion}"
        ));
    }

    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupCommand {
    pub label: String,
    pub origin: Origin,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct Settings {
    pub config: Config,
    pub root: PathBuf,

    pub startup: Vec<StartupCommand>,

    pub origins: BTreeMap<String, Origin>,
}

impl Settings {
    pub fn defaults(root: PathBuf) -> Self {
        Self {
            config: Config::default(),
            root,
            startup: Vec::new(),
            origins: BTreeMap::new(),
        }
    }

    pub fn origin(&self, key: &str) -> Origin {
        let mut key = key;

        loop {
            if let Some(origin) = self.origins.get(key) {
                return origin.clone();
            }

            match key.rsplit_once('.') {
                Some((parent, _)) => key = parent,
                None => return Origin::Default,
            }
        }
    }

    pub fn override_color(&mut self, choice: ColorChoice, origin: Origin) {
        self.config.ui.color = choice;
        self.origins.insert("ui.color".to_owned(), origin);
    }

    pub fn override_follow(&mut self, follow: &[String]) {
        if follow.is_empty() {
            return;
        }

        let mut programs = Vec::new();
        for word in follow {
            match word.as_str() {
                "auto" => self.config.follow.mode = FollowMode::Auto,
                "all" => self.config.follow.mode = FollowMode::All,
                "none" => self.config.follow.mode = FollowMode::None,
                program => programs.push(program.to_owned()),
            }
        }

        self.origins
            .insert("follow.mode".to_owned(), Origin::Flag("--follow"));
        if !programs.is_empty() {
            self.config.follow.programs = programs;
            self.origins
                .insert("follow.programs".to_owned(), Origin::Flag("--follow"));
        }
    }

    pub fn launch(&self, name: &str) -> Result<&Launch, String> {
        self.config
            .launch
            .iter()
            .find(|launch| launch.name == name)
            .ok_or_else(|| {
                let names = self.config.launch.iter().map(|launch| launch.name.as_str());
                let mut message = format!("no launch configuration is named '{name}'");
                if let Some(suggestion) = suggest::did_you_mean(name, names.clone()) {
                    message = format!("{message}; {suggestion}");
                } else if self.config.launch.is_empty() {
                    message.push_str("; the project has none");
                } else {
                    message = format!(
                        "{message}; the project has {}",
                        names.collect::<Vec<_>>().join(", ")
                    );
                }

                message
            })
    }

    /// Every setting with its value and where it comes from.
    pub fn show_json(&self) -> serde_json::Value {
        let settings: Vec<serde_json::Value> = self
            .shown()
            .into_iter()
            .map(|(key, value, origin)| {
                serde_json::json!({
                    "key": key,
                    "value": value,
                    "origin": origin.to_string(),
                })
            })
            .collect();

        serde_json::json!({ "schema_version": 1, "settings": settings })
    }

    pub fn show(&self) -> String {
        let lines = self.shown();
        let width = lines
            .iter()
            .map(|(key, value, _)| key.len() + value.to_string().len() + 3)
            .max()
            .unwrap_or(0)
            .min(60);

        lines
            .into_iter()
            .map(|(key, value, origin)| {
                let setting = format!("{key} = {value}");
                format!("{setting:<width$}  # {origin}")
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn shown(&self) -> Vec<(String, toml::Value, Origin)> {
        let Ok(toml::Value::Table(mut table)) = toml::Value::try_from(&self.config) else {
            return Vec::new();
        };

        table.remove("startup");
        let mut lines = Vec::new();
        flatten(&toml::Value::Table(table), "", &mut lines);

        for (index, command) in self.startup.iter().enumerate() {
            lines.push((
                format!("startup.commands[{index}]"),
                toml::Value::String(command.text.clone()),
                Some(command.origin.clone()),
            ));
        }

        lines
            .into_iter()
            .map(|(key, value, origin)| {
                let origin = origin.unwrap_or_else(|| self.origin(&key));
                (key, value, origin)
            })
            .collect()
    }
}

fn flatten(
    value: &toml::Value,
    path: &str,
    lines: &mut Vec<(String, toml::Value, Option<Origin>)>,
) {
    let join = |key: &str| {
        if path.is_empty() {
            key.to_owned()
        } else {
            format!("{path}.{key}")
        }
    };

    match value {
        toml::Value::Table(table) if !table.is_empty() => {
            for (key, value) in table {
                flatten(value, &join(key), lines);
            }
        }
        toml::Value::Array(launches) if path == "launch" => {
            for launch in launches {
                let name = launch
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .unwrap_or_default();
                let mut launch = launch.as_table().cloned().unwrap_or_default();
                launch.remove("name");
                flatten(&toml::Value::Table(launch), &join(name), lines);
            }
        }
        _ => lines.push((path.to_owned(), value.clone(), None)),
    }
}

#[derive(Clone, Debug, Default)]
pub struct TrustStore {
    path: Option<PathBuf>,
    record: TrustRecord,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct TrustRecord {
    project: Vec<TrustedProject>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TrustedProject {
    root: PathBuf,
    settings: String,
}

impl TrustStore {
    pub fn load() -> Result<Self, ConfigError> {
        let path = state_directory().map(|directory| directory.join("trust.toml"));
        let Some(path) = path else {
            return Ok(Self::default());
        };

        let record = match read_text(&path).map_err(|error| ConfigError::new(None, error))? {
            Some(text) => toml::from_str(&text).map_err(|error| {
                ConfigError::at(&path, &text, error.span(), error.message().trim_end())
            })?,
            None => TrustRecord::default(),
        };

        Ok(Self {
            path: Some(path),
            record,
        })
    }

    pub fn trusts(&self, root: &Path, acting: &str) -> bool {
        self.record
            .project
            .iter()
            .any(|project| project.root == root && project.settings == acting)
    }

    pub fn trust(&mut self, root: &Path, acting: &str) -> Result<(), String> {
        self.record.project.retain(|project| project.root != root);
        self.record.project.push(TrustedProject {
            root: root.to_path_buf(),
            settings: acting.to_owned(),
        });

        self.save()
    }

    pub fn untrust(&mut self, root: &Path) -> Result<bool, String> {
        let before = self.record.project.len();
        self.record.project.retain(|project| project.root != root);
        let removed = self.record.project.len() != before;
        if removed {
            self.save()?;
        }

        Ok(removed)
    }

    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        self.record
            .project
            .iter()
            .map(|project| project.root.as_path())
    }

    fn save(&self) -> Result<(), String> {
        let path = self
            .path
            .as_deref()
            .ok_or("no state directory: set XDG_STATE_HOME or HOME")?;
        let text = format!(
            "# Projects whose startup commands, aliases, and launch configurations\n\
             # microscope runs, with the settings trusted. `microscope config untrust` forgets one.\n\n{}",
            toml::to_string(&self.record).map_err(|error| error.to_string())?
        );

        write_atomically(path, &text)
    }
}

pub fn write_atomically(path: &Path, text: &str) -> Result<(), String> {
    let describe = |error: std::io::Error| format!("cannot write {}: {error}", path.display());

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(describe)?;
    }

    let temporary = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temporary, text).map_err(describe)?;

    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        describe(error)
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,

    Once,
    No,
}

pub fn ask_trust(
    root: &Path,
    acting: &str,
    input: &mut impl std::io::BufRead,
    output: &mut impl std::io::Write,
) -> std::io::Result<Answer> {
    writeln!(
        output,
        "The project at {} has settings that run commands:\n",
        root.display()
    )?;

    for line in acting.lines() {
        writeln!(output, "    {line}")?;
    }

    writeln!(output)?;

    loop {
        write!(
            output,
            "Trust them? yes, once (this session only), or no [y/o/N]: "
        )?;
        output.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(output)?;
            return Ok(Answer::No);
        }

        match line.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(Answer::Yes),
            "o" | "once" => return Ok(Answer::Once),
            "" | "n" | "no" => return Ok(Answer::No),
            _ => writeln!(output, "Answer yes, once, or no.")?,
        }
    }
}

pub fn commented_defaults() -> String {
    DEFAULTS
        .lines()
        .map(|line| {
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                line.to_owned()
            } else {
                format!("# {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}
