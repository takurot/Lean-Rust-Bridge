//! Normalized Common IR schema, canonical JSON serialization, and SHA-256 digest.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Current Normalized IR schema version.
pub const IR_SCHEMA_VERSION: u32 = 1;

/// Supported scalar primitive types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IrPrimitive {
    Bool,
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
}

impl IrPrimitive {
    /// Returns the Lean 4 target type name.
    pub fn lean_name(self) -> &'static str {
        match self {
            Self::Bool => "Bool",
            Self::U8 => "UInt8",
            Self::I8 => "Int8",
            Self::U16 => "UInt16",
            Self::I16 => "Int16",
            Self::U32 => "UInt32",
            Self::I32 => "Int32",
            Self::U64 => "UInt64",
            Self::I64 => "Int64",
        }
    }

    /// Returns the Rust primitive name.
    pub fn rust_name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::U8 => "u8",
            Self::I8 => "i8",
            Self::U16 => "u16",
            Self::I16 => "i16",
            Self::U32 => "u32",
            Self::I32 => "i32",
            Self::U64 => "u64",
            Self::I64 => "i64",
        }
    }

    /// Returns the inclusive bounds for signed integer primitives.
    pub fn signed_bounds(self) -> Option<(i64, i64)> {
        match self {
            Self::I8 => Some((i64::from(i8::MIN), i64::from(i8::MAX))),
            Self::I16 => Some((i64::from(i16::MIN), i64::from(i16::MAX))),
            Self::I32 => Some((i64::from(i32::MIN), i64::from(i32::MAX))),
            Self::I64 => Some((i64::MIN, i64::MAX)),
            _ => None,
        }
    }

    /// Returns the inclusive upper bound for unsigned integer primitives (`None` for `bool`).
    pub fn max_uint_value(self) -> Option<u64> {
        match self {
            Self::Bool | Self::I8 | Self::I16 | Self::I32 | Self::I64 => None,
            Self::U8 => Some(u8::MAX as u64),
            Self::U16 => Some(u16::MAX as u64),
            Self::U32 => Some(u32::MAX as u64),
            Self::U64 => Some(u64::MAX),
        }
    }
}

/// Ordered primitive mapping rule recorded in `IrMappingRules`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrPrimitiveMapping {
    pub rust: String,
    pub lean: String,
}

/// Concrete type/wire mapping rules embedded in the IR digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrMappingRules {
    pub codec_version: u32,
    pub int_encoding: String,
    pub result_mapping: String,
    pub event_unit_only: bool,
    pub lean_derives: Vec<String>,
    pub primitives: Vec<IrPrimitiveMapping>,
}

impl IrMappingRules {
    /// Returns the MVP v1 mapping rules contract.
    pub fn mvp_v1() -> Self {
        Self {
            codec_version: 1,
            int_encoding: "unsigned_decimal_string".to_owned(),
            result_mapping: "Except E T".to_owned(),
            event_unit_only: true,
            lean_derives: vec!["Repr".to_owned(), "DecidableEq".to_owned()],
            primitives: [
                IrPrimitive::Bool,
                IrPrimitive::U8,
                IrPrimitive::U16,
                IrPrimitive::U32,
                IrPrimitive::U64,
            ]
            .into_iter()
            .map(|p| IrPrimitiveMapping {
                rust: p.rust_name().to_owned(),
                lean: p.lean_name().to_owned(),
            })
            .collect(),
        }
    }
}

impl IrMappingRules {
    pub(crate) fn for_types(types: &[IrTypeDef], event_type: &str) -> Self {
        let mut rules = Self::mvp_v1();
        rules.event_unit_only = types.iter().find(|ty| ty.name == event_type).is_some_and(|ty| {
            matches!(&ty.kind, IrTypeKind::Enum { variants } if !variants.iter().any(IrEnumVariant::has_payload))
        });
        if types
            .iter()
            .flat_map(IrTypeDef::type_refs)
            .any(IrTypeRef::uses_signed_integer)
        {
            rules.int_encoding = "canonical_decimal_string".to_owned();
            rules.primitives.extend(
                [
                    IrPrimitive::I8,
                    IrPrimitive::I16,
                    IrPrimitive::I32,
                    IrPrimitive::I64,
                ]
                .into_iter()
                .map(|primitive| IrPrimitiveMapping {
                    rust: primitive.rust_name().to_owned(),
                    lean: primitive.lean_name().to_owned(),
                }),
            );
        }
        rules
    }
}

