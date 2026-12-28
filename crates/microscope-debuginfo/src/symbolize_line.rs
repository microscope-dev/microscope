//! Pure `ModuleImage` address symbolization into [`OwnedLine`] frames.

use std::sync::Arc;

use crate::ModuleImage;
use microscope_core::{CodeInstanceKind, CodeRole, ImageAddress, InlineFrameLookup};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedLine {
    function: Arc<str>,
    file: Option<String>,
    line: u32,
    column: u32,
    declared: Option<(String, u32)>,
    role: CodeRole,
}

impl OwnedLine {
    #[must_use]
    pub const fn new(
        function: Arc<str>,
        role: CodeRole,
        file: Option<String>,
        line: u32,
        column: u32,
        declared: Option<(String, u32)>,
    ) -> Self {
        Self {
            function,
            file,
            line,
            column,
            declared,
            role,
        }
    }

    #[must_use]
    pub fn function(&self) -> &str {
        &self.function
    }

    #[must_use]
    pub fn file(&self) -> Option<&str> {
        self.file.as_deref()
    }

    #[must_use]
    pub const fn line(&self) -> u32 {
        self.line
    }

    #[must_use]
    pub const fn column(&self) -> u32 {
        self.column
    }

    #[must_use]
    pub fn declared(&self) -> Option<(&str, u32)> {
        self.declared
            .as_ref()
            .map(|(file, line)| (file.as_str(), *line))
    }

    #[must_use]
    pub const fn role(&self) -> CodeRole {
        self.role
    }
}

#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "resolves inline chain, physical function, ELF symbol, and unwind fallback in one pass"
)]
pub fn symbolize_lines(image: &ModuleImage, address: ImageAddress) -> Vec<OwnedLine> {
    let location = image.locate(address);
    let path = |file| {
        image
            .source_file(file)
            .map(|file: &microscope_core::SourceFile| file.path.display().to_string())
    };

    let line = |function: Arc<str>,
                role: CodeRole,
                declaration: Option<&microscope_core::SourceLocation>,
                source: Option<&microscope_core::SourceLocation>| OwnedLine {
        function,
        role,
        file: source.and_then(|source| path(source.file)),
        line: source.map_or(0, |source| {
            u32::try_from(source.line.get()).unwrap_or(u32::MAX)
        }),
        column: source
            .and_then(|source| source.column)
            .map_or(0, |column| u32::try_from(column.get()).unwrap_or(u32::MAX)),
        declared: declaration.and_then(|declaration| {
            Some((
                path(declaration.file)?,
                u32::try_from(declaration.line.get()).unwrap_or(u32::MAX),
            ))
        }),
    };

    let physical = location
        .physical_instance
        .and_then(|instance| image.code_instance(instance))
        .and_then(|instance| image.function(instance.function()))
        .map(crate::Function::info);
    let physical_symbol = location
        .symbol
        .as_ref()
        .and_then(|symbol| image.symbol(symbol.symbol));
    let physical_display: Option<Arc<str>> = if let Some(function) = &physical {
        Some(physical_name(function, physical_symbol))
    } else {
        location.symbol.as_ref().map(|symbol| {
            physical_symbol
                .and_then(crate::Symbol::demangled_name)
                .map_or_else(|| symbol.name.clone(), Arc::from)
        })
    };

    let mut lines = Vec::new();
    let mut source = location.source.clone();
    if let InlineFrameLookup::Unique(chain) = &location.inline_frames {
        let mut enclosing = physical_display.clone();
        let mut inline_names: Vec<Option<Arc<str>>> = Vec::with_capacity(chain.instances.len());
        for &instance in chain.instances.iter() {
            let resolved = image
                .code_instance(instance)
                .and_then(|instance| image.function(instance.function()))
                .map(|function| {
                    let info = function.info();
                    let raw = qualified(&info);
                    let named = qualify_anonymous_callable(
                        raw.clone(),
                        enclosing.as_deref(),
                        info.declaration.as_ref().and_then(|decl| {
                            Some((
                                path(decl.file)?,
                                u32::try_from(decl.line.get()).unwrap_or(u32::MAX),
                            ))
                        }),
                    );
                    if !is_anonymous_callable(&raw) {
                        enclosing = Some(named.clone());
                    }
                    named
                });
            inline_names.push(resolved);
        }

        for (&instance, resolved_name) in chain.instances.iter().zip(inline_names).rev() {
            let Some(instance) = image.code_instance(instance) else {
                continue;
            };

            if let Some(function) = image.function(instance.function()) {
                let function = function.info();
                let name = resolved_name.unwrap_or_else(|| qualified(&function));
                lines.push(line(
                    name,
                    function.role,
                    function.declaration.as_ref(),
                    source.as_ref(),
                ));
            }

            source = match instance.kind() {
                CodeInstanceKind::Inline { call_site } => call_site,
                CodeInstanceKind::OutOfLine => None,
            };
        }
    }

    if let Some(function) = physical {
        let name = physical_display.unwrap_or_else(|| physical_name(&function, physical_symbol));
        lines.push(line(
            name,
            function.role,
            function.declaration.as_ref(),
            source.as_ref(),
        ));
    } else if let Some(symbol) = &location.symbol {
        let name = physical_display.unwrap_or_else(|| symbol.name.clone());
        let role = physical_symbol.map_or(CodeRole::Ordinary, crate::Symbol::role);
        lines.push(line(name, role, None, source.as_ref()));
    } else if let Some(start) = unnamed_function(image, address) {
        let module = image.path().file_name().map_or_else(
            || image.path().to_string_lossy(),
            |name| name.to_string_lossy(),
        );
        let name = Arc::from(format!("<unnamed {module}+{start:#x}>"));
        lines.push(line(name, CodeRole::Ordinary, None, source.as_ref()));
    }

    lines
}

