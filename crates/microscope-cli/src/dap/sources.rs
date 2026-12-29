use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use microscope_engine::{BreakpointSpec, LineNumber, LoadedModuleRecord, ModuleId, ModuleImage};
use serde_json::{Value, json};

use super::config::Start;
use super::protocol::{
    BreakpointLocationsArguments, ErrorBody, GotoTargetsArguments, ModulesArguments,
};

use super::session::{Closed, Session, error, parse};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum LoadedSourceKind {
    Script,
    Program,
    NodeModules,
    Runtime,
}

#[derive(Debug, Default)]
pub(super) struct LoadedSources {
    native: BTreeMap<PathBuf, BTreeSet<ModuleId>>,
    scripts: BTreeMap<PathBuf, LoadedSourceKind>,
    native_is_runtime: bool,
}

impl LoadedSources {
    pub(super) fn find_script_path(&self, suffix: &Path) -> Option<&PathBuf> {
        self.scripts
            .iter()
            .filter(|(script, _)| script.ends_with(suffix))
            .min_by_key(|(_, kind)| **kind)
            .map(|(script, _)| script)
    }
}

impl Session {
    pub(super) async fn modules(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<ModulesArguments>(arguments, "modules arguments")?;
        let handle = self.target_handle()?;

        let records = match handle.loaded_modules().await {
            Ok(snapshot) => snapshot.modules.to_vec(),
            Err(microscope_engine::Error::NotRunning) => Vec::new(),
            Err(other) => return Err(error(other)),
        };

        let start = usize::try_from(arguments.start_module.unwrap_or(0)).unwrap_or(0);
        let count = arguments
            .module_count
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count != 0)
            .unwrap_or(usize::MAX);
        let mut modules = Vec::new();

        for record in records.iter().skip(start).take(count) {
            let image = self.image(record.module.id).await;
            modules.push(module_json(record, image.as_deref()));
        }

