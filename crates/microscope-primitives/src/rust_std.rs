//! Pure predicates identifying Rust standard library symbols and source paths.

use std::path::{Component, Path};

use crate::TargetPath;

/// Returns whether a demangled Rust symbol belongs entirely to `std`, `core`,
/// or `alloc`.
///
/// For trait impls (`<Self as Trait>::method`), both `Self` and `Trait` must
/// be standard library types so user impls of standard traits are not hidden.
#[must_use]
pub fn standard_library_function(name: &str) -> bool {
    let standard = |path: &str| {
        let path = path.trim_start_matches('&');
        let path = path.strip_prefix("mut ").unwrap_or(path);
        let path = path.strip_prefix("dyn ").unwrap_or(path);
        ["std::", "core::", "alloc::"]
            .iter()
            .any(|krate| path.starts_with(krate))
    };
    let Some(inner) = name.strip_prefix('<') else {
        return standard(name);
    };

    let mut depth = 0_usize;
    let mut trait_at = None;
    let mut end = inner.len();
    for (at, byte) in inner.bytes().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' if depth == 0 => {
                end = at;
                break;
            }
            b'>' => depth -= 1,
            b' ' if depth == 0
                && trait_at.is_none()
                && inner.get(at..).is_some_and(|rest| rest.starts_with(" as ")) =>
            {
                trait_at = Some(at);
            }
            _ => {}
        }
    }

    // Only std can give methods to a type without a path, such as `[T]` or `str`.
    let builtin = |path: &str| {
        path.split(['<', '['])
            .next()
            .is_some_and(|head| !head.contains("::"))
    };

    trait_at.map_or_else(
        || {
            let of = inner.get(..end).unwrap_or(inner);
            standard(of) || builtin(of)
        },
        |at| {
            standard(inner.get(..at).unwrap_or_default())
                && standard(inner.get(at + 4..end).unwrap_or_default())
        },
    )
}

fn standard_library_parts(parts: &[&str]) -> bool {
    parts.iter().enumerate().any(|(at, part)| {
        let toolchain = match at.checked_sub(3).and_then(|start| parts.get(start..at)) {
            Some([_, "rustc", commit]) => commit.len() == 40,
            Some(["rustlib", "src", "rust"]) => true,
            _ => at == 2 && matches!(parts, ["rustc", commit, ..] if commit.len() == 40),
        };
        *part == "library"
            && toolchain
            && parts.get(at + 1).is_some_and(|krate| {
                matches!(
                    *krate,
                    "core" | "alloc" | "std" | "panic_unwind" | "panic_abort"
                )
            })
    })
}

/// Returns whether a UTF-8 target source path (POSIX `/` or Windows `\`)
/// belongs to the Rust toolchain's standard library.
#[must_use]
pub fn standard_library_str(path: &str) -> bool {
    let parts: Vec<&str> = TargetPath::new(path).normal_components().collect();
    standard_library_parts(&parts)
}

/// Returns whether a source path belongs to the Rust toolchain's standard
/// library (`library/{core,alloc,std,panic_unwind,panic_abort}`).
#[must_use]
pub fn standard_library(path: &Path) -> bool {
    if let Some(text) = path.to_str() {
        return standard_library_str(text);
    }
    let parts = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect::<Vec<_>>();
    standard_library_parts(&parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_posix_and_windows_rust_stdlib_paths_on_any_host() {
        assert!(standard_library(Path::new(
            "/rustc/051478957371ee0084a7c0913941d2a8c4757bb9/library/std/src/rt.rs"
        )));
        assert!(standard_library(Path::new(
            r"C:\Users\runner\.rustup\toolchains\stable\lib\rustlib\src\rust\library\core\src\ops\function.rs"
        )));
        assert!(standard_library_str(
            r"\rustc\051478957371ee0084a7c0913941d2a8c4757bb9\library\alloc\src\vec\mod.rs"
        ));
        assert!(!standard_library_str(
            r"C:\work\my_project\library\std\src\lib.rs"
        ));
    }
}