#[must_use]
pub fn is_anonymous_callable(name: &str) -> bool {
    name == "operator()" || name.starts_with("operator()<") || name.starts_with("{closure#")
}

fn strip_trailing_operator_call(scope: &str) -> Option<&str> {
    if let Some(prefix) = scope.strip_suffix("::operator()") {
        return Some(prefix);
    }
    if !scope.ends_with('>') {
        return None;
    }
    let mut depth = 0usize;
    for (idx, byte) in scope.bytes().enumerate().rev() {
        match byte {
            b'>' => depth += 1,
            b'<' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return scope.get(..idx)?.strip_suffix("::operator()");
                }
            }
            _ => {}
        }
    }
    None
}

fn named_enclosing_scope(mut scope: &str) -> &str {
    while let Some(prefix) = strip_trailing_operator_call(scope) {
        scope = prefix;
    }
    scope
}

#[must_use]
pub fn qualify_anonymous_callable(
    name: Arc<str>,
    enclosing: Option<&str>,
    declared: Option<(String, u32)>,
) -> Arc<str> {
    if !is_anonymous_callable(&name) {
        return name;
    }
    if let Some(outer) = enclosing
        .map(named_enclosing_scope)
        .filter(|outer| !outer.is_empty() && !is_anonymous_callable(outer))
    {
        return Arc::from(format!("{outer}::{name}"));
    }
    if let Some((file, line)) = declared {
        let base = microscope_core::TargetPath::new(&file).basename_or_raw();
        if !base.is_empty() && line > 0 {
            return Arc::from(format!("{name}@{base}:{line}"));
        }
    }
    name
}

fn unnamed_function(image: &ModuleImage, address: ImageAddress) -> Option<u64> {
    let view = crate::image::unwind::UnwindView::new(image.tables());
    [view.eh_frame_index(), view.debug_frame_index()]
        .into_iter()
        .find_map(|index| index.function_start(address.get()))
        .or_else(|| {
            let compact = view.compact_unwind();
            (!compact.is_empty()).then(|| {
                crate::unwind::compact::function_start(
                    compact,
                    view.text_base().unwrap_or(0),
                    address,
                )
            })?
        })
        .or_else(|| view.proved_function_start(address))
}

fn physical_name(
    function: &microscope_core::FunctionInfo,
    symbol: Option<crate::Symbol<'_>>,
) -> Arc<str> {
    if function.linkage_name.is_none()
        && let Some(named) =
            symbol.and_then(|symbol| microscope_core::demangle::qualified_name(symbol.name()))
        && named
            .strip_suffix(&*function.name)
            .is_some_and(|scopes| scopes.ends_with("::"))
    {
        return named.into();
    }

    qualified(function)
}

pub(crate) fn qualified(function: &microscope_core::FunctionInfo) -> Arc<str> {
    let Some(named) = function
        .linkage_name
        .as_deref()
        .and_then(microscope_core::demangle::qualified_name)
    else {
        return function.name.clone();
    };

    // The symbol of `async fn serve` is `serve::{closure#0}`, for its body.
    match named.rsplit_once("::{closure#") {
        Some((serve, number)) if number.ends_with('}') && !function.name.contains('{') => {
            serve.into()
        }
        _ => named.into(),
    }
}