/// Type reference inside a struct field or enum payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum IrTypeRef {
    Primitive(IrPrimitive),
    Model(String),
    Option(Box<IrTypeRef>),
    Vec {
        max_len: u32,
        element: Box<IrTypeRef>,
    },
    String(u32),
}

impl IrTypeRef {
    pub(crate) fn model_name(&self) -> Option<&str> {
        match self {
            Self::Model(name) => Some(name),
            Self::Option(inner) | Self::Vec { element: inner, .. } => inner.model_name(),
            Self::Primitive(_) | Self::String(_) => None,
        }
    }

    pub(crate) fn uses_collection(&self) -> bool {
        match self {
            Self::Vec { .. } | Self::String(_) => true,
            Self::Option(inner) => inner.uses_collection(),
            Self::Primitive(_) | Self::Model(_) => false,
        }
    }

    pub(crate) fn uses_option(&self) -> bool {
        match self {
            Self::Option(_) => true,
            Self::Vec { element, .. } => element.uses_option(),
            Self::Primitive(_) | Self::String(_) | Self::Model(_) => false,
        }
    }

    pub(crate) fn uses_signed_integer(&self) -> bool {
        match self {
            Self::Primitive(primitive) => primitive.signed_bounds().is_some(),
            Self::Option(inner) | Self::Vec { element: inner, .. } => inner.uses_signed_integer(),
            Self::Model(_) | Self::String(_) => false,
        }
    }
}

/// Named public struct field in source declaration order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrStructField {
    pub name: String,
    pub ty: IrTypeRef,
}

/// Enum variant in source declaration order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrEnumVariant {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<IrTypeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fields: Option<IrVariantFields>,
}

/// Named and multi-field tuple payloads use a JSON object under the variant's value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "fields", rename_all = "snake_case")]
pub enum IrVariantFields {
    Tuple(Vec<IrStructField>),
    Named(Vec<IrStructField>),
}

impl IrVariantFields {
    pub(crate) fn fields(&self) -> &[IrStructField] {
        match self {
            Self::Tuple(fields) | Self::Named(fields) => fields,
        }
    }
}

impl IrEnumVariant {
    pub(crate) fn type_refs(&self) -> impl Iterator<Item = &IrTypeRef> {
        self.payload.iter().chain(
            self.fields
                .iter()
                .flat_map(|fields| fields.fields().iter().map(|field| &field.ty)),
        )
    }

    pub(crate) fn has_payload(&self) -> bool {
        self.payload.is_some() || self.fields.is_some()
    }

    pub(crate) fn valid_fields(&self) -> bool {
        let Some(fields) = &self.fields else {
            return true;
        };
        if self.payload.is_some() {
            return false;
        }
        match fields {
            IrVariantFields::Tuple(fields) => {
                fields.len() >= 2
                    && fields
                        .iter()
                        .enumerate()
                        .all(|(idx, field)| field.name == format!("_{idx}"))
            }
            IrVariantFields::Named(fields) => {
                let mut names = std::collections::BTreeSet::new();
                !fields.is_empty()
                    && fields.iter().all(|field| {
                        crate::ident::is_rust_lean_ident(&field.name)
                            && !crate::ident::is_lean_struct_field_collision(&field.name)
                            && names.insert(&field.name)
                    })
            }
        }
    }
}

/// User-defined model kind (`struct` or `enum`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IrTypeKind {
    Struct { fields: Vec<IrStructField> },
    Enum { variants: Vec<IrEnumVariant> },
}

/// Extracted user-defined model declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrTypeDef {
    pub name: String,
    #[serde(flatten)]
    pub kind: IrTypeKind,
}

