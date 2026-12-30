use microscope_engine::{RegisterValue, StopContext};

use super::handles::{Exhausted, Location, References, Variables};
use super::protocol::{PresentationHint, VariableDto, VariableMeta};
use crate::present::format::register_bytes;
use crate::present::{Expand, Row};

#[derive(Debug, Clone, Copy, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is an independent client capability"
)]
pub struct Options {
    pub types: bool,

    pub memory: bool,

    pub hex: bool,

    pub drawings: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Display {
    pub hex: bool,
}

pub fn variable(
    row: Row,
    context: StopContext,
    options: Options,
    references: &mut References,
) -> Result<VariableDto, Exhausted> {
    let mut meta = VariableMeta {
        type_name: options.types.then(|| {
            row.type_name
                .as_deref()
                .unwrap_or("<unknown type>")
                .to_owned()
        }),
        declaration_location_reference: row
            .declaration
            .clone()
            .map(|(module, location)| references.location(Location::Declared { module, location }))
            .transpose()?,
        ..VariableMeta::default()
    };
    let evaluate_name = row.evaluate_name().map(ToString::to_string);
    let presentation_hint = if let Some(details) = row.details {
        match details.expand {
            Some(Expand::Children {
                reference: children,
                counts,
                indexed,
            }) => {
                meta.indexed_variables = counts.indexed;
                meta.named_variables = counts.named;
                meta.variables_reference = references.variables(Variables::Children {
                    context,
                    reference: children,
                    path: row.path,
                    indexed,
                })?;
            }
            Some(Expand::Pointee(dereference)) => {
                meta.variables_reference = references.variables(Variables::Pointee {
                    context,
                    reference: dereference,
                    name: row.name.as_str().into(),
                    path: row.path,
                })?;
            }
            None => {}
        }

        if let Some(address) = details.code {
            meta.value_location_reference = Some(references.location(Location::Code(address))?);
        }

        if options.memory
            && let Some(address) = details.memory
        {
            meta.memory_reference = Some(format!("{address:#x}"));
        }

        let mut attributes = Vec::new();
        if !details.editable {
            attributes.push("readOnly");
        }
        if details.constant {
            attributes.push("constant");
        }
        if details.text_view {
            attributes.push("rawString");
        }

        if options.drawings && !details.drawings.is_empty() {
            meta.microscope_drawings =
                Some(details.drawings.iter().map(ToString::to_string).collect());
        }

        Some(PresentationHint {
            kind: if details.aggregate { "class" } else { "data" },
            attributes,
        })
    } else {
        None
    };

    Ok(VariableDto {
        name: row.name,
        value: row.text,
        evaluate_name,
        presentation_hint,
        meta,
    })
}

pub fn register(
    value: &RegisterValue,
    byte_order: microscope_engine::ByteOrder,
    innermost: bool,
) -> VariableDto {
    let name = value.register.name.as_ref();
    let evaluate_name = name
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
        .then(|| format!("${name}"));
    let attributes = if innermost && value.bytes.is_some() {
        Vec::new()
    } else {
        vec!["readOnly"]
    };

    VariableDto {
        name: name.to_owned(),
        value: value.bytes.as_ref().map_or_else(
            || "<not saved>".to_owned(),
            |bytes| register_bytes(bytes, byte_order),
        ),
        evaluate_name,
        presentation_hint: Some(PresentationHint {
            kind: "data",
            attributes,
        }),
        meta: VariableMeta::default(),
    }
}

pub fn truncation(description: String) -> VariableDto {
    VariableDto {
        name: "<truncated>".to_owned(),
        value: description,
        evaluate_name: None,
        presentation_hint: Some(PresentationHint {
            kind: "virtual",
            attributes: vec!["readOnly"],
        }),
        meta: VariableMeta::default(),
    }
}
