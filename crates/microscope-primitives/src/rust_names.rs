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
