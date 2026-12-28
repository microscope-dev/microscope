//! Reads demangled Rust function names.

/// The type, the trait and the rest of `<Type as Trait>::method`, or of
/// `<Type>::method`, which has no trait.
#[must_use]
pub fn implementation(name: &str) -> Option<(&str, Option<&str>, &str)> {
    let inner = name.strip_prefix('<')?;
    let mut depth = 0_usize;
    let mut trait_at = None;

    for (at, character) in inner.char_indices() {
        match character {
            '>' if inner[..at].ends_with('-') => {}
            '<' => depth += 1,
            '>' if depth == 0 => {
                let (of, implemented) = trait_at.map_or((&inner[..at], None), |split| {
                    (&inner[..split], Some(&inner[split + " as ".len()..at]))
                });
                return Some((of, implemented, &inner[at + 1..]));
            }
            '>' => depth -= 1,
            ' ' if depth == 0 && trait_at.is_none() && inner[at..].starts_with(" as ") => {
                trait_at = Some(at);
            }
            _ => {}
        }
    }

    None
}

/// Whether what a person wrote, such as `Stack::push`, names this function.
///
/// `<shapes::Square as shapes::Shape>::area` goes by `Square::area` and by
/// `Shape::area`. The modules in front may be left out, and so may type
/// arguments.
#[must_use]
pub fn spells(function: &str, written: &str) -> bool {
    if function == written {
        return true;
    }

    let written = path(written);
    let written = parts(&written);
    let named = |of: &str, rest: &str| {
        let function = path(&format!("{of}{rest}"));
        let function = parts(&function);
        function.len() >= written.len()
            && function
                .iter()
                .rev()
                .zip(written.iter().rev())
                .all(|(part, written)| {
                    part == written
                        || (!written.contains('<') && without_arguments(part) == *written)
                })
    };

    match implementation(function) {
        Some((of, implemented, rest)) => {
            named(of, rest) || implemented.is_some_and(|implemented| named(implemented, rest))
        }
        None => named(function, ""),
    }
}

/// `<Type>::method::<T>` as `Type::method<T>`.
fn path(name: &str) -> String {
    let unwrapped = match implementation(name) {
        Some((of, None, rest)) => &format!("{of}{rest}"),
        _ => name,
    };
    unwrapped.replace("::<", "<")
}

fn parts(path: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_usize;

    for (at, character) in path.char_indices() {
        match character {
            '>' if path[..at].ends_with('-') => {}
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && path[start..at].ends_with(':') => {
                parts.push(&path[start..at - 1]);
                start = at + 1;
            }
            _ => {}
        }
    }

    parts.push(&path[start..]);
    parts
}

fn without_arguments(part: &str) -> &str {
    part.split_once('<')
        .filter(|(name, _)| !name.is_empty() && part.ends_with('>'))
        .map_or(part, |(name, _)| name)
}

#[cfg(test)]
mod tests {
    use super::spells;

    #[test]
    fn a_method_goes_by_its_type_and_by_its_trait() {
        let square = "<shapes::Square as shapes::Shape<u32>>::area";
        let poll = "<app::Timer<fn() -> u8> as core::future::Future>::poll";
        let push = "<app::Stack<u8>>::push::<u16>";

        for (function, written) in [
            (square, "area"),
            (square, "Square::area"),
            (square, "shapes::Square::area"),
            (square, "Shape::area"),
            (square, "Shape<u32>::area"),
            (square, "shapes::Shape::area"),
            (square, square),
            (poll, "Timer::poll"),
            (poll, "Future::poll"),
            (push, "Stack::push"),
            (push, "Stack<u8>::push"),
            (push, "Stack::push<u16>"),
            (push, "<app::Stack<u8>>::push"),
            ("app::main::{closure#0}", "main::{closure#0}"),
            ("<[app::Row]>::sort", "[app::Row]::sort"),
        ] {
            assert!(spells(function, written), "{function} as {written}");
        }

        for (function, written) in [
            (square, "Circle::area"),
            (square, "quare::area"),
            (square, "Square"),
            (square, "Shape<u8>::area"),
            (square, "Square::Shape::area"),
            (square, "round::Square::area"),
            (push, "Stack<u16>::push"),
            (push, "Stack::push<u8>"),
            (push, ""),
            ("app::main::{closure#0}", "main"),
        ] {
            assert!(!spells(function, written), "{function} as {written}");
        }
    }
}