        Ok(json!({"modules": modules, "totalModules": records.len()}))
    }

    pub(super) async fn announce_modules(&mut self) -> Result<(), Closed> {
        let Some(handle) = self.target_handle().ok() else {
            return Ok(());
        };

        let Ok(snapshot) = handle.loaded_modules().await else {
            return Ok(());
        };

        let loaded = snapshot
            .modules
            .iter()
            .map(|record| record.module.id)
            .collect::<BTreeSet<_>>();
        let unloaded = self
            .modules
            .keys()
            .filter(|id| !loaded.contains(id))
            .copied()
            .collect::<Vec<_>>();
        for id in unloaded {
            self.forget_module(id).await?;
        }

        for record in snapshot.modules.iter() {
            self.announce_module(record).await?;
        }

        Ok(())
    }

    pub(super) async fn announce_module(
        &mut self,
        record: &LoadedModuleRecord,
    ) -> Result<(), Closed> {
        if self.modules.contains_key(&record.module.id) {
            return Ok(());
        }

        self.modules.insert(record.module.id, record.clone());
        let image = self.image(record.module.id).await;
        self.client
            .event(
                "module",
                json!({"reason": "new", "module": module_json(record, image.as_deref())}),
            )
            .await?;

        if let (Some(image), Ok(handle)) = (&image, self.target_handle())
            && image.id() != handle.module_image().id()
        {
            for warning in crate::present::debug_information::warnings(image, false)
                .into_iter()
                .chain(crate::present::debug_information::unkept_images(
                    std::slice::from_ref(image),
                ))
            {
                self.client.important(warning).await?;
            }

            for error in microscope_engine::embedded_view_errors(image) {
                self.client.important(format!("views: {error}")).await?;
            }
        }

        self.add_loaded_sources(record.module.id, image.as_deref())
            .await
    }

    pub(super) fn source_symbols(&self, args: &Value) -> Result<Value, ErrorBody> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let handle = self.target_handle()?;
        let image = handle.module_image();
        let mut results = BTreeSet::new();
        for f in image.functions() {
            if !f.name().to_lowercase().contains(&query) {
                continue;
            }
            let location = f.declaration().and_then(|d| {
                image
                    .source_file(d.file)
                    .map(|file| (self.local_path(&file.path), d.line.get()))
            });
            results.insert((f.name(), location));
            if results.len() >= 300 {
                break;
            }
        }
        Ok(json!({"symbols":results.into_iter().map(|(name,location)|{
            let (path,line)=location.filter(|(path, _)| path.is_absolute() && path.is_file()).unwrap_or_default();
            json!({"name":name,"path":path,"line":line})
        }).collect::<Vec<_>>() }))
    }

    pub(super) async fn loaded_sources(&mut self) -> Result<Value, ErrorBody> {
        let handle = self.target_handle()?;
        let is_node = microscope_engine::is_node_executable(&handle.executable());
        let mut native = BTreeMap::<PathBuf, BTreeSet<ModuleId>>::new();

        if self.modules.is_empty() {
            for file in handle.module_image().source_files() {
                native.entry(self.local_path(&file.path)).or_default();
            }
        }

        let records = self.modules.values().cloned().collect::<Vec<_>>();
        for record in records {
            if let Some(image) = self.image(record.module.id).await {
                for file in image.source_files() {
                    native
                        .entry(self.local_path(&file.path))
                        .or_default()
                        .insert(record.module.id);
                }
            }
        }

        let mut scripts = BTreeMap::<PathBuf, LoadedSourceKind>::new();
        let python = handle
            .executable()
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("python"));
        if python && let Some(launch) = self.launch_start() {
            let mut args = launch.arguments.iter();
            while let Some(arg) = args.next() {
                let name = arg.to_string_lossy();
                if matches!(name.as_ref(), "-c" | "-m" | "-") {
                    break;
                }
                if matches!(name.as_ref(), "-W" | "-X" | "--check-hash-based-pycs") {
                    args.next();
                    continue;
                }
                if name.starts_with('-') {
                    continue;
                }
                let path = launch
                    .working_directory
                    .as_deref()
                    .unwrap_or_else(|| Path::new("."))
                    .join(arg);
                if let Ok(script) = path.canonicalize()
                    && script.is_file()
                {
                    scripts.insert(script, LoadedSourceKind::Script);
                }
                break;
            }
        }
        if is_node && let Some(launch) = self.launch_start() {
            for path in
                extract_node_launch_scripts(&launch.arguments, launch.working_directory.as_deref())
            {
                let local = self.local_path(&path);
                let kind = classify_script(&local);
                scripts.insert(local, kind);
            }
        }
        if let Ok(loaded) = handle.loaded_scripts().await {
            for script in loaded.iter() {
                let local = self.local_path(Path::new(&**script));
                let kind = classify_script(&local);
                scripts.insert(local, kind);
            }
        }

        let native_is_runtime = is_node || python || !scripts.is_empty();
        let mut ordered = Vec::with_capacity(scripts.len() + native.len());
        for (path, &kind) in &scripts {
            ordered.push((kind, path.clone()));
        }
        for path in native.keys() {
            if !scripts.contains_key(path) {
                let kind = classify_native(path, native_is_runtime);
                ordered.push((kind, path.clone()));
            }
        }
        ordered.sort_by(|(kind_a, path_a), (kind_b, path_b)| {
            kind_a.cmp(kind_b).then_with(|| path_a.cmp(path_b))
        });

        let body = json!({
            "sources": ordered
                .iter()
                .map(|(kind, path)| loaded_source_json(path, *kind))
                .collect::<Vec<_>>(),
        });
        self.loaded_sources = Some(LoadedSources {
            native,
            scripts,
            native_is_runtime,
        });
        Ok(body)
    }

    pub(super) async fn announce_script(&mut self, path: &str) -> Result<bool, Closed> {
        let local = self.local_path(Path::new(path));
        let kind = classify_script(&local);
        let Some(loaded) = self.loaded_sources.as_mut() else {
            return Ok(false);
        };
        if loaded.scripts.insert(local.clone(), kind).is_none() {
            self.client
                .event(
                    "loadedSource",
                    json!({"reason": "new", "source": loaded_source_json(&local, kind)}),
                )
                .await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn add_loaded_sources(
        &mut self,
        module: ModuleId,
        image: Option<&ModuleImage>,
    ) -> Result<(), Closed> {
        let (Some(image), true) = (image, self.loaded_sources.is_some()) else {
            return Ok(());
        };

        let paths = image
            .source_files()
            .iter()
            .map(|file| self.local_path(&file.path))
            .collect::<BTreeSet<_>>();
        for path in paths {
            let Some(loaded) = self.loaded_sources.as_mut() else {
                return Ok(());
            };

            let modules = loaded.native.entry(path.clone()).or_default();
            let new = modules.is_empty();
            modules.insert(module);
            if new && !loaded.scripts.contains_key(&path) {
                let kind = classify_native(&path, loaded.native_is_runtime);
                self.client
                    .event(
                        "loadedSource",
                        json!({"reason": "new", "source": loaded_source_json(&path, kind)}),
                    )
                    .await?;
            }
        }

        Ok(())
    }

    pub(super) async fn remove_loaded_sources(&mut self, module: ModuleId) -> Result<(), Closed> {
        let Some(loaded) = self.loaded_sources.as_mut() else {
            return Ok(());
        };

        let native_is_runtime = loaded.native_is_runtime;
        let mut gone = Vec::new();
        loaded.native.retain(|path, modules| {
            if modules.remove(&module) && modules.is_empty() {
                if !loaded.scripts.contains_key(path) {
                    gone.push(path.clone());
                }
                return false;
            }

            true
        });

        for path in gone {
            let kind = classify_native(&path, native_is_runtime);
            self.client
                .event(
                    "loadedSource",
                    json!({"reason": "removed", "source": loaded_source_json(&path, kind)}),
                )
                .await?;
        }

        Ok(())
    }

    fn launch_start(&self) -> Option<&super::config::Launch> {
        match &self.target_start()? {
            Start::Launch(launch) => Some(launch),
            Start::Attach { .. } | Start::Core(_) => None,
        }
    }

    pub(super) fn breakpoint_locations(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments =
            parse::<BreakpointLocationsArguments>(arguments, "breakpointLocations arguments")?;
        let handle = self.target_handle()?;
        let path = arguments
            .source
            .path
            .ok_or_else(|| ErrorBody::new("the source has no path"))?;
        let recorded = self.recorded_path(Path::new(&path));
        let line = |line: i64| self.line_from_client(line).and_then(LineNumber::new);
        let (Some(first), Some(last)) = (
            line(arguments.line),
            line(arguments.end_line.unwrap_or(arguments.line)),
        ) else {
            return Ok(json!({"breakpoints": []}));
        };

        let mut images = vec![handle.module_image()];
        images.extend(
            self.code()
                .modules()
                .iter()
                .map(|(_, image)| Arc::clone(image)),
        );
        let mut lines = BTreeSet::new();

        for image in &images {
            if let Ok(file) = image.source_file_matching(&recorded) {
                lines.extend(image.breakpoint_lines(file.id, first..=last));
            }
        }

        let lines = lines
            .into_iter()
            .map(|line| json!({"line": self.line_to_client(line.get())}))
            .collect::<Vec<_>>();
        Ok(json!({"breakpoints": lines}))
    }

    pub(super) fn goto_targets(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<GotoTargetsArguments>(arguments, "gotoTargets arguments")?;
        self.current_stop()?;
        let handle = self.target_handle()?;
        let path = arguments
            .source
            .path
            .ok_or_else(|| ErrorBody::new("the source has no path"))?;
        let recorded = self.recorded_path(Path::new(&path));
        let Some(line) = self
            .line_from_client(arguments.line)
            .and_then(LineNumber::new)
        else {
            return Ok(json!({"targets": []}));
        };

        let mut images = vec![handle.module_image()];
        images.extend(
            self.code()
                .modules()
                .iter()
                .map(|(_, image)| Arc::clone(image)),
        );
        let lines = images
            .iter()
            .filter_map(|image| {
                let file = image.source_file_matching(&recorded).ok()?;
                image.breakpoint_line(file.id, line)
            })
            .collect::<BTreeSet<_>>();
        let mut targets = Vec::new();

        for line in lines {
            let id = self.references.goto_target(BreakpointSpec::Source {
                path: recorded.clone(),
                line,
            })?;
            targets.push(json!({
                "id": id,
                "label": format!("line {line}"),
                "line": self.line_to_client(line.get()),
            }));
        }

        Ok(json!({"targets": targets}))
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "the module is a JSON object built here, and indexing an object by key inserts"
)]
pub(super) fn module_json(record: &LoadedModuleRecord, image: Option<&ModuleImage>) -> Value {
    let mut module = json!({
        "id": record.module.id.get().to_string(),
        "name": record
            .path
            .file_name()
            .map_or_else(|| record.path.display().to_string(), |name| name.to_string_lossy().into_owned()),
        "path": record.path.display().to_string(),
    });

    if let Some(image) = image {
        let debug_information = image.functions().len() != 0;
        let status = if debug_information {
            "debug information loaded"
        } else if image.symbols().next().is_some() {
            "symbols only, no debug information"
        } else {
            "no symbols"
        };

        let mut status = match image.separate_debug_file() {
            Some(microscope_engine::DebugFile::Unusable { path, reason }) => format!(
                "{status}; cannot use the debug file {}: {reason}",
                path.display()
            ),
            _ => status.to_owned(),
        };

        if let Some(problem) = crate::present::debug_information::dwarf_problem(image) {
            status = format!("{status}; {problem}");
        }

        module["symbolStatus"] = status.into();

        if let Some(debug_file) = image.debug_file() {
            module["symbolFilePath"] = debug_file.display().to_string().into();
        } else if debug_information {
            module["symbolFilePath"] = image.path().display().to_string().into();
        }

        let range = image.address_range();
        let bias = record.module.load_bias;
        module["addressRange"] = format!(
            "{:#x}-{:#x}",
            bias.wrapping_load(range.start),
            bias.wrapping_load(range.end)
        )
        .into();
    }

    module
}

pub fn source_json(path: &Path) -> Value {
    json!({
        "name": path.file_name().map(|name| name.to_string_lossy().into_owned()),
        "path": path.display().to_string(),
    })
}

#[expect(
    clippy::indexing_slicing,
    reason = "the source is a JSON object built here, and indexing an object by key inserts"
)]
pub(super) fn loaded_source_json(path: &Path, kind: LoadedSourceKind) -> Value {
    let mut source = source_json(path);
    match kind {
        LoadedSourceKind::Script => {
            source["origin"] = "script".into();
            source["presentationHint"] = "normal".into();
        }
        LoadedSourceKind::Program => {}
        LoadedSourceKind::NodeModules => {
            source["origin"] = "node_modules".into();
            source["presentationHint"] = "deemphasize".into();
        }
        LoadedSourceKind::Runtime => {
            source["origin"] = "runtime".into();
            source["presentationHint"] = "deemphasize".into();
        }
    }
    source
}