impl IrTypeDef {
    pub(crate) fn type_refs(&self) -> Box<dyn Iterator<Item = &IrTypeRef> + '_> {
        match &self.kind {
            IrTypeKind::Struct { fields } => Box::new(fields.iter().map(|field| &field.ty)),
            IrTypeKind::Enum { variants } => {
                Box::new(variants.iter().flat_map(IrEnumVariant::type_refs))
            }
        }
    }
}

/// Extracted transition function signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrTransition {
    pub name: String,
    pub state_type: String,
    pub event_type: String,
    pub error_type: String,
}

/// Normalized Common IR document (without spans, timestamps, or absolute paths).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IrDocument {
    pub ir_version: u32,
    pub target_id: String,
    pub crate_name: String,
    pub module_path: String,
    pub source_rel_path: String,
    pub mapping_rules: IrMappingRules,
    pub types: Vec<IrTypeDef>,
    pub transition: IrTransition,
}

/// Normalizes a relative source path to POSIX `/` separators, collapsing `.` and rejecting absolute or `..` paths.
pub fn normalize_source_rel_path(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err("source_rel_path must be non-empty and free of NUL bytes".to_owned());
    }
    let posix = raw.replace('\\', "/");
    if posix.starts_with('/') {
        return Err(format!("absolute path '{raw}' is not allowed in IR"));
    }
    let bytes = posix.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(format!(
            "drive-prefixed absolute path '{raw}' is not allowed in IR"
        ));
    }

    let mut segs: Vec<&str> = Vec::new();
    for seg in posix.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                return Err(format!(
                    "parent traversal `..` in '{raw}' is not allowed in IR"
                ))
            }
            normal => segs.push(normal),
        }
    }
    if segs.is_empty() {
        return Err(format!(
            "path '{raw}' does not denote a relative source file"
        ));
    }
    Ok(segs.join("/"))
}

impl IrDocument {
    /// Serializes the IR deterministically as compact UTF-8 JSON terminated by a single LF (`\n`).
    pub fn canonical_json(&self) -> String {
        let mut json = serde_json::to_string(self).expect("IR serialization must not fail");
        json.push('\n');
        json
    }

    /// Computes the lowercase 64-character hex SHA-256 digest of `canonical_json()`.
    pub fn sha256_hex(&self) -> String {
        let digest = Sha256::digest(self.canonical_json().as_bytes());
        let mut out = String::with_capacity(64);
        for byte in digest {
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_source_rel_paths_and_rejects_traversal_or_absolute() {
        assert_eq!(
            normalize_source_rel_path(r".\src\counter.rs").unwrap(),
            "src/counter.rs"
        );
        assert_eq!(
            normalize_source_rel_path("src/./nested/mod.rs").unwrap(),
            "src/nested/mod.rs"
        );
        for bad in [
            "",
            " ",
            ".",
            "/abs/path.rs",
            "C:\\src\\lib.rs",
            "../up.rs",
            "src/../a.rs",
        ] {
            assert!(normalize_source_rel_path(bad).is_err(), "for {bad:?}");
        }
    }

    #[test]
    fn produces_deterministic_canonical_json_with_trailing_lf_and_sha256() {
        let doc = IrDocument {
            ir_version: IR_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            crate_name: "counter_poc".to_owned(),
            module_path: "counter_poc::counter".to_owned(),
            source_rel_path: "src/counter.rs".to_owned(),
            mapping_rules: IrMappingRules::mvp_v1(),
            types: vec![IrTypeDef {
                name: "State".to_owned(),
                kind: IrTypeKind::Struct {
                    fields: vec![IrStructField {
                        name: "count".to_owned(),
                        ty: IrTypeRef::Primitive(IrPrimitive::U8),
                    }],
                },
            }],
            transition: IrTransition {
                name: "step".to_owned(),
                state_type: "State".to_owned(),
                event_type: "Event".to_owned(),
                error_type: "Error".to_owned(),
            },
        };
        let json = doc.canonical_json();
        assert!(json.ends_with('\n'));
        assert_eq!(json.matches('\n').count(), 1);
        let hex = doc.sha256_hex();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(hex, doc.sha256_hex());
        assert!(IrPrimitive::Bool.max_uint_value().is_none());
        assert_eq!(IrPrimitive::U64.max_uint_value(), Some(u64::MAX));
    }
}
