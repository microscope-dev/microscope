use microscope_engine::{BaseTypeEncoding, ByteOrder, ModuleImage, TypeInfo, TypeKind};

use super::super::format::register_bytes;

enum WatchedScalar {
    Integer { signed: bool },
    Boolean,
    Float,
    Address,
}

pub fn hit_values(
    hit: &microscope_engine::WatchpointHit,
    type_info: Option<&TypeInfo>,
    image: Option<&ModuleImage>,
) -> (String, String) {
    let shown = |value: Option<&str>, bytes: Option<&[u8]>| {
        value.map_or_else(|| watched_bytes(bytes, type_info, image), str::to_owned)
    };
    (
        shown(hit.previous_value.as_deref(), hit.previous.as_deref()),
        shown(hit.current_value.as_deref(), hit.current.as_deref()),
    )
}

pub fn watched_bytes(
    bytes: Option<&[u8]>,
    type_info: Option<&TypeInfo>,
    image: Option<&ModuleImage>,
) -> String {
    let Some(bytes) = bytes else {
        return "<unreadable>".to_owned();
    };

    #[expect(clippy::indexing_slicing, reason = "callers pass at most 16 bytes")]
    let little_endian = |bytes: &[u8]| {
        debug_assert!(bytes.len() <= 16, "{} bytes do not fit a u128", bytes.len());
        let mut word = [0_u8; 16];
        word[..bytes.len()].copy_from_slice(bytes);
        u128::from_le_bytes(word)
    };

    match (
        type_info.and_then(|info| watched_scalar(info, image)),
        bytes.len(),
    ) {
        (Some(WatchedScalar::Integer { signed }), length @ 1..=16) => {
            let value = little_endian(bytes);
            if signed {
                let shift = 128 - 8 * length;
                ((value.cast_signed() << shift) >> shift).to_string()
            } else {
                value.to_string()
            }
        }
        (Some(WatchedScalar::Boolean), 1) => bytes.iter().any(|&byte| byte != 0).to_string(),
        (Some(WatchedScalar::Float), 4) => bytes.first_chunk::<4>().map_or_else(
            || register_bytes(bytes, ByteOrder::Little),
            |chunk| {
                microscope_engine::float_text(microscope_engine::FloatValue::Binary32(
                    u32::from_le_bytes(*chunk),
                ))
            },
        ),
        (Some(WatchedScalar::Float), 8) => bytes.first_chunk::<8>().map_or_else(
            || register_bytes(bytes, ByteOrder::Little),
            |chunk| {
                microscope_engine::float_text(microscope_engine::FloatValue::Binary64(
                    u64::from_le_bytes(*chunk),
                ))
            },
        ),
        (Some(WatchedScalar::Address), 8) => format!("{:#x}", little_endian(bytes)),
        _ => register_bytes(bytes, ByteOrder::Little),
    }
}

fn watched_scalar(type_info: &TypeInfo, image: Option<&ModuleImage>) -> Option<WatchedScalar> {
    const MAX_TYPE_CHAIN: usize = 16;
    let mut current = type_info;

    for _ in 0..MAX_TYPE_CHAIN {
        let next = match &current.kind {
            TypeKind::Base(base)
            | TypeKind::Enumeration {
                representation: base,
                ..
            } => {
                return Some(match base.encoding {
                    BaseTypeEncoding::Boolean => WatchedScalar::Boolean,
                    BaseTypeEncoding::Floating => WatchedScalar::Float,
                    BaseTypeEncoding::ComplexFloating => return None,
                    BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter => {
                        WatchedScalar::Integer { signed: true }
                    }
                    _ => WatchedScalar::Integer { signed: false },
                });
            }
            TypeKind::Pointer { .. } | TypeKind::Reference { .. } => {
                return Some(WatchedScalar::Address);
            }

            TypeKind::Modified { target, .. }
            | TypeKind::Named {
                target: Some(target),
                ..
            } => *target,
            _ => return None,
        };

        current = image
            .filter(|image| image.id() == next.image)?
            .type_info(next)?;
    }

    None
}