pub(super) fn classify_script(path: &Path) -> LoadedSourceKind {
    if path
        .components()
        .any(|component| component.as_os_str() == "node_modules")
    {
        LoadedSourceKind::NodeModules
    } else {
        LoadedSourceKind::Script
    }
}

pub(super) fn classify_native(path: &Path, native_is_runtime: bool) -> LoadedSourceKind {
    if native_is_runtime || is_system_or_stdlib_path(path) {
        LoadedSourceKind::Runtime
    } else {
        LoadedSourceKind::Program
    }
}

fn is_system_or_stdlib_path(path: &Path) -> bool {
    const PREFIXES: &[&str] = &[
        "/nix/store/",
        "/usr/",
        "/rustc/",
        "/lib/",
        "/lib64/",
        "/System/",
        "/Library/Developer/",
        "/Applications/Xcode.app/",
    ];
    // Rust's crates, where Cargo keeps them and where std was built from them,
    // and std itself, where rustup keeps it.
    const CRATES: &[&str] = &[
        "/.cargo/registry/",
        "/.cargo/git/",
        "/cargo/registry/",
        "/rust/deps/",
        "/lib/rustlib/src/",
    ];
    let text = path.to_string_lossy();
    PREFIXES.iter().any(|prefix| text.starts_with(prefix))
        || CRATES.iter().any(|crates| text.contains(crates))
}

fn extract_node_launch_scripts(arguments: &[OsString], cwd: Option<&Path>) -> Vec<PathBuf> {
    const VALUE_FLAGS: &[&str] = &[
        "-r",
        "--require",
        "--import",
        "--loader",
        "--experimental-loader",
        "-C",
        "--conditions",
        "--inspect-port",
        "--max-old-space-size",
        "--env-file",
        "--env-file-if-exists",
        "--diagnostic-dir",
        "--heapsnapshot-signal",
        "--input-type",
        "--title",
        "--redirect-warnings",
        "--report-directory",
        "--report-filename",
        "--cpu-prof-dir",
        "--cpu-prof-name",
        "--heap-prof-dir",
        "--heap-prof-name",
    ];
    const JS_EXTS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx"];

    let mut iter = arguments.iter();
    let mut entry = None;
    while let Some(arg) = iter.next() {
        let Some(text) = arg.to_str() else {
            entry = Some(PathBuf::from(arg));
            break;
        };
        if text == "--" {
            if let Some(next) = iter.next() {
                entry = Some(PathBuf::from(next));
            }
            break;
        }
        if matches!(text, "-e" | "--eval" | "-p" | "--print")
            || text.starts_with("--eval=")
            || text.starts_with("--print=")
        {
            return Vec::new();
        }
        if VALUE_FLAGS.contains(&text) {
            let _ = iter.next();
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        entry = Some(PathBuf::from(arg));
        break;
    }

    let Some(script) = entry else {
        return Vec::new();
    };
    let resolved = if script.is_absolute() {
        script
    } else if let Some(base) = cwd
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    {
        base.join(script)
    } else {
        script
    };
    let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
    if !resolved.is_file() {
        return Vec::new();
    }
    let has_js_ext = resolved
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| JS_EXTS.iter().any(|known| ext.eq_ignore_ascii_case(known)));
    if has_js_ext {
        vec![resolved]
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_source_classification_tags_scripts_deps_and_runtime_cleanly() {
        let app = loaded_source_json(
            Path::new("/proj/src/app.js"),
            classify_script(Path::new("/proj/src/app.js")),
        );
        assert_eq!(app["name"], "app.js");
        assert_eq!(app["path"], "/proj/src/app.js");
        assert_eq!(app["origin"], "script");
        assert_eq!(app["presentationHint"], "normal");
        assert!(app.get("sourceReference").is_none());

        let dep = loaded_source_json(
            Path::new("/proj/node_modules/fastify/index.js"),
            classify_script(Path::new("/proj/node_modules/fastify/index.js")),
        );
        assert_eq!(dep["origin"], "node_modules");
        assert_eq!(dep["presentationHint"], "deemphasize");

        let node_native = loaded_source_json(
            Path::new("/build/node/deps/v8/src/mod.rs"),
            classify_native(Path::new("/build/node/deps/v8/src/mod.rs"), true),
        );
        assert_eq!(node_native["origin"], "runtime");
        assert_eq!(node_native["presentationHint"], "deemphasize");

        let user_c = loaded_source_json(
            Path::new("/proj/main.c"),
            classify_native(Path::new("/proj/main.c"), false),
        );
        assert_eq!(user_c["name"], "main.c");
        assert!(user_c.get("presentationHint").is_none());

        let sys_h = loaded_source_json(
            Path::new("/nix/store/abc-glibc/include/stdio.h"),
            classify_native(Path::new("/nix/store/abc-glibc/include/stdio.h"), false),
        );
        assert_eq!(sys_h["origin"], "runtime");
        assert_eq!(sys_h["presentationHint"], "deemphasize");

        for theirs in [
            "/cargo/registry/25cdd57fae9f0462/gimli-0.34.0/src/lib.rs",
            "/rust/deps/gimli-0.32.3/src/lib.rs",
            "/home/me/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/mio-1.2.3/src/lib.rs",
            "/home/me/.cargo/git/checkouts/mio-1949cf8c/25cdd57/src/lib.rs",
            "/home/me/.rustup/toolchains/stable/lib/rustlib/src/rust/library/std/src/rt.rs",
        ] {
            let kind = classify_native(Path::new(theirs), false);
            assert_eq!(kind, LoadedSourceKind::Runtime, "{theirs}");
        }

        for mine in [
            "/proj/cargo/src/registry.rs",
            "/proj/library/std/src/lib.rs",
        ] {
            let kind = classify_native(Path::new(mine), false);
            assert_eq!(kind, LoadedSourceKind::Program, "{mine}");
        }
    }

    #[test]
    fn launch_script_extraction_finds_positional_js_entry_and_skips_flags() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-dap-launch-script-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let entry = dir.join("server.cjs");
        std::fs::write(&entry, "console.log('hi');\n").expect("write entry");
        let canonical = std::fs::canonicalize(&entry).expect("canonicalize");

        let args = [
            OsString::from("--no-warnings"),
            OsString::from("-r"),
            OsString::from("dotenv/config"),
            OsString::from("server.cjs"),
            OsString::from("--port=3000"),
        ];
        assert_eq!(
            extract_node_launch_scripts(&args, Some(&dir)),
            vec![canonical]
        );

        let eval_args = [OsString::from("-e"), OsString::from("console.log(1)")];
        assert!(extract_node_launch_scripts(&eval_args, Some(&dir)).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_script_path_prefers_user_script_over_node_modules() {
        let mut loaded = LoadedSources::default();
        let dep = PathBuf::from("/app/node_modules/a/util.js");
        let user = PathBuf::from("/app/src/util.js");
        loaded.scripts.insert(dep.clone(), classify_script(&dep));
        loaded.scripts.insert(user.clone(), classify_script(&user));

        // Alphabetically `node_modules` precedes `src`, but user scripts must win.
        assert!(dep < user);
        assert_eq!(loaded.find_script_path(Path::new("util.js")), Some(&user));
        assert_eq!(loaded.find_script_path(Path::new("a/util.js")), Some(&dep));
    }
}
