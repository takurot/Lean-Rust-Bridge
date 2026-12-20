//! `syn` AST extractor, MVP validator, and Config ↔ IR semantic validator.

use crate::config::LoadedConfig;
use crate::ident::{
    is_ascii_ident_syntax, is_lean_enum_variant_collision, is_lean_generated_type_collision,
    is_lean_reserved, is_lean_struct_field_collision, is_raw_ident,
    is_reserved_generated_module_name, is_rust_ident, is_rust_keyword, is_valid_module_path,
    is_valid_target_id_ident,
};
use crate::ir::{
    normalize_source_rel_path, IrDocument, IrEnumVariant, IrMappingRules, IrPrimitive,
    IrStructField, IrTransition, IrTypeDef, IrTypeKind, IrTypeRef, IrVariantFields,
    IR_SCHEMA_VERSION,
};
use crate::test_gen::compute_coverage_spec;
use lean_bridge_runtime::coverage::VerificationMode;
use lean_bridge_runtime::oracle::ExitCode;
use proc_macro2::{Span, TokenStream};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    AttrStyle, Attribute, Expr, ExprLit, Fields, FnArg, GenericArgument, ImplItem, Item, ItemEnum,
    ItemFn, ItemStruct, Lit, Meta, Pat, PathArguments, ReturnType, Token, TraitItem, Type, UseTree,
    Visibility,
};
use thiserror::Error;

/// 1-based source location for diagnostics (separated from canonical IR).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLocation {
    pub line: usize,
    pub column: usize,
}

/// Structured extraction or Config↔IR validation diagnostic (`Exit 4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractDiagnostic {
    pub path: String,
    pub location: Option<SourceLocation>,
    pub code: &'static str,
    pub reason: String,
    pub hint: String,
}

impl fmt::Display for ExtractDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.location {
            Some(loc) => write!(
                f,
                "{}:{}:{} [{}]: {}. Hint: {}",
                self.path, loc.line, loc.column, self.code, self.reason, self.hint
            ),
            None => write!(
                f,
                "{} [{}]: {}. Hint: {}",
                self.path, self.code, self.reason, self.hint
            ),
        }
    }
}

/// Extraction and validation error carrying one or more diagnostics (`Exit 4`).
#[derive(Debug, Error)]
#[error("{}", format_diagnostics(.diagnostics))]
pub struct ExtractError {
    pub diagnostics: Vec<ExtractDiagnostic>,
}

fn format_diagnostics(diags: &[ExtractDiagnostic]) -> String {
    diags
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

impl ExtractError {
    /// All AST extraction and Config↔IR mismatch errors map to `ExitCode::ConfigOrSyntaxError` (4).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

/// Source locations separated from `IrDocument` for diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractionSpans {
    pub types: BTreeMap<String, SourceLocation>,
    pub fields: BTreeMap<(String, String), SourceLocation>,
    pub variants: BTreeMap<(String, String), SourceLocation>,
    pub transition: Option<SourceLocation>,
}

/// Extraction result pairing normalized IR, its SHA-256 digest, and diagnostic spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedTarget {
    pub ir: IrDocument,
    pub ir_digest: String,
    pub spans: ExtractionSpans,
}

/// Context provided by config/cargo metadata for IR normalization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractContext {
    pub target_id: String,
    pub crate_name: String,
    pub module: String,
    pub source_rel_path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Directive {
    Model,
    Transition,
}

struct ParsedField {
    name: String,
    ty: Type,
    loc: SourceLocation,
}

struct ParsedVariant {
    name: String,
    payload: Option<Type>,
    fields: Option<ParsedVariantFields>,
    loc: SourceLocation,
}

enum ParsedVariantFields {
    Tuple(Vec<ParsedField>),
    Named(Vec<ParsedField>),
}

enum ParsedModelKind {
    Struct(Vec<ParsedField>),
    Enum(Vec<ParsedVariant>),
}

struct ParsedModel {
    name: String,
    loc: SourceLocation,
    kind: ParsedModelKind,
}

struct ParsedTransition {
    name: String,
    loc: SourceLocation,
    arg1: Type,
    arg2: Type,
    ret: ReturnType,
}

struct FileSymbols {
    type_aliases: HashSet<String>,
    shadowed_std: HashSet<String>,
}

fn span_loc(span: Span) -> SourceLocation {
    let lc = span.start();
    SourceLocation {
        line: lc.line,
        column: lc.column + 1,
    }
}

fn make_diag(
    path: &str,
    span: Option<Span>,
    code: &'static str,
    reason: impl Into<String>,
    hint: impl Into<String>,
) -> ExtractDiagnostic {
    ExtractDiagnostic {
        path: path.to_owned(),
        location: span.map(span_loc),
        code,
        reason: reason.into(),
        hint: hint.into(),
    }
}

fn err_single(diag: ExtractDiagnostic) -> ExtractError {
    ExtractError {
        diagnostics: vec![diag],
    }
}

fn validate_extract_context(ctx: &ExtractContext) -> Result<String, ExtractError> {
    let norm_path = normalize_source_rel_path(&ctx.source_rel_path).map_err(|reason| {
        err_single(make_diag(
            &ctx.source_rel_path,
            None,
            "INVALID_SOURCE_PATH",
            reason,
            "configure `target.source` as a relative POSIX path",
        ))
    })?;
    if !is_valid_target_id_ident(&ctx.target_id)
        || is_reserved_generated_module_name(&ctx.target_id)
    {
        return Err(err_single(make_diag(
            &norm_path,
            None,
            "INVALID_CONTEXT",
            format!("invalid extract context target_id '{}'", ctx.target_id),
            "set a valid non-reserved ASCII identifier for `target.id`",
        )));
    }
    if !is_rust_ident(&ctx.crate_name) {
        return Err(err_single(make_diag(
            &norm_path,
            None,
            "INVALID_CONTEXT",
            format!("invalid extract context crate_name '{}'", ctx.crate_name),
            "provide a valid ASCII Rust crate identifier",
        )));
    }
    if !is_valid_module_path(&ctx.module) {
        return Err(err_single(make_diag(
            &norm_path,
            None,
            "INVALID_CONTEXT",
            format!("invalid extract context module '{}'", ctx.module),
            "provide `::`-separated ASCII module identifiers",
        )));
    }
    Ok(norm_path)
}

/// Extracts and validates a target Rust source string into Normalized IR + SHA-256 + spans.
pub fn extract_from_str(
    source: &str,
    ctx: &ExtractContext,
) -> Result<ExtractedTarget, ExtractError> {
    extract_from_str_with_lengths(source, ctx, &BTreeMap::new())
}

fn extract_from_str_with_lengths(
    source: &str,
    ctx: &ExtractContext,
    max_lengths: &BTreeMap<String, u32>,
) -> Result<ExtractedTarget, ExtractError> {
    let norm_path = validate_extract_context(ctx)?;

    let file = syn::parse_file(source).map_err(|e| {
        err_single(make_diag(
            &norm_path,
            Some(e.span()),
            "SYNTAX_ERROR",
            format!("Rust syntax parse error: {e}"),
            "fix the Rust syntax error in the target source file",
        ))
    })?;

    let mut diags = Vec::new();
    check_no_cfg_attrs(&norm_path, &file.attrs, &mut diags);
    check_inner_directives(&norm_path, &file.attrs, &mut diags);
    scan_nested_items_and_macros(&norm_path, &file.items, &mut diags);
    let symbols = collect_file_symbols(&file.items);

    let mut models: Vec<ParsedModel> = Vec::new();
    let mut model_indices: HashMap<String, usize> = HashMap::new();
    let mut transitions: Vec<ParsedTransition> = Vec::new();

    for item in &file.items {
        let attrs = item_attrs(item);
        check_inner_directives(&norm_path, attrs, &mut diags);
        let Some(directive) = parse_outer_directives(&norm_path, attrs, &mut diags) else {
            continue;
        };
        match (directive, item) {
            (Directive::Model, Item::Struct(st)) => {
                if let Some(m) = parse_model_struct(&norm_path, st, &mut diags) {
                    if model_indices.contains_key(&m.name) {
                        diags.push(make_diag(
                            &norm_path,
                            Some(st.ident.span()),
                            "DUPLICATE_MODEL",
                            format!("duplicate @lean_bridge model '{}'", m.name),
                            "give each annotated model a unique name",
                        ));
                    } else {
                        model_indices.insert(m.name.clone(), models.len());
                        models.push(m);
                    }
                }
            }
            (Directive::Model, Item::Enum(en)) => {
                if let Some(m) = parse_model_enum(&norm_path, en, &mut diags) {
                    if model_indices.contains_key(&m.name) {
                        diags.push(make_diag(
                            &norm_path,
                            Some(en.ident.span()),
                            "DUPLICATE_MODEL",
                            format!("duplicate @lean_bridge model '{}'", m.name),
                            "give each annotated model a unique name",
                        ));
                    } else {
                        model_indices.insert(m.name.clone(), models.len());
                        models.push(m);
                    }
                }
            }
            (Directive::Transition, Item::Fn(func)) => {
                if let Some(t) = parse_transition_fn(&norm_path, func, &mut diags) {
                    transitions.push(t);
                }
            }
            (Directive::Model, other) => {
                diags.push(make_diag(
                    &norm_path,
                    Some(other.span()),
                    "MISPLACED_DIRECTIVE",
                    "`@lean_bridge model` is only allowed on top-level `pub struct` or `pub enum`",
                    "move the directive to a `pub struct` or `pub enum` declaration",
                ));
            }
            (Directive::Transition, other) => {
                diags.push(make_diag(
                    &norm_path,
                    Some(other.span()),
                    "MISPLACED_DIRECTIVE",
                    "`@lean_bridge transition` is only allowed on a top-level `pub fn`",
                    "move the directive to a free `pub fn` transition function",
                ));
            }
        }
    }

    if models.is_empty() && diags.is_empty() {
        diags.push(make_diag(
            &norm_path,
            None,
            "NO_MODELS",
            "no `@lean_bridge model` declarations found",
            "annotate target `State`, `Event`, and `Error` types with `/// @lean_bridge model`",
        ));
    }
    if transitions.is_empty() && diags.is_empty() {
        diags.push(make_diag(
            &norm_path,
            None,
            "NO_TRANSITION",
            "no `@lean_bridge transition` function found",
            "annotate one `pub fn` transition with `/// @lean_bridge transition`",
        ));
    } else if transitions.len() > 1 {
        for extra in &transitions[1..] {
            diags.push(ExtractDiagnostic {
                path: norm_path.clone(),
                location: Some(extra.loc),
                code: "MULTIPLE_TRANSITIONS",
                reason: format!(
                    "multiple `@lean_bridge transition` functions found (including '{}'); MVP allows exactly 1",
                    extra.name
                ),
                hint: "keep only one `@lean_bridge transition` function in the target file".to_owned(),
            });
        }
    }

    if !diags.is_empty() {
        return Err(ExtractError { diagnostics: diags });
    }

    let mut spans = ExtractionSpans::default();
    let mut ir_types = Vec::with_capacity(models.len());

    for model in &models {
        spans.types.insert(model.name.clone(), model.loc);
        let kind = match &model.kind {
            ParsedModelKind::Struct(fields) => {
                let mut ir_fields = Vec::with_capacity(fields.len());
                for f in fields {
                    spans
                        .fields
                        .insert((model.name.clone(), f.name.clone()), f.loc);
                    if let Some(ty) = resolve_field_or_payload_type(
                        &norm_path,
                        &f.ty,
                        &model_indices,
                        &symbols,
                        &mut diags,
                    ) {
                        ir_fields.push(IrStructField {
                            name: f.name.clone(),
                            ty,
                        });
                    }
                }
                IrTypeKind::Struct { fields: ir_fields }
            }
            ParsedModelKind::Enum(variants) => {
                let mut ir_variants = Vec::with_capacity(variants.len());
                for v in variants {
                    spans
                        .variants
                        .insert((model.name.clone(), v.name.clone()), v.loc);
                    let payload = match &v.payload {
                        Some(p_ty) => resolve_field_or_payload_type(
                            &norm_path,
                            p_ty,
                            &model_indices,
                            &symbols,
                            &mut diags,
                        ),
                        None => None,
                    };
                    let fields = v.fields.as_ref().map(|fields| {
                        let (parsed, named) = match fields {
                            ParsedVariantFields::Tuple(fields) => (fields, false),
                            ParsedVariantFields::Named(fields) => (fields, true),
                        };
                        let fields = parsed
                            .iter()
                            .filter_map(|field| {
                                resolve_field_or_payload_type(
                                    &norm_path,
                                    &field.ty,
                                    &model_indices,
                                    &symbols,
                                    &mut diags,
                                )
                                .map(|ty| IrStructField {
                                    name: field.name.clone(),
                                    ty,
                                })
                            })
                            .collect();
                        if named {
                            IrVariantFields::Named(fields)
                        } else {
                            IrVariantFields::Tuple(fields)
                        }
                    });
                    ir_variants.push(IrEnumVariant {
                        name: v.name.clone(),
                        payload,
                        fields,
                    });
                }
                IrTypeKind::Enum {
                    variants: ir_variants,
                }
            }
        };
        ir_types.push(IrTypeDef {
            name: model.name.clone(),
            kind,
        });
    }

    let trans = &transitions[0];
    spans.transition = Some(trans.loc);

    if model_indices.contains_key(&trans.name) {
        diags.push(ExtractDiagnostic {
            path: norm_path.clone(),
            location: Some(trans.loc),
            code: "RESERVED_IDENTIFIER",
            reason: format!(
                "transition function '{}' conflicts with `@lean_bridge model` '{}' in Lean namespace `Spec`",
                trans.name, trans.name
            ),
            hint: "rename either the transition function or the model type".to_owned(),
        });
    }

    let ir_transition = validate_transition_signature(
        &norm_path,
        trans,
        &ir_types,
        &model_indices,
        &symbols,
        &mut diags,
    );

    if diags.is_empty() {
        detect_cycles(&norm_path, &ir_types, &spans, &mut diags);
    }

    if !diags.is_empty() {
        return Err(ExtractError { diagnostics: diags });
    }

    let transition =
        ir_transition.expect("validated transition must exist when diagnostics are empty");
    let mut ir = IrDocument {
        ir_version: IR_SCHEMA_VERSION,
        target_id: ctx.target_id.clone(),
        crate_name: ctx.crate_name.clone(),
        module_path: format!("{}::{}", ctx.crate_name, ctx.module),
        source_rel_path: norm_path,
        mapping_rules: IrMappingRules::for_types(&ir_types, &transition.event_type),
        types: ir_types,
        transition,
    };
    configure_collection_lengths(&mut ir, max_lengths)?;
    let ir_digest = ir.sha256_hex();

    Ok(ExtractedTarget {
        ir,
        ir_digest,
        spans,
    })
}

fn configure_collection_lengths(
    ir: &mut IrDocument,
    configured: &BTreeMap<String, u32>,
) -> Result<(), ExtractError> {
    let mut unused = configured.clone();
    let mut missing = Vec::new();
    for ty in &mut ir.types {
        match &mut ty.kind {
            IrTypeKind::Struct { fields } => {
                for field in fields {
                    set_collection_length(
                        &mut field.ty,
                        &format!("{}.{}", ty.name, field.name),
                        &mut unused,
                        &mut missing,
                    );
                }
            }
            IrTypeKind::Enum { variants } => {
                for variant in variants {
                    let key = format!("{}::{}", ty.name, variant.name);
                    if let Some(payload) = &mut variant.payload {
                        set_collection_length(payload, &key, &mut unused, &mut missing);
                    }
                    if let Some(fields) = &mut variant.fields {
                        let fields = match fields {
                            IrVariantFields::Tuple(fields) | IrVariantFields::Named(fields) => {
                                fields
                            }
                        };
                        for field in fields {
                            set_collection_length(
                                &mut field.ty,
                                &format!("{key}.{}", field.name),
                                &mut unused,
                                &mut missing,
                            );
                        }
                    }
                }
            }
        }
    }

    let mut diagnostics = Vec::new();
    for key in missing {
        diagnostics.push(make_diag(
            &ir.source_rel_path,
            None,
            "MISSING_COLLECTION_LENGTH",
            format!("collection at '{key}' needs a length limit"),
            "add the quoted declaration path to `[generation.max_lengths]`",
        ));
    }
    for key in unused.keys() {
        diagnostics.push(make_diag(
            &ir.source_rel_path,
            None,
            "UNUSED_COLLECTION_LENGTH",
            format!("length limit at '{key}' does not refer to a collection"),
            "correct or remove the length limit in `[generation.max_lengths]`",
        ));
    }
    if !diagnostics.is_empty() {
        return Err(ExtractError { diagnostics });
    }
    if configured.is_empty() {
        return Ok(());
    }

    let types = ir.types.iter().map(|ty| (ty.name.as_str(), ty)).collect();
    let mut sizes = BTreeMap::new();
    let mut model_size =
        |name: &str| collection_wire_size(&IrTypeRef::Model(name.to_owned()), &types, &mut sizes);
    let state = model_size(&ir.transition.state_type);
    let event = model_size(&ir.transition.event_type);
    let error = model_size(&ir.transition.error_type);
    // Eval may carry input state, event, and an actual result in the same frame.
    // 256 bytes covers envelope keys, request ID, result wrapper, and line ending.
    if state
        .saturating_add(event)
        .saturating_add(state.max(error))
        .saturating_add(256)
        > lean_bridge_runtime::protocol::MAX_LINE_BYTES
    {
        return Err(err_single(make_diag(
            &ir.source_rel_path,
            None,
            "COLLECTION_FRAME_LIMIT",
            "configured collections can exceed the JSON Lines IPC frame limit",
            "reduce collection limits to fit the largest encoded input and output",
        )));
    }
    Ok(())
}

fn set_collection_length(
    ty: &mut IrTypeRef,
    path: &str,
    unused: &mut BTreeMap<String, u32>,
    missing: &mut Vec<String>,
) {
    let limit = match ty {
        IrTypeRef::String(max) => max,
        IrTypeRef::Vec { max_len, element } => {
            set_collection_length(element, &format!("{path}.item"), unused, missing);
            max_len
        }
        IrTypeRef::Option(inner) => {
            set_collection_length(inner, &format!("{path}.some"), unused, missing);
            return;
        }
        IrTypeRef::Primitive(_) | IrTypeRef::Model(_) => return,
    };
    match unused.remove(path) {
        Some(max) => *limit = max,
        None => missing.push(path.to_owned()),
    }
}

fn collection_wire_size<'a>(
    ty: &IrTypeRef,
    types: &BTreeMap<&'a str, &'a IrTypeDef>,
    sizes: &mut BTreeMap<&'a str, usize>,
) -> usize {
    fn record_size<'a>(
        fields: &[IrStructField],
        types: &BTreeMap<&'a str, &'a IrTypeDef>,
        sizes: &mut BTreeMap<&'a str, usize>,
    ) -> usize {
        fields.iter().fold(2, |size: usize, field| {
            size.saturating_add(field.name.len() + 4)
                .saturating_add(collection_wire_size(&field.ty, types, sizes))
        })
    }

    match ty {
        IrTypeRef::Primitive(_) => 22,
        IrTypeRef::String(max) => (*max as usize).saturating_mul(6).saturating_add(2),
        IrTypeRef::Vec { max_len, element } => (collection_wire_size(element, types, sizes)
            .saturating_add(1))
        .saturating_mul(*max_len as usize)
        .saturating_add(2),
        IrTypeRef::Option(inner) => collection_wire_size(inner, types, sizes).saturating_add(24),
        IrTypeRef::Model(name) => {
            if let Some(size) = sizes.get(name.as_str()) {
                return *size;
            }
            let model = types[name.as_str()];
            let size = match &model.kind {
                IrTypeKind::Struct { fields } => record_size(fields, types, sizes),
                IrTypeKind::Enum { variants } => variants
                    .iter()
                    .map(|variant| {
                        let payload = if let Some(fields) = &variant.fields {
                            record_size(fields.fields(), types, sizes)
                        } else {
                            variant
                                .payload
                                .as_ref()
                                .map_or(0, |ty| collection_wire_size(ty, types, sizes))
                        };
                        payload.saturating_add(variant.name.len() + 20)
                    })
                    .max()
                    .unwrap_or(0),
            };
            sizes.insert(model.name.as_str(), size);
            size
        }
    }
}

fn strip_trailing_components(full: &Path, rel: &Path) -> Option<PathBuf> {
    let full_comps: Vec<_> = full.components().collect();
    let rel_comps: Vec<_> = rel.components().collect();
    if rel_comps.is_empty() || full_comps.len() < rel_comps.len() {
        return None;
    }
    let split_idx = full_comps.len() - rel_comps.len();
    if full_comps[split_idx..] == rel_comps[..] {
        let root: PathBuf = full_comps[..split_idx].iter().collect();
        Some(if root.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            root
        })
    } else {
        None
    }
}

/// Reads a Rust source file and runs `extract_from_str`.
pub fn extract_from_file(
    source_path: &Path,
    ctx: &ExtractContext,
) -> Result<ExtractedTarget, ExtractError> {
    extract_from_file_with_lengths(source_path, ctx, &BTreeMap::new())
}

pub(crate) fn extract_from_file_with_lengths(
    source_path: &Path,
    ctx: &ExtractContext,
    max_lengths: &BTreeMap<String, u32>,
) -> Result<ExtractedTarget, ExtractError> {
    let norm_path = validate_extract_context(ctx)?;
    let meta = fs::symlink_metadata(source_path).map_err(|e| {
        err_single(make_diag(
            &norm_path,
            None,
            "FILE_READ_ERROR",
            format!("failed to read '{norm_path}': {e}"),
            "verify `target.source` exists and is valid UTF-8",
        ))
    })?;
    if meta.file_type().is_symlink() {
        if let Some(inferred_root) = strip_trailing_components(source_path, Path::new(&norm_path)) {
            if let (Ok(canon_root), Ok(canon_file)) = (
                fs::canonicalize(&inferred_root),
                fs::canonicalize(source_path),
            ) {
                if !canon_file.starts_with(&canon_root) {
                    return Err(err_single(make_diag(
                        &norm_path,
                        None,
                        "SYMLINK_OUTSIDE_ROOT",
                        format!("symlink target for '{norm_path}' escapes project root"),
                        "keep `target.source` inside the project root without external symlinks",
                    )));
                }
            }
        }
    }
    let source = fs::read_to_string(source_path).map_err(|e| {
        err_single(make_diag(
            &norm_path,
            None,
            "FILE_READ_ERROR",
            format!("failed to read '{norm_path}': {e}"),
            "verify `target.source` exists and is valid UTF-8",
        ))
    })?;
    extract_from_str_with_lengths(&source, ctx, max_lengths)
}

/// Validates `[target]` identity/source/module/transition and `[generation.ranges]` against extracted IR.
pub fn validate_config_against_ir(
    loaded: &LoadedConfig,
    extracted: &ExtractedTarget,
) -> Result<(), ExtractError> {
    let cfg_path = loaded.config_path.display().to_string();
    let ir = &extracted.ir;
    let mut diags = Vec::new();

    if ir.target_id != loaded.config.target.id {
        diags.push(make_diag(
            &cfg_path,
            None,
            "IR_CONFIG_MISMATCH",
            format!(
                "IR target_id '{}' does not match config target.id '{}'",
                ir.target_id, loaded.config.target.id
            ),
            "re-extract IR using the current lean-bridge.toml target.id",
        ));
    }

    match normalize_source_rel_path(&loaded.config.target.source) {
        Ok(cfg_src) if cfg_src == ir.source_rel_path => {}
        _ => {
            diags.push(make_diag(
                &cfg_path,
                None,
                "IR_CONFIG_MISMATCH",
                format!(
                    "IR source_rel_path '{}' does not match config target.source '{}'",
                    ir.source_rel_path, loaded.config.target.source
                ),
                "re-extract IR using the current lean-bridge.toml target.source",
            ));
        }
    }

    let expected_module_path = format!("{}::{}", ir.crate_name, loaded.config.target.module);
    if ir.module_path != expected_module_path {
        diags.push(make_diag(
            &cfg_path,
            None,
            "IR_CONFIG_MISMATCH",
            format!(
                "IR module_path '{}' does not match config target.module '{}'",
                ir.module_path, loaded.config.target.module
            ),
            "re-extract IR using the current lean-bridge.toml target.module",
        ));
    }

    if ir.transition.name != loaded.config.target.transition {
        diags.push(ExtractDiagnostic {
            path: ir.source_rel_path.clone(),
            location: extracted.spans.transition,
            code: "TRANSITION_NAME_MISMATCH",
            reason: format!(
                "annotated transition function '{}' does not match config target.transition '{}'",
                ir.transition.name, loaded.config.target.transition
            ),
            hint: format!(
                "update `target.transition` in `{cfg_path}` or rename the annotated function"
            ),
        });
    }

    for (key, range) in &loaded.config.generation.ranges {
        let Some((ty_name, field_name)) = key.split_once('.') else {
            diags.push(make_diag(
                &cfg_path,
                None,
                "RANGE_FIELD_NOT_FOUND",
                format!("invalid range key '{key}' (expected `<Type>.<field>`)"),
                "use `<Type>.<field>` such as `\"State.count\"`",
            ));
            continue;
        };
        if field_name.contains('.') {
            diags.push(make_diag(
                &cfg_path,
                None,
                "RANGE_FIELD_NOT_FOUND",
                format!("invalid range key '{key}' (nested dotted paths are not supported; reference the owning struct type directly)"),
                "use `<StructType>.<field>`",
            ));
            continue;
        }
        if range.min > range.max {
            diags.push(make_diag(
                &cfg_path,
                None,
                "RANGE_EMPTY",
                format!(
                    "empty generation range for '{key}': min ({}) > max ({})",
                    range.min, range.max
                ),
                "ensure `min <= max`",
            ));
            continue;
        }

        let Some(ty_def) = ir.types.iter().find(|t| t.name == ty_name) else {
            diags.push(make_diag(
                &cfg_path,
                None,
                "RANGE_TYPE_NOT_FOUND",
                format!("range key '{key}' references unknown model '{ty_name}'"),
                "use a registered `@lean_bridge model` struct name",
            ));
            continue;
        };

        let IrTypeKind::Struct { fields } = &ty_def.kind else {
            diags.push(ExtractDiagnostic {
                path: ir.source_rel_path.clone(),
                location: extracted.spans.types.get(ty_name).copied(),
                code: "RANGE_NOT_STRUCT",
                reason: format!(
                    "range key '{key}' targets enum '{ty_name}', which has no struct fields"
                ),
                hint: "only struct integer fields can have `[generation.ranges]`".to_owned(),
            });
            continue;
        };

        let Some(field_def) = fields.iter().find(|f| f.name == field_name) else {
            diags.push(ExtractDiagnostic {
                path: ir.source_rel_path.clone(),
                location: extracted.spans.types.get(ty_name).copied(),
                code: "RANGE_FIELD_NOT_FOUND",
                reason: format!("struct '{ty_name}' has no field '{field_name}'"),
                hint: "check the field name in `lean-bridge.toml` `[generation.ranges]`".to_owned(),
            });
            continue;
        };

        let field_loc = extracted
            .spans
            .fields
            .get(&(ty_name.to_owned(), field_name.to_owned()))
            .copied();

        let IrTypeRef::Primitive(prim) = field_def.ty else {
            diags.push(ExtractDiagnostic {
                path: ir.source_rel_path.clone(),
                location: field_loc,
                code: "RANGE_NON_INTEGER_FIELD",
                reason: format!("field '{key}' is a composite model type, not an unsigned integer"),
                hint: "apply ranges only to `u8`, `u16`, `u32`, or `u64` fields".to_owned(),
            });
            continue;
        };

        let Some(max_allowed) = prim.max_uint_value() else {
            diags.push(ExtractDiagnostic {
                path: ir.source_rel_path.clone(),
                location: field_loc,
                code: "RANGE_NON_INTEGER_FIELD",
                reason: format!(
                    "field '{key}' has type `{}`, which does not accept integer ranges",
                    prim.rust_name()
                ),
                hint: format!(
                    "use an unsigned type (`u8`, `u16`, `u32`, or `u64`) or remove `{key}` from `[generation.ranges]`"
                ),
            });
            continue;
        };

        if range.max > max_allowed {
            diags.push(ExtractDiagnostic {
                path: ir.source_rel_path.clone(),
                location: field_loc,
                code: "RANGE_OUT_OF_BOUNDS",
                reason: format!(
                    "range [{}, {}] for '{key}' exceeds `{}` maximum ({max_allowed})",
                    range.min,
                    range.max,
                    prim.rust_name()
                ),
                hint: format!("set `max <= {max_allowed}`"),
            });
        }
    }

    if diags.is_empty() && loaded.config.verification.mode == VerificationMode::Exhaustive {
        match compute_coverage_spec(ir, &loaded.config)
            .map_err(|e| e.to_string())
            .and_then(|spec| spec.resolve_execution_mode().map(|_| ()))
        {
            Ok(()) => {}
            Err(reason) => {
                diags.push(make_diag(
                    &cfg_path,
                    None,
                    "EXHAUSTIVE_THRESHOLD_EXCEEDED",
                    reason,
                    "lower `[generation.ranges]`, raise `[verification].exhaustive_threshold`, or set `mode = \"auto\"`",
                ));
            }
        }
    }

    if diags.is_empty() {
        Ok(())
    } else {
        Err(ExtractError { diagnostics: diags })
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn is_lean_bridge_prefix(trimmed: &str) -> bool {
    const PREFIX: &str = "@lean_bridge";
    if !trimmed.starts_with(PREFIX) {
        return false;
    }
    match trimmed.as_bytes().get(PREFIX.len()) {
        None => true,
        Some(b) => !b.is_ascii_alphanumeric() && *b != b'_',
    }
}

fn clean_doc_line(line: &str) -> &str {
    let t = line.trim();
    t.strip_prefix('*').map_or(t, str::trim)
}

fn doc_lines(attr: &Attribute) -> Option<Vec<String>> {
    if !attr.path().is_ident("doc") {
        return None;
    }
    if let Meta::NameValue(nv) = &attr.meta {
        if let Expr::Lit(ExprLit {
            lit: Lit::Str(lit_str),
            ..
        }) = &nv.value
        {
            return Some(
                lit_str
                    .value()
                    .lines()
                    .map(|l| clean_doc_line(l).to_owned())
                    .collect(),
            );
        }
    }
    None
}

fn check_no_cfg_attrs(path: &str, attrs: &[Attribute], diags: &mut Vec<ExtractDiagnostic>) {
    for attr in attrs {
        if attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr") {
            diags.push(make_diag(
                path,
                Some(attr.span()),
                "CFG_NOT_SUPPORTED",
                "`#[cfg]` / `#[cfg_attr]` conditional compilation is not supported on bridge targets",
                "remove conditional attributes from `@lean_bridge` declarations and file scope",
            ));
        }
    }
}

fn check_inner_directives(path: &str, attrs: &[Attribute], diags: &mut Vec<ExtractDiagnostic>) {
    for attr in attrs {
        if matches!(attr.style, AttrStyle::Inner(_)) {
            if let Some(lines) = doc_lines(attr) {
                for line in lines {
                    if is_lean_bridge_prefix(line.trim()) {
                        diags.push(make_diag(
                            path,
                            Some(attr.span()),
                            "INNER_DIRECTIVE",
                            format!("inner doc directive `{}` is not allowed", line.trim()),
                            "use an outer doc comment `/// @lean_bridge ...` on top-level items",
                        ));
                    }
                }
            }
        }
    }
}

fn parse_outer_directives(
    path: &str,
    attrs: &[Attribute],
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<Directive> {
    let mut found: Vec<(Directive, Span)> = Vec::new();
    for attr in attrs {
        if !matches!(attr.style, AttrStyle::Outer) {
            continue;
        }
        let Some(lines) = doc_lines(attr) else {
            continue;
        };
        for line in lines {
            let trimmed = line.trim();
            if trimmed == "@lean_bridge model" {
                found.push((Directive::Model, attr.span()));
            } else if trimmed == "@lean_bridge transition" {
                found.push((Directive::Transition, attr.span()));
            } else if is_lean_bridge_prefix(trimmed) {
                diags.push(make_diag(
                    path,
                    Some(attr.span()),
                    "UNKNOWN_DIRECTIVE",
                    format!("unknown lean_bridge directive '{trimmed}'"),
                    "use exact `/// @lean_bridge model` or `/// @lean_bridge transition`",
                ));
            }
        }
    }
    if found.len() > 1 {
        diags.push(make_diag(
            path,
            Some(found[1].1),
            "DUPLICATE_DIRECTIVE",
            "multiple `@lean_bridge` directives on a single declaration",
            "keep exactly one `@lean_bridge` directive per declaration",
        ));
    }
    found.first().map(|x| x.0)
}

fn reject_any_directive_in_attrs(
    path: &str,
    attrs: &[Attribute],
    code: &'static str,
    context: &str,
    diags: &mut Vec<ExtractDiagnostic>,
) {
    check_inner_directives(path, attrs, diags);
    for attr in attrs {
        if let Some(lines) = doc_lines(attr) {
            for line in lines {
                let trimmed = line.trim();
                if is_lean_bridge_prefix(trimmed) {
                    diags.push(make_diag(
                        path,
                        Some(attr.span()),
                        code,
                        format!("`@lean_bridge` directive '{trimmed}' is not allowed {context}"),
                        "declare `@lean_bridge` items as plain top-level declarations without macros or nested blocks",
                    ));
                }
            }
        }
    }
}

fn check_macro_tokens(
    path: &str,
    tokens: &TokenStream,
    span: Span,
    diags: &mut Vec<ExtractDiagnostic>,
) {
    let rendered = tokens.to_string();
    if rendered.contains("@lean_bridge") || rendered.contains("@ lean_bridge") {
        diags.push(make_diag(
            path,
            Some(span),
            "MACRO_GENERATED_ITEM",
            "macro invocations cannot define `@lean_bridge` declarations",
            "expand the declarations directly as top-level Rust items",
        ));
    }
}

fn scan_block(path: &str, block: &syn::Block, diags: &mut Vec<ExtractDiagnostic>) {
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Item(sub) => {
                reject_any_directive_in_attrs(
                    path,
                    item_attrs(sub),
                    "MISPLACED_DIRECTIVE",
                    "inside a function body",
                    diags,
                );
                scan_nested_items_and_macros(path, std::slice::from_ref(sub), diags);
            }
            syn::Stmt::Macro(m) => {
                reject_any_directive_in_attrs(
                    path,
                    &m.attrs,
                    "MISPLACED_DIRECTIVE",
                    "inside a function body",
                    diags,
                );
                check_macro_tokens(path, &m.mac.tokens, m.span(), diags);
            }
            _ => {}
        }
    }
}

fn scan_nested_items_and_macros(path: &str, items: &[Item], diags: &mut Vec<ExtractDiagnostic>) {
    for item in items {
        match item {
            Item::Fn(f) => scan_block(path, &f.block, diags),
            Item::Macro(m) => {
                let has_attr_dir = m.attrs.iter().any(|a| {
                    doc_lines(a)
                        .is_some_and(|ls| ls.iter().any(|l| is_lean_bridge_prefix(l.trim())))
                });
                if has_attr_dir {
                    diags.push(make_diag(
                        path,
                        Some(m.span()),
                        "MACRO_GENERATED_ITEM",
                        "macro invocations cannot define `@lean_bridge` declarations",
                        "expand the declarations directly as top-level Rust items",
                    ));
                } else {
                    check_macro_tokens(path, &m.mac.tokens, m.span(), diags);
                }
            }
            Item::Impl(imp) => {
                for ii in &imp.items {
                    match ii {
                        ImplItem::Const(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside an `impl` block",
                            diags,
                        ),
                        ImplItem::Type(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside an `impl` block",
                            diags,
                        ),
                        ImplItem::Fn(x) => {
                            reject_any_directive_in_attrs(
                                path,
                                &x.attrs,
                                "MISPLACED_DIRECTIVE",
                                "inside an `impl` block",
                                diags,
                            );
                            scan_block(path, &x.block, diags);
                        }
                        ImplItem::Macro(x) => {
                            reject_any_directive_in_attrs(
                                path,
                                &x.attrs,
                                "MISPLACED_DIRECTIVE",
                                "inside an `impl` block",
                                diags,
                            );
                            check_macro_tokens(path, &x.mac.tokens, x.span(), diags);
                        }
                        _ => {}
                    }
                }
            }
            Item::Trait(tr) => {
                for ti in &tr.items {
                    match ti {
                        TraitItem::Const(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside a `trait` block",
                            diags,
                        ),
                        TraitItem::Type(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside a `trait` block",
                            diags,
                        ),
                        TraitItem::Fn(x) => {
                            reject_any_directive_in_attrs(
                                path,
                                &x.attrs,
                                "MISPLACED_DIRECTIVE",
                                "inside a `trait` block",
                                diags,
                            );
                            if let Some(block) = &x.default {
                                scan_block(path, block, diags);
                            }
                        }
                        TraitItem::Macro(x) => {
                            reject_any_directive_in_attrs(
                                path,
                                &x.attrs,
                                "MISPLACED_DIRECTIVE",
                                "inside a `trait` block",
                                diags,
                            );
                            check_macro_tokens(path, &x.mac.tokens, x.span(), diags);
                        }
                        _ => {}
                    }
                }
            }
            Item::ForeignMod(fm) => {
                for fi in &fm.items {
                    match fi {
                        syn::ForeignItem::Fn(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside an `extern` block",
                            diags,
                        ),
                        syn::ForeignItem::Static(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside an `extern` block",
                            diags,
                        ),
                        syn::ForeignItem::Type(x) => reject_any_directive_in_attrs(
                            path,
                            &x.attrs,
                            "MISPLACED_DIRECTIVE",
                            "inside an `extern` block",
                            diags,
                        ),
                        syn::ForeignItem::Macro(x) => {
                            reject_any_directive_in_attrs(
                                path,
                                &x.attrs,
                                "MISPLACED_DIRECTIVE",
                                "inside an `extern` block",
                                diags,
                            );
                            check_macro_tokens(path, &x.mac.tokens, x.span(), diags);
                        }
                        _ => {}
                    }
                }
            }
            Item::Mod(m) => {
                if let Some((_, sub_items)) = &m.content {
                    for sub in sub_items {
                        reject_any_directive_in_attrs(
                            path,
                            item_attrs(sub),
                            "MISPLACED_DIRECTIVE",
                            "inside an inline `mod` block",
                            diags,
                        );
                    }
                    scan_nested_items_and_macros(path, sub_items, diags);
                }
            }
            _ => {}
        }
    }
}

fn collect_file_symbols(items: &[Item]) -> FileSymbols {
    let mut type_aliases = HashSet::new();
    let mut shadowed_std = HashSet::new();
    let shadowable = [
        "Result", "Option", "bool", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64",
    ];

    for item in items {
        match item {
            Item::Type(t) => {
                let name = t.ident.to_string();
                type_aliases.insert(name.clone());
                if shadowable.contains(&name.as_str()) {
                    shadowed_std.insert(name);
                }
            }
            Item::Struct(s) => {
                let name = s.ident.to_string();
                if shadowable.contains(&name.as_str()) {
                    shadowed_std.insert(name);
                }
            }
            Item::Enum(e) => {
                let name = e.ident.to_string();
                if shadowable.contains(&name.as_str()) {
                    shadowed_std.insert(name);
                }
            }
            Item::Use(u) => {
                let mut prefix = Vec::new();
                collect_shadowed_use(&u.tree, &mut prefix, &mut shadowed_std);
            }
            _ => {}
        }
    }

    FileSymbols {
        type_aliases,
        shadowed_std,
    }
}

fn std_generic_module(name: &str) -> Option<&'static str> {
    match name {
        "Result" => Some("result"),
        "Option" => Some("option"),
        _ => None,
    }
}

fn collect_shadowed_use(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    shadowed_std: &mut HashSet<String>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            collect_shadowed_use(&p.tree, prefix, shadowed_std);
            prefix.pop();
        }
        UseTree::Name(n) => {
            let name = n.ident.to_string();
            if let Some(module) = std_generic_module(&name) {
                let is_std =
                    prefix.as_slice() == ["std", module] || prefix.as_slice() == ["core", module];
                if !is_std {
                    shadowed_std.insert(name);
                }
            }
        }
        UseTree::Rename(r) => {
            let alias = r.rename.to_string();
            if let Some(module) = std_generic_module(&alias) {
                let is_std = (prefix.as_slice() == ["std", module]
                    || prefix.as_slice() == ["core", module])
                    && r.ident == alias;
                if !is_std {
                    shadowed_std.insert(alias);
                }
            }
        }
        UseTree::Group(g) => {
            for sub in &g.items {
                collect_shadowed_use(sub, prefix, shadowed_std);
            }
        }
        UseTree::Glob(_) => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentRole {
    ModelType,
    TransitionFn,
    StructField,
    EnumVariant,
}

fn validate_ident(
    path: &str,
    ident: &syn::Ident,
    role: IdentRole,
    diags: &mut Vec<ExtractDiagnostic>,
) -> String {
    let raw = ident.to_string();
    if is_raw_ident(&raw) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "INVALID_IDENTIFIER",
            format!("raw identifier '{raw}' is not supported"),
            "rename the identifier to a plain ASCII identifier",
        ));
        return raw;
    }
    if !is_ascii_ident_syntax(&raw) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "INVALID_IDENTIFIER",
            format!("identifier '{raw}' must be a non-empty ASCII identifier"),
            "use only ASCII letters, digits, and `_`",
        ));
        return raw;
    }
    let role_collision = match role {
        IdentRole::ModelType | IdentRole::TransitionFn => is_lean_generated_type_collision(&raw),
        IdentRole::StructField => is_lean_struct_field_collision(&raw),
        IdentRole::EnumVariant => is_lean_enum_variant_collision(&raw),
    };
    if is_rust_keyword(&raw) || is_lean_reserved(&raw) || role_collision {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "RESERVED_IDENTIFIER",
            format!(
                "identifier '{raw}' conflicts with a Rust/Lean reserved keyword or generated member"
            ),
            "choose a non-reserved ASCII identifier",
        ));
    }
    raw
}

fn check_required_derives(
    path: &str,
    attrs: &[Attribute],
    span: Span,
    name: &str,
    diags: &mut Vec<ExtractDiagnostic>,
) {
    let mut has_clone = false;
    let mut has_debug = false;

    for attr in attrs {
        if !attr.path().is_ident("derive") {
            continue;
        }
        let Ok(paths) = attr.parse_args_with(Punctuated::<syn::Path, Token![,]>::parse_terminated)
        else {
            diags.push(make_diag(
                path,
                Some(attr.span()),
                "MISSING_DERIVE",
                format!("malformed `#[derive(...)]` attribute on model '{name}'"),
                "use standard `#[derive(Clone, Debug)]`",
            ));
            return;
        };
        for p in paths {
            if p.segments
                .iter()
                .any(|s| !matches!(s.arguments, PathArguments::None))
            {
                continue;
            }
            let segs: Vec<String> = p.segments.iter().map(|s| s.ident.to_string()).collect();
            let s_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
            match s_refs.as_slice() {
                ["Clone"] | ["std", "clone", "Clone"] | ["core", "clone", "Clone"] => {
                    has_clone = true;
                }
                ["Debug"] | ["std", "fmt", "Debug"] | ["core", "fmt", "Debug"] => {
                    has_debug = true;
                }
                _ => {}
            }
        }
    }

    if !has_clone || !has_debug {
        diags.push(make_diag(
            path,
            Some(span),
            "MISSING_DERIVE",
            format!("model '{name}' must derive both `Clone` and `Debug`"),
            "add `#[derive(Clone, Debug)]`",
        ));
    }
}

fn check_pub_visibility(
    path: &str,
    vis: &Visibility,
    code: &'static str,
    what: &str,
    diags: &mut Vec<ExtractDiagnostic>,
) {
    if !matches!(vis, Visibility::Public(_)) {
        diags.push(make_diag(
            path,
            Some(vis.span()),
            code,
            format!("{what} must have unrestricted `pub` visibility"),
            "change visibility to `pub`",
        ));
    }
}

fn parse_model_struct(
    path: &str,
    st: &ItemStruct,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<ParsedModel> {
    check_no_cfg_attrs(path, &st.attrs, diags);
    check_pub_visibility(
        path,
        &st.vis,
        "NON_PUBLIC_ITEM",
        &format!("model struct '{}'", st.ident),
        diags,
    );
    if !st.generics.params.is_empty() || st.generics.where_clause.is_some() {
        diags.push(make_diag(
            path,
            Some(st.generics.span()),
            "GENERICS_NOT_SUPPORTED",
            format!("generic parameters are not supported on '{}'", st.ident),
            "remove generic and lifetime parameters from MVP models",
        ));
    }
    let name = validate_ident(path, &st.ident, IdentRole::ModelType, diags);
    check_required_derives(path, &st.attrs, st.ident.span(), &name, diags);

    let Fields::Named(named) = &st.fields else {
        diags.push(make_diag(
            path,
            Some(st.fields.span()),
            "UNSUPPORTED_STRUCT_FORM",
            format!("struct '{name}' must use named fields (`struct {name} {{ ... }}`)"),
            "convert unit or tuple structs to named-field structs",
        ));
        return None;
    };
    if named.named.is_empty() {
        diags.push(make_diag(
            path,
            Some(st.fields.span()),
            "EMPTY_STRUCT",
            format!("struct '{name}' must contain at least one public field"),
            "add at least one `pub` field",
        ));
        return None;
    }

    let mut seen_fields = HashSet::new();
    let mut fields = Vec::with_capacity(named.named.len());
    for f in &named.named {
        check_no_cfg_attrs(path, &f.attrs, diags);
        reject_any_directive_in_attrs(
            path,
            &f.attrs,
            "MISPLACED_DIRECTIVE",
            "on a struct field",
            diags,
        );
        check_pub_visibility(path, &f.vis, "NON_PUBLIC_FIELD", "struct field", diags);
        let ident = f.ident.as_ref().expect("named field has ident");
        let fname = validate_ident(path, ident, IdentRole::StructField, diags);
        if !seen_fields.insert(fname.clone()) {
            diags.push(make_diag(
                path,
                Some(ident.span()),
                "DUPLICATE_MEMBER",
                format!("duplicate field '{fname}' in struct '{name}'"),
                "use unique field names",
            ));
        }
        fields.push(ParsedField {
            name: fname,
            ty: f.ty.clone(),
            loc: span_loc(ident.span()),
        });
    }

    Some(ParsedModel {
        name,
        loc: span_loc(st.ident.span()),
        kind: ParsedModelKind::Struct(fields),
    })
}

fn parse_model_enum(
    path: &str,
    en: &ItemEnum,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<ParsedModel> {
    check_no_cfg_attrs(path, &en.attrs, diags);
    check_pub_visibility(
        path,
        &en.vis,
        "NON_PUBLIC_ITEM",
        &format!("model enum '{}'", en.ident),
        diags,
    );
    if !en.generics.params.is_empty() || en.generics.where_clause.is_some() {
        diags.push(make_diag(
            path,
            Some(en.generics.span()),
            "GENERICS_NOT_SUPPORTED",
            format!("generic parameters are not supported on '{}'", en.ident),
            "remove generic and lifetime parameters from MVP models",
        ));
    }
    let name = validate_ident(path, &en.ident, IdentRole::ModelType, diags);
    check_required_derives(path, &en.attrs, en.ident.span(), &name, diags);

    if en.variants.is_empty() {
        diags.push(make_diag(
            path,
            Some(en.ident.span()),
            "EMPTY_ENUM",
            format!("enum '{name}' must contain at least one variant"),
            "add at least one variant",
        ));
        return None;
    }

    let mut seen_variants = HashSet::new();
    let mut variants = Vec::with_capacity(en.variants.len());
    for v in &en.variants {
        check_no_cfg_attrs(path, &v.attrs, diags);
        reject_any_directive_in_attrs(
            path,
            &v.attrs,
            "MISPLACED_DIRECTIVE",
            "on an enum variant",
            diags,
        );
        let vname = validate_ident(path, &v.ident, IdentRole::EnumVariant, diags);
        if !seen_variants.insert(vname.clone()) {
            diags.push(make_diag(
                path,
                Some(v.ident.span()),
                "DUPLICATE_MEMBER",
                format!("duplicate variant '{vname}' in enum '{name}'"),
                "use unique variant names",
            ));
        }
        if let Some((_, disc)) = &v.discriminant {
            diags.push(make_diag(
                path,
                Some(disc.span()),
                "ENUM_DISCRIMINANT",
                format!("explicit discriminant on variant '{name}::{vname}' is not supported"),
                "remove the explicit `= ...` discriminant",
            ));
        }
        let mut seen_fields = HashSet::new();
        let mut parsed_fields = Vec::with_capacity(v.fields.len());
        for (idx, field) in v.fields.iter().enumerate() {
            check_no_cfg_attrs(path, &field.attrs, diags);
            reject_any_directive_in_attrs(
                path,
                &field.attrs,
                "MISPLACED_DIRECTIVE",
                "on an enum variant payload",
                diags,
            );
            let field_name = match &field.ident {
                None => format!("_{idx}"),
                Some(ident) => validate_ident(path, ident, IdentRole::StructField, diags),
            };
            if !seen_fields.insert(field_name.clone()) {
                diags.push(make_diag(
                    path,
                    Some(field.span()),
                    "DUPLICATE_MEMBER",
                    format!("duplicate field '{field_name}' in variant '{name}::{vname}'"),
                    "use unique field names",
                ));
            }
            parsed_fields.push(ParsedField {
                name: field_name,
                ty: field.ty.clone(),
                loc: span_loc(field.span()),
            });
        }
        let (payload, fields) = match &v.fields {
            Fields::Unit => (None, None),
            Fields::Unnamed(_) if parsed_fields.len() == 1 => {
                (parsed_fields.pop().map(|field| field.ty), None)
            }
            _ if parsed_fields.is_empty() => {
                diags.push(make_diag(
                    path,
                    Some(v.fields.span()),
                    "UNSUPPORTED_ENUM_VARIANT",
                    format!("variant '{name}::{vname}' has an empty payload"),
                    "remove the empty payload delimiters to declare a unit variant",
                ));
                (None, None)
            }
            Fields::Unnamed(_) => (None, Some(ParsedVariantFields::Tuple(parsed_fields))),
            Fields::Named(_) => (None, Some(ParsedVariantFields::Named(parsed_fields))),
        };
        variants.push(ParsedVariant {
            name: vname,
            payload,
            fields,
            loc: span_loc(v.ident.span()),
        });
    }

    Some(ParsedModel {
        name,
        loc: span_loc(en.ident.span()),
        kind: ParsedModelKind::Enum(variants),
    })
}

fn parse_transition_fn(
    path: &str,
    func: &ItemFn,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<ParsedTransition> {
    check_no_cfg_attrs(path, &func.attrs, diags);
    check_pub_visibility(
        path,
        &func.vis,
        "NON_PUBLIC_ITEM",
        &format!("transition function '{}'", func.sig.ident),
        diags,
    );
    if func.sig.asyncness.is_some()
        || func.sig.unsafety.is_some()
        || func.sig.abi.is_some()
        || func.sig.variadic.is_some()
    {
        diags.push(make_diag(
            path,
            Some(func.sig.span()),
            "UNSUPPORTED_FN_MODIFIER",
            format!(
                "`async`, `unsafe`, `extern`, and variadic functions are not supported on '{}'",
                func.sig.ident
            ),
            "declare the transition as a safe synchronous `pub fn` (or `pub const fn`)",
        ));
    }
    if !func.sig.generics.params.is_empty() || func.sig.generics.where_clause.is_some() {
        diags.push(make_diag(
            path,
            Some(func.sig.generics.span()),
            "GENERICS_NOT_SUPPORTED",
            format!(
                "generic parameters are not supported on transition '{}'",
                func.sig.ident
            ),
            "use concrete `State`, `Event`, and `Error` types",
        ));
    }
    let name = validate_ident(path, &func.sig.ident, IdentRole::TransitionFn, diags);

    let mut typed_args = Vec::new();
    for input in &func.sig.inputs {
        match input {
            FnArg::Receiver(r) => {
                diags.push(make_diag(
                    path,
                    Some(r.span()),
                    "INVALID_TRANSITION_ARGS",
                    "`self` receiver is not allowed on transition free functions",
                    "declare `pub fn step(s: State, e: Event) -> Result<State, Error>`",
                ));
            }
            FnArg::Typed(pt) => {
                check_no_cfg_attrs(path, &pt.attrs, diags);
                reject_any_directive_in_attrs(
                    path,
                    &pt.attrs,
                    "MISPLACED_DIRECTIVE",
                    "on a function parameter",
                    diags,
                );
                if matches!(&*pt.pat, Pat::Ident(pi) if is_raw_ident(&pi.ident.to_string())) {
                    diags.push(make_diag(
                        path,
                        Some(pt.pat.span()),
                        "INVALID_IDENTIFIER",
                        "raw identifiers are not supported",
                        "use plain ASCII parameter names",
                    ));
                }
                typed_args.push((*pt.ty).clone());
            }
        }
    }

    if typed_args.len() != 2 {
        diags.push(make_diag(
            path,
            Some(func.sig.inputs.span()),
            "INVALID_TRANSITION_ARGS",
            format!(
                "transition '{name}' must take exactly 2 value arguments `(State, Event)`, found {}",
                func.sig.inputs.len()
            ),
            "use signature `pub fn step(s: State, e: Event) -> Result<State, Error>`",
        ));
        return None;
    }

    Some(ParsedTransition {
        name,
        loc: span_loc(func.sig.ident.span()),
        arg1: typed_args.remove(0),
        arg2: typed_args.remove(0),
        ret: func.sig.output.clone(),
    })
}

fn is_result_path_like(tp: &syn::TypePath) -> bool {
    if tp.qself.is_some() {
        return false;
    }
    let segs: Vec<String> = tp
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["Result"] => tp.path.leading_colon.is_none(),
        ["std", "result", "Result"] | ["core", "result", "Result"] => true,
        _ => false,
    }
}

fn resolve_field_or_payload_type(
    path: &str,
    ty: &Type,
    model_indices: &HashMap<String, usize>,
    symbols: &FileSymbols,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<IrTypeRef> {
    let Type::Path(tp) = ty else {
        diags.push(make_diag(
            path,
            Some(ty.span()),
            "UNSUPPORTED_TYPE",
            "expected a supported primitive, `Option<T>`, or registered model",
            "replace references, tuples, slices, or arrays with supported MVP types",
        ));
        return None;
    };

    if is_result_path_like(tp) {
        diags.push(make_diag(
            path,
            Some(ty.span()),
            "NESTED_RESULT",
            "`Result<T, E>` is only supported as the top-level return type of the transition function",
            "move `Result` to the transition return type only",
        ));
        return None;
    }

    let segments = tp
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect::<Vec<_>>();
    let segments = segments.iter().map(String::as_str).collect::<Vec<_>>();
    let collection_or_option = match segments.as_slice() {
        [name @ ("Option" | "Vec" | "String")] if tp.path.leading_colon.is_none() => {
            if symbols.shadowed_std.contains(*name) {
                diags.push(make_diag(
                    path,
                    Some(ty.span()),
                    "SHADOWED_STD_TYPE",
                    format!(
                        "standard type `{name}` is shadowed by a local declaration in this file"
                    ),
                    "qualify the standard type or rename the local declaration",
                ));
                return None;
            }
            Some(*name)
        }
        ["std" | "core", "option", "Option"] => Some("Option"),
        ["std", "vec", "Vec"] => Some("Vec"),
        ["std", "string", "String"] => Some("String"),
        _ => None,
    };
    if let Some(name) = collection_or_option.filter(|_| {
        tp.qself.is_none()
            && tp
                .path
                .segments
                .iter()
                .rev()
                .skip(1)
                .all(|segment| matches!(segment.arguments, PathArguments::None))
    }) {
        let args = &tp
            .path
            .segments
            .last()
            .expect("type name is present")
            .arguments;
        match (name, args) {
            ("String", PathArguments::None) => return Some(IrTypeRef::String(0)),
            ("Vec" | "Option", PathArguments::AngleBracketed(args)) if args.args.len() == 1 => {
                if let Some(GenericArgument::Type(inner)) = args.args.first() {
                    return resolve_field_or_payload_type(
                        path,
                        inner,
                        model_indices,
                        symbols,
                        diags,
                    )
                    .map(|inner| {
                        let element = Box::new(inner);
                        if name == "Vec" {
                            IrTypeRef::Vec {
                                max_len: 0,
                                element,
                            }
                        } else {
                            IrTypeRef::Option(element)
                        }
                    });
                }
            }
            _ => {}
        }
        diags.push(make_diag(
            path,
            Some(ty.span()),
            "UNSUPPORTED_TYPE",
            format!("invalid `{name}` generic arguments"),
            "write `String`, `Vec<T>`, or `Option<T>` with a supported element type",
        ));
        return None;
    }

    if tp.qself.is_some()
        || tp.path.leading_colon.is_some()
        || tp.path.segments.len() != 1
        || !matches!(tp.path.segments[0].arguments, PathArguments::None)
    {
        diags.push(make_diag(
            path,
            Some(ty.span()),
            "UNSUPPORTED_TYPE",
            "qualified paths, generics, and type arguments are not supported in MVP models",
            "refer to registered model types by their unqualified identifier",
        ));
        return None;
    }

    let ident = &tp.path.segments[0].ident;
    let name = ident.to_string();
    if is_raw_ident(&name) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "INVALID_IDENTIFIER",
            format!("raw identifier '{name}' is not supported"),
            "use plain ASCII identifiers",
        ));
        return None;
    }

    if symbols.shadowed_std.contains(&name) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "SHADOWED_STD_TYPE",
            format!("standard type `{name}` is shadowed by a local declaration in this file"),
            "remove the shadowing local type declaration",
        ));
        return None;
    }

    if let Some(prim) = parse_primitive(&name) {
        return Some(IrTypeRef::Primitive(prim));
    }

    if model_indices.contains_key(&name) {
        return Some(IrTypeRef::Model(name));
    }

    if symbols.type_aliases.contains(&name) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "TYPE_ALIAS_UNSUPPORTED",
            format!("type alias `{name}` is not supported in MVP"),
            "inline the underlying type or declare an annotated `struct`/`enum` model",
        ));
        return None;
    }

    if is_known_unsupported_std_type(&name) {
        diags.push(make_diag(
            path,
            Some(ident.span()),
            "UNSUPPORTED_TYPE",
            format!("type `{name}` is not supported in MVP"),
            "use `bool`, a supported integer, `Option<T>`, or a registered `@lean_bridge model`",
        ));
        return None;
    }

    diags.push(make_diag(
        path,
        Some(ident.span()),
        "UNREGISTERED_TYPE",
        format!("type `{name}` is not registered with `/// @lean_bridge model`"),
        "annotate the referenced type with `/// @lean_bridge model` in the same file",
    ));
    None
}

fn parse_primitive(name: &str) -> Option<IrPrimitive> {
    match name {
        "bool" => Some(IrPrimitive::Bool),
        "u8" => Some(IrPrimitive::U8),
        "i8" => Some(IrPrimitive::I8),
        "u16" => Some(IrPrimitive::U16),
        "i16" => Some(IrPrimitive::I16),
        "u32" => Some(IrPrimitive::U32),
        "i32" => Some(IrPrimitive::I32),
        "u64" => Some(IrPrimitive::U64),
        "i64" => Some(IrPrimitive::I64),
        _ => None,
    }
}

fn is_known_unsupported_std_type(name: &str) -> bool {
    matches!(
        name,
        "usize"
            | "isize"
            | "i128"
            | "u128"
            | "f32"
            | "f64"
            | "char"
            | "str"
            | "String"
            | "Vec"
            | "Box"
            | "Rc"
            | "Arc"
            | "BTreeMap"
            | "HashMap"
            | "BTreeSet"
            | "HashSet"
    )
}

fn validate_transition_signature(
    path: &str,
    trans: &ParsedTransition,
    ir_types: &[IrTypeDef],
    model_indices: &HashMap<String, usize>,
    symbols: &FileSymbols,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<IrTransition> {
    let arg1_ref = resolve_field_or_payload_type(path, &trans.arg1, model_indices, symbols, diags);
    let arg2_ref = resolve_field_or_payload_type(path, &trans.arg2, model_indices, symbols, diags);

    let state_name = match arg1_ref {
        Some(IrTypeRef::Model(name)) => Some(name),
        Some(IrTypeRef::Primitive(p)) => {
            diags.push(make_diag(
                path,
                Some(trans.arg1.span()),
                "INVALID_ROLE_TYPE",
                format!(
                    "first transition argument (`State`) must be a registered model, not primitive `{}`",
                    p.rust_name()
                ),
                "pass a `@lean_bridge model` struct or enum as the first parameter",
            ));
            None
        }
        Some(IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)) => {
            diags.push(make_diag(
                path,
                Some(trans.arg1.span()),
                "INVALID_ROLE_TYPE",
                "transition role cannot use a collection or `Option` directly",
                "pass a registered model as the first parameter",
            ));
            None
        }
        None => None,
    };

    let event_name = match arg2_ref {
        Some(IrTypeRef::Model(name)) => {
            let idx = model_indices[&name];
            if !matches!(&ir_types[idx].kind, IrTypeKind::Enum { .. }) {
                diags.push(make_diag(
                    path,
                    Some(trans.arg2.span()),
                    "INVALID_EVENT_TYPE",
                    format!("second transition argument (`Event` type '{name}') must be an enum"),
                    "define `Event` as an enum",
                ));
                None
            } else {
                Some(name)
            }
        }
        Some(IrTypeRef::Primitive(p)) => {
            diags.push(make_diag(
                path,
                Some(trans.arg2.span()),
                "INVALID_EVENT_TYPE",
                format!(
                    "second transition argument (`Event`) must be an enum model, not `{}`",
                    p.rust_name()
                ),
                "pass an `@lean_bridge model` enum as the second parameter",
            ));
            None
        }
        Some(IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)) => {
            diags.push(make_diag(
                path,
                Some(trans.arg2.span()),
                "INVALID_EVENT_TYPE",
                "transition role cannot use a collection or `Option` directly",
                "pass a registered enum model as the second parameter",
            ));
            None
        }
        None => None,
    };

    let (ok_ty, err_ty) = parse_standard_result_return(path, &trans.ret, symbols, diags)?;
    let ok_ref = resolve_field_or_payload_type(path, &ok_ty, model_indices, symbols, diags);
    let err_ref = resolve_field_or_payload_type(path, &err_ty, model_indices, symbols, diags);

    if let (Some(ref st_name), Some(ref ok_r)) = (&state_name, &ok_ref) {
        let ok_matches = matches!(ok_r, IrTypeRef::Model(n) if n == st_name);
        if !ok_matches {
            diags.push(make_diag(
                path,
                Some(ok_ty.span()),
                "OK_TYPE_MISMATCH",
                format!(
                    "Result Ok type must match the first parameter type '{st_name}' (required by `Step := State -> Event -> Except Error State`)"
                ),
                format!("return `Result<{st_name}, Error>`"),
            ));
        }
    }

    let error_name = match err_ref {
        Some(IrTypeRef::Model(name)) => Some(name),
        Some(IrTypeRef::Primitive(p)) => {
            diags.push(make_diag(
                path,
                Some(err_ty.span()),
                "INVALID_ROLE_TYPE",
                format!(
                    "Result Err type must be a registered model, not primitive `{}`",
                    p.rust_name()
                ),
                "use a `@lean_bridge model` enum or struct for the error type",
            ));
            None
        }
        Some(IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)) => {
            diags.push(make_diag(
                path,
                Some(err_ty.span()),
                "INVALID_ROLE_TYPE",
                "transition role cannot use a collection or `Option` directly",
                "use a registered model for the error type",
            ));
            None
        }
        None => None,
    };

    match (state_name, event_name, error_name) {
        (Some(state_type), Some(event_type), Some(error_type)) if diags.is_empty() => {
            Some(IrTransition {
                name: trans.name.clone(),
                state_type,
                event_type,
                error_type,
            })
        }
        _ => None,
    }
}

fn parse_standard_result_return(
    path: &str,
    ret: &ReturnType,
    symbols: &FileSymbols,
    diags: &mut Vec<ExtractDiagnostic>,
) -> Option<(Type, Type)> {
    let ReturnType::Type(_, ty) = ret else {
        diags.push(make_diag(
            path,
            Some(ret.span()),
            "INVALID_RETURN_TYPE",
            "transition function must return `Result<State, Error>`",
            "add return type `-> Result<State, Error>`",
        ));
        return None;
    };

    let Type::Path(tp) = &**ty else {
        diags.push(make_diag(
            path,
            Some(ty.span()),
            "INVALID_RETURN_TYPE",
            "transition return type must be standard `Result<State, Error>`",
            "return `Result<State, Error>`",
        ));
        return None;
    };

    if tp.qself.is_some() {
        diags.push(make_diag(
            path,
            Some(tp.span()),
            "INVALID_RETURN_TYPE",
            "qualified self return type is not supported",
            "return `Result<State, Error>`",
        ));
        return None;
    }

    let seg_names: Vec<String> = tp
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let seg_refs: Vec<&str> = seg_names.iter().map(String::as_str).collect();
    let is_unqualified_result = seg_refs == ["Result"] && tp.path.leading_colon.is_none();
    let is_std_or_core_result =
        seg_refs == ["std", "result", "Result"] || seg_refs == ["core", "result", "Result"];

    if is_unqualified_result && symbols.shadowed_std.contains("Result") {
        diags.push(make_diag(
            path,
            Some(tp.span()),
            "SHADOWED_STD_TYPE",
            "custom `Result` type/alias shadows standard `std::result::Result`",
            "remove custom `Result` shadowing or qualify `std::result::Result<State, Error>`",
        ));
        return None;
    }

    if !is_unqualified_result && !is_std_or_core_result {
        diags.push(make_diag(
            path,
            Some(tp.span()),
            "INVALID_RETURN_TYPE",
            "transition return type must be standard `Result`, `std::result::Result`, or `core::result::Result`",
            "return `Result<State, Error>`",
        ));
        return None;
    }

    let segs: Vec<_> = tp.path.segments.iter().collect();
    if segs[..segs.len() - 1]
        .iter()
        .any(|s| !matches!(s.arguments, PathArguments::None))
    {
        diags.push(make_diag(
            path,
            Some(tp.span()),
            "INVALID_RETURN_TYPE",
            "intermediate module path segments in `Result` must not carry type arguments",
            "return `Result<State, Error>`",
        ));
        return None;
    }

    let last = segs.last().expect("Result path has at least one segment");
    let PathArguments::AngleBracketed(args) = &last.arguments else {
        diags.push(make_diag(
            path,
            Some(last.span()),
            "INVALID_RETURN_TYPE",
            "`Result` must carry two generic type arguments `<State, Error>`",
            "return `Result<State, Error>`",
        ));
        return None;
    };

    if args.args.len() != 2 {
        diags.push(make_diag(
            path,
            Some(args.span()),
            "INVALID_RETURN_TYPE",
            format!(
                "standard `Result<T, E>` requires 2 type arguments, found {}",
                args.args.len()
            ),
            "return `Result<State, Error>`",
        ));
        return None;
    }

    match (&args.args[0], &args.args[1]) {
        (GenericArgument::Type(ok_ty), GenericArgument::Type(err_ty)) => {
            Some((ok_ty.clone(), err_ty.clone()))
        }
        _ => {
            diags.push(make_diag(
                path,
                Some(args.span()),
                "INVALID_RETURN_TYPE",
                "`Result` generic arguments must both be types",
                "return `Result<State, Error>`",
            ));
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitColor {
    Unvisited,
    Visiting,
    Visited,
}

fn detect_cycles(
    path: &str,
    ir_types: &[IrTypeDef],
    spans: &ExtractionSpans,
    diags: &mut Vec<ExtractDiagnostic>,
) {
    let mut adj: HashMap<&str, Vec<&str>> = HashMap::new();
    for t in ir_types {
        let deps = t.type_refs().filter_map(IrTypeRef::model_name).collect();
        adj.insert(t.name.as_str(), deps);
    }

    let mut color: HashMap<&str, VisitColor> = ir_types
        .iter()
        .map(|t| (t.name.as_str(), VisitColor::Unvisited))
        .collect();
    let mut stack: Vec<&str> = Vec::new();

    for t in ir_types {
        if color[t.name.as_str()] == VisitColor::Unvisited {
            if let Some(cycle) = dfs_cycle(t.name.as_str(), &adj, &mut color, &mut stack) {
                let loc = spans.types.get(&t.name).copied();
                diags.push(ExtractDiagnostic {
                    path: path.to_owned(),
                    location: loc,
                    code: "RECURSIVE_TYPE",
                    reason: format!("recursive model cycle detected: {}", cycle.join(" -> ")),
                    hint: "break direct or mutual recursion between `@lean_bridge model` types"
                        .to_owned(),
                });
                return;
            }
        }
    }
}

fn dfs_cycle<'a>(
    node: &'a str,
    adj: &HashMap<&'a str, Vec<&'a str>>,
    color: &mut HashMap<&'a str, VisitColor>,
    stack: &mut Vec<&'a str>,
) -> Option<Vec<&'a str>> {
    color.insert(node, VisitColor::Visiting);
    stack.push(node);

    if let Some(neighbors) = adj.get(node) {
        for &next in neighbors {
            match color.get(next).copied() {
                Some(VisitColor::Visiting) => {
                    let start = stack.iter().position(|&n| n == next).unwrap_or(0);
                    let mut cycle = stack[start..].to_vec();
                    cycle.push(next);
                    return Some(cycle);
                }
                Some(VisitColor::Unvisited) => {
                    if let Some(cycle) = dfs_cycle(next, adj, color, stack) {
                        return Some(cycle);
                    }
                }
                Some(VisitColor::Visited) | None => {}
            }
        }
    }

    stack.pop();
    color.insert(node, VisitColor::Visited);
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cargo_meta::resolve_cargo_lib;
    use crate::config::{Config, LoadedConfig, RangeSpec, ResolvedPaths};
    use crate::ir::{IrPrimitive, IrTypeKind, IrTypeRef, IR_SCHEMA_VERSION};
    use lean_bridge_runtime::test_support::TestTempDir;
    use std::fs;

    fn counter_ctx() -> ExtractContext {
        ExtractContext {
            target_id: "Counter".to_owned(),
            crate_name: "counter_poc".to_owned(),
            module: "counter".to_owned(),
            source_rel_path: "src/counter.rs".to_owned(),
        }
    }

    fn make_loaded_with_ranges(ranges_toml: &str, transition: &str) -> LoadedConfig {
        let toml = format!(
            r#"
schema_version = 1
[project]
rust_manifest = "Cargo.toml"
lean_dir = "spec"
generated_tests_path = "tests/lean_bridge_generated.rs"
[target]
id = "Counter"
source = "src/counter.rs"
module = "counter"
transition = "{transition}"
cases_file = "cases.jsonl"
{ranges_toml}
"#
        );
        let config = Config::parse_str(&toml, Path::new("lean-bridge.toml")).unwrap();
        LoadedConfig {
            config_path: PathBuf::from("lean-bridge.toml"),
            base_dir: PathBuf::from("."),
            resolved: ResolvedPaths {
                rust_manifest: PathBuf::from("Cargo.toml"),
                lean_dir: PathBuf::from("spec"),
                generated_tests_path: PathBuf::from("tests/lean_bridge_generated.rs"),
                target_source: PathBuf::from("src/counter.rs"),
                cases_file: PathBuf::from("cases.jsonl"),
            },
            config,
        }
    }

    const COUNTER_SRC: &str = r#"
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Inc,
    Dec,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Full,
    Empty,
}

/// @lean_bridge transition
pub fn step(s: State, e: Event) -> Result<State, Error> {
    match e {
        Event::Inc if s.count < 3 => Ok(State { count: s.count + 1 }),
        Event::Dec if s.count > 0 => Ok(State { count: s.count - 1 }),
        Event::Inc => Err(Error::Full),
        Event::Dec => Err(Error::Empty),
    }
}
"#;

    #[test]
    fn extracts_counter_from_str_and_real_example_file() {
        let extracted = extract_from_str(COUNTER_SRC, &counter_ctx()).unwrap();
        assert_eq!(extracted.ir.ir_version, IR_SCHEMA_VERSION);
        assert_eq!(extracted.ir.module_path, "counter_poc::counter");
        assert_eq!(extracted.ir.types.len(), 3);
        assert_eq!(extracted.ir.types[0].name, "State");
        assert!(matches!(
            &extracted.ir.types[0].kind,
            IrTypeKind::Struct { fields }
                if fields.len() == 1 && fields[0].name == "count" && fields[0].ty == IrTypeRef::Primitive(IrPrimitive::U8)
        ));
        assert_eq!(extracted.ir.transition.name, "step");
        assert_eq!(extracted.ir.transition.state_type, "State");
        assert_eq!(extracted.ir.transition.event_type, "Event");
        assert_eq!(extracted.ir.transition.error_type, "Error");
        assert!(extracted.spans.types.contains_key("State"));
        assert!(extracted.spans.transition.is_some());

        let manifest =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/counter-poc/Cargo.toml");
        let cargo = resolve_cargo_lib(&manifest).unwrap();
        let file_ext = extract_from_file(
            &cargo.lib_src_path,
            &ExtractContext {
                target_id: "Counter".to_owned(),
                crate_name: cargo.lib_name,
                module: "counter_poc".to_owned(),
                source_rel_path: "src/lib.rs".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(file_ext.ir.types.len(), 3);

        let tmp = TestTempDir::new("p1-2-ext-missing");
        let missing = extract_from_file(&tmp.path().join("nope.rs"), &counter_ctx()).unwrap_err();
        assert_eq!(missing.exit_code(), ExitCode::ConfigOrSyntaxError);
        assert_eq!(missing.diagnostics[0].code, "FILE_READ_ERROR");
        assert!(missing.to_string().contains("FILE_READ_ERROR"));
        assert!(!missing
            .to_string()
            .contains(&tmp.path().display().to_string()));

        let mut bad_ctx = counter_ctx();
        bad_ctx.target_id = "1Bad".to_owned();
        let bad_ctx_err = extract_from_str(COUNTER_SRC, &bad_ctx).unwrap_err();
        assert_eq!(bad_ctx_err.diagnostics[0].code, "INVALID_CONTEXT");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside_dir = TestTempDir::new("p1-2-ext-outside");
            let outside_file = outside_dir.path().join("secret.rs");
            fs::write(&outside_file, COUNTER_SRC).unwrap();

            let ws_dir = TestTempDir::new("p1-2-ext-symlink-ws");
            fs::create_dir_all(ws_dir.path().join("src")).unwrap();
            let link_file = ws_dir.path().join("src/counter.rs");
            symlink(&outside_file, &link_file).unwrap();

            let err = extract_from_file(&link_file, &counter_ctx()).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            assert_eq!(err.diagnostics[0].code, "SYMLINK_OUTSIDE_ROOT");
        }
    }

    #[test]
    fn digest_invariant_under_formatting_comments_body_and_path_style_and_sensitive_to_structure() {
        let base = extract_from_str(COUNTER_SRC, &counter_ctx()).unwrap();

        let reformatted = r#"
//! Plain module documentation is allowed.
#[cfg(test)]
mod tests {
    #[test]
    fn helper() {}
}

/**
 * Extra prose line
 * @lean_bridge model
 */
#[derive(Copy, ::core::clone::Clone)]
#[derive(std::fmt::Debug, PartialEq)]
pub struct State {
    pub count: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event { Inc, Dec }

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error { Full, Empty }

/// @lean_bridge transition
pub fn step(_state: State, _ev: Event) -> ::core::result::Result<State, Error> {
    // Mutated function body must not alter IR digest (SPEC §9 A05)
    Err(Error::Full)
}
"#;
        let win_ctx = ExtractContext {
            source_rel_path: r".\src\counter.rs".to_owned(),
            ..counter_ctx()
        };
        let other = extract_from_str(reformatted, &win_ctx).unwrap();
        assert_eq!(base.ir_digest, other.ir_digest);
        assert_eq!(base.ir, other.ir);

        let changed_field = COUNTER_SRC.replace("pub count: u8", "pub value: u8");
        let d_field = extract_from_str(&changed_field, &counter_ctx()).unwrap();
        assert_ne!(base.ir_digest, d_field.ir_digest);

        let changed_ty = COUNTER_SRC.replace("pub count: u8", "pub count: u16");
        let d_ty = extract_from_str(&changed_ty, &counter_ctx()).unwrap();
        assert_ne!(base.ir_digest, d_ty.ir_digest);

        let reordered_variants = COUNTER_SRC.replace("Inc,\n    Dec,", "Dec,\n    Inc,");
        let d_var = extract_from_str(&reordered_variants, &counter_ctx()).unwrap();
        assert_ne!(base.ir_digest, d_var.ir_digest);
    }

    #[test]
    fn collection_length_paths_are_required_and_fit_the_wire_frame() {
        let source = COUNTER_SRC.replace("pub count: u8", "pub count: Vec<Option<String>>");
        let limits = BTreeMap::from([
            ("State.count".to_owned(), 2),
            ("State.count.item.some".to_owned(), 4),
        ]);
        let extracted = extract_from_str_with_lengths(&source, &counter_ctx(), &limits).unwrap();
        let payload = serde_json::to_value(&extracted.ir.types[0]).unwrap();
        assert_eq!(payload["fields"][0]["ty"]["name"]["max_len"], 2);
        assert_eq!(
            payload["fields"][0]["ty"]["name"]["element"]["name"]["name"],
            4
        );
        let mut wrong = limits.clone();
        wrong.remove("State.count.item.some");
        wrong.insert("State.count.items.some".to_owned(), 4);
        let err = extract_from_str_with_lengths(&source, &counter_ctx(), &wrong).unwrap_err();
        assert!(err
            .diagnostics
            .iter()
            .any(|d| d.code == "MISSING_COLLECTION_LENGTH"));
        assert!(err
            .diagnostics
            .iter()
            .any(|d| d.code == "UNUSED_COLLECTION_LENGTH"));

        let mut too_large = limits;
        too_large.insert("State.count.item.some".to_owned(), 50_000);
        let err = extract_from_str_with_lengths(&source, &counter_ctx(), &too_large).unwrap_err();
        assert_eq!(err.diagnostics[0].code, "COLLECTION_FRAME_LIMIT");
    }

    #[test]
    fn extracts_positional_and_named_payload_events() {
        let source = COUNTER_SRC.replace(
            "    Inc,",
            "    Inc(bool, u8),\n    Set { enabled: bool, limit: u8 },",
        );
        let output =
            extract_from_str(&source, &counter_ctx()).expect("payload events are supported");
        let event = output
            .ir
            .types
            .iter()
            .find(|ty| ty.name == "Event")
            .unwrap();
        let IrTypeKind::Enum { variants } = &event.kind else {
            panic!("expected Event enum");
        };
        assert_eq!(variants.len(), 3);
        assert!(!output.ir.mapping_rules.event_unit_only);
        let rendered = serde_json::to_value(variants).unwrap();
        assert_eq!(rendered[0]["fields"]["kind"], "tuple");
        assert_eq!(rendered[0]["fields"]["fields"][0]["name"], "_0");
        assert_eq!(rendered[1]["fields"]["kind"], "named");
        assert_eq!(rendered[1]["fields"]["fields"][1]["name"], "limit");
    }

    #[test]
    fn supports_forward_refs_diamond_dag_unused_model_const_fn_and_single_payload_enum() {
        let src = r#"
#[doc(hidden)]
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub left: Sub,
    pub right: Sub,
    pub flag: bool,
    pub big: u64,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Sub {
    pub val: u32,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum UnusedExtra {
    Tag(u16),
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Go,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Code(u8),
}

/// @lean_bridge transition
pub const fn step(s: State, _e: Event) -> std::result::Result<State, Error> {
    Ok(s)
}
"#;
        let ext = extract_from_str(src, &counter_ctx()).unwrap();
        assert_eq!(ext.ir.types.len(), 5);
        assert_eq!(ext.ir.types[0].name, "State");
        assert_eq!(ext.ir.types[1].name, "Sub");
        assert_eq!(ext.ir.types[2].name, "UnusedExtra");
    }

    #[test]
    fn diagnoses_all_mvp_directive_visibility_syntax_and_cycle_violations() {
        let assert_code_loc = |src: &str, expected_code: &str, expect_loc: bool| {
            let err = extract_from_str(src, &counter_ctx())
                .expect_err(&format!("expected {expected_code} for:\n{src}"));
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            let matching: Vec<_> = err
                .diagnostics
                .iter()
                .filter(|d| d.code == expected_code)
                .collect();
            assert!(
                !matching.is_empty(),
                "expected code {expected_code}, got {:?}",
                err.diagnostics
            );
            if expect_loc {
                assert!(
                    matching.iter().all(|d| d.location.is_some()),
                    "expected location for {expected_code}, got {matching:?}"
                );
            }
        };
        let assert_code =
            |src: &str, expected_code: &str| assert_code_loc(src, expected_code, true);

        assert_code("fn broken( {", "SYNTAX_ERROR");
        assert_code(
            &COUNTER_SRC.replace("@lean_bridge model", "@lean_bridge unknown"),
            "UNKNOWN_DIRECTIVE",
        );
        assert_code(
            &format!("/// @lean_bridge model\n{COUNTER_SRC}"),
            "DUPLICATE_DIRECTIVE",
        );
        assert_code(
            &format!("//! @lean_bridge model\n{COUNTER_SRC}"),
            "INNER_DIRECTIVE",
        );
        assert_code(
            &format!("#![cfg(unix)]\n{COUNTER_SRC}"),
            "CFG_NOT_SUPPORTED",
        );
        assert_code(
            &format!(
                "impl State {{ /// @lean_bridge transition\n pub fn m(self) {{}} }}\n{COUNTER_SRC}"
            ),
            "MISPLACED_DIRECTIVE",
        );
        assert_code(
            &format!("mod inner {{ /// @lean_bridge model\n pub struct M {{ pub x: u8 }} }}\n{COUNTER_SRC}"),
            "MISPLACED_DIRECTIVE",
        );
        assert_code(
            &format!("macro_rules! mk {{ () => {{}} }}\nmk! {{ /// @lean_bridge model\n pub struct X {{ pub a: u8 }} }}\n{COUNTER_SRC}"),
            "MACRO_GENERATED_ITEM",
        );
        assert_code(
            &format!(
                "macro_rules! mk {{ () => {{}} }}\nimpl State {{ mk! {{ @lean_bridge model }} }}\n{COUNTER_SRC}"
            ),
            "MACRO_GENERATED_ITEM",
        );
        assert_code(
            &format!("trait Tr {{ mk! {{ @lean_bridge model }} }}\n{COUNTER_SRC}"),
            "MACRO_GENERATED_ITEM",
        );
        assert_code(
            &format!("pub fn helper() {{ /// @lean_bridge model\n pub struct Inner {{ pub x: u8 }} }}\n{COUNTER_SRC}"),
            "MISPLACED_DIRECTIVE",
        );
        assert_code(
            &COUNTER_SRC.replace("Full,", "Full(/// @lean_bridge model\n    u8),"),
            "MISPLACED_DIRECTIVE",
        );
        assert_code_loc("pub fn f() {}", "NO_MODELS", false);
        assert_code_loc(
            "/// @lean_bridge model\n#[derive(Clone, Debug)]\npub struct State { pub count: u8 }",
            "NO_TRANSITION",
            false,
        );
        assert_code(
            &format!("{COUNTER_SRC}\n/// @lean_bridge transition\npub fn step2(s: State, e: Event) -> Result<State, Error> {{ Ok(s) }}"),
            "MULTIPLE_TRANSITIONS",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "struct State"),
            "NON_PUBLIC_ITEM",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "count: u8"),
            "NON_PUBLIC_FIELD",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "#[cfg(test)]\n    pub count: u8"),
            "CFG_NOT_SUPPORTED",
        );
        assert_code(
            &COUNTER_SRC.replace("pub fn step", "pub async fn step"),
            "UNSUPPORTED_FN_MODIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub fn step", "pub unsafe fn step"),
            "UNSUPPORTED_FN_MODIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("s: State, e: Event", "s: State"),
            "INVALID_TRANSITION_ARGS",
        );
        assert_code(
            &COUNTER_SRC.replace("s: State, e: Event", "self, s: State, e: Event"),
            "INVALID_TRANSITION_ARGS",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State {", "pub struct State<T> {"),
            "GENERICS_NOT_SUPPORTED",
        );
        assert_code(
            &COUNTER_SRC.replace(
                "#[derive(Clone, Debug)]\npub struct State",
                "#[derive(Debug)]\npub struct State",
            ),
            "MISSING_DERIVE",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "pub struct Step"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "pub struct Type"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "pub struct validResult"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &format!(
                "/// @lean_bridge model\n#[derive(Clone, Debug)]\n#[allow(non_camel_case_types)]\npub struct step {{ pub v: u8 }}\n{COUNTER_SRC}"
            ),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "pub struct Repr"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub struct State", "pub struct init_ok"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub mk: u8"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(&COUNTER_SRC.replace("Inc,", "rec,"), "RESERVED_IDENTIFIER");
        assert_code(
            &COUNTER_SRC.replace("Inc,", "ofNat,"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub fn step(", "pub fn Bool("),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub fn step(", "pub fn inv("),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub meta: u8"),
            "RESERVED_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub r#type: u8"),
            "INVALID_IDENTIFIER",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub count: u8,\n    pub count: u8"),
            "DUPLICATE_MEMBER",
        );
        assert_code(
            &COUNTER_SRC.replace(
                "pub struct State {\n    pub count: u8,\n}",
                "pub struct State;",
            ),
            "UNSUPPORTED_STRUCT_FORM",
        );
        assert_code(
            &COUNTER_SRC.replace(
                "pub struct State {\n    pub count: u8,\n}",
                "pub struct State {}",
            ),
            "EMPTY_STRUCT",
        );
        assert_code(&COUNTER_SRC.replace("Inc,\n    Dec,", ""), "EMPTY_ENUM");
        assert_code(
            &COUNTER_SRC.replace("Inc,", "Inc = 1,"),
            "ENUM_DISCRIMINANT",
        );
        assert_code(
            &COUNTER_SRC.replace("Full,", "Full(),"),
            "UNSUPPORTED_ENUM_VARIANT",
        );
        assert_code(
            &COUNTER_SRC.replace("e: Event", "e: State"),
            "INVALID_EVENT_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("s: State", "s: u8"),
            "INVALID_ROLE_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("Result<State, Error>", "Result<Error, Error>"),
            "OK_TYPE_MISMATCH",
        );
        assert_code(
            &COUNTER_SRC.replace("Result<State, Error>", "::Result<State, Error>"),
            "INVALID_RETURN_TYPE",
        );
        assert_code(
            &format!("pub type Result<T, E> = std::result::Result<T, E>;\n{COUNTER_SRC}"),
            "SHADOWED_STD_TYPE",
        );
        assert_code(
            &format!("use custom::Result;\n{COUNTER_SRC}"),
            "SHADOWED_STD_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub count: Result<u8, u8>"),
            "NESTED_RESULT",
        );
        assert_code(
            &format!(
                "type Count = u8;\n{}",
                COUNTER_SRC.replace("pub count: u8", "pub count: Count")
            ),
            "TYPE_ALIAS_UNSUPPORTED",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub count: usize"),
            "UNSUPPORTED_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub count: &u8"),
            "UNSUPPORTED_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub count: MissingType"),
            "UNREGISTERED_TYPE",
        );
        assert_code(
            &COUNTER_SRC.replace("pub count: u8", "pub next: State"),
            "RECURSIVE_TYPE",
        );
        assert_code(
            &format!(
                "/// @lean_bridge model\n#[derive(Clone, Debug)]\npub struct B {{ pub a: State }}\n{}",
                COUNTER_SRC.replace("pub count: u8", "pub b: B")
            ),
            "RECURSIVE_TYPE",
        );
    }

    #[test]
    fn rejects_ambiguous_signatures_and_model_declarations() {
        let cases = [
            ("pub count: u8", "pub débit: u8", "INVALID_IDENTIFIER"),
            (
                "s: State, e: Event",
                "r#s: State, e: Event",
                "INVALID_IDENTIFIER",
            ),
            (
                "pub fn step",
                "pub extern \"C\" fn step",
                "UNSUPPORTED_FN_MODIFIER",
            ),
            ("pub fn step", "pub fn step<T>", "GENERICS_NOT_SUPPORTED"),
            (
                "Result<State, Error> {",
                "Result<State, Error> where State: Clone {",
                "GENERICS_NOT_SUPPORTED",
            ),
            (
                "pub enum Event",
                "pub enum Event<T>",
                "GENERICS_NOT_SUPPORTED",
            ),
            (
                "pub enum Event {",
                "pub enum Event where State: Clone {",
                "GENERICS_NOT_SUPPORTED",
            ),
            (
                "pub struct State {",
                "pub struct State where Event: Clone {",
                "GENERICS_NOT_SUPPORTED",
            ),
            ("    Dec,", "    Inc,", "DUPLICATE_MEMBER"),
            (
                "    Dec,",
                "    Dec { amount: u8, amount: u8 },",
                "DUPLICATE_MEMBER",
            ),
            (
                "derive(Clone, Debug)",
                "derive(Clone = \"wrong\", Debug)",
                "MISSING_DERIVE",
            ),
            (
                "derive(Clone, Debug)",
                "derive(Clone, Debug<u8>)",
                "MISSING_DERIVE",
            ),
            (
                "pub count: u8",
                "pub count: <State as Traits>::Item",
                "UNSUPPORTED_TYPE",
            ),
            ("pub count: u8", "pub count: ::External", "UNSUPPORTED_TYPE"),
            (
                "pub count: u8",
                "pub count: external::External",
                "UNSUPPORTED_TYPE",
            ),
            (
                "pub count: u8",
                "pub count: External<u8>",
                "UNSUPPORTED_TYPE",
            ),
            (
                "pub count: u8",
                "pub count: r#External",
                "INVALID_IDENTIFIER",
            ),
            (
                "pub count: u8",
                "pub count: Vec<u8, u8>",
                "UNSUPPORTED_TYPE",
            ),
            ("pub count: u8", "pub count: Vec<3>", "UNSUPPORTED_TYPE"),
        ];
        for (original, replacement, expected) in cases {
            assert!(COUNTER_SRC.contains(original), "{original}");
            let input = COUNTER_SRC.replacen(original, replacement, 1);
            let err = extract_from_str(&input, &counter_ctx()).unwrap_err();
            assert!(
                err.diagnostics.iter().any(|diag| diag.code == expected),
                "{replacement}: {err}"
            );
        }
        for return_type in [
            "",
            "-> (State, Error)",
            "-> <State as Trait>::Output",
            "-> Result",
            "-> Result<State>",
            "-> std::<u8>::result::Result<State, Error>",
        ] {
            let source = COUNTER_SRC.replace("-> Result<State, Error>", return_type);
            let err = extract_from_str(&source, &counter_ctx()).unwrap_err();
            assert!(
                err.diagnostics
                    .iter()
                    .any(|diag| diag.code == "INVALID_RETURN_TYPE"),
                "{return_type}: {err}"
            );
        }
    }

    #[test]
    fn resolves_standard_result_imports_and_rejects_shadowed_option() {
        for import in [
            "use std::result::Result;",
            "use core::result::Result;",
            "use std::result::Result as Result;",
            "use core::result::Result as Result;",
            "use std::fmt::Debug as TraceDebug;",
        ] {
            let input = format!("{import}\n{COUNTER_SRC}");
            assert!(extract_from_str(&input, &counter_ctx()).is_ok(), "{import}");
        }
        for import in [
            "use local::Option;",
            "use local::Alias as Option;",
            "use std::option::Alias as Option;",
        ] {
            let source = COUNTER_SRC.replace("pub count: u8", "pub count: Option<u8>");
            let input = format!("{import}\n{source}");
            let err = extract_from_str(&input, &counter_ctx()).unwrap_err();
            assert!(
                err.diagnostics
                    .iter()
                    .any(|diag| diag.code == "SHADOWED_STD_TYPE"),
                "{import}: {err}"
            );
        }
    }

    #[test]
    fn applies_collection_bounds_through_shared_event_payload_models() {
        let source = format!(
            "{}\n/// @lean_bridge model\n#[derive(Clone, Debug)]\npub struct Note {{ pub label: String }}",
            COUNTER_SRC.replace("    Inc,\n    Dec,", "    Inc { note: Note },\n    Dec(Note),"),
        );
        let limits = BTreeMap::from([("Note.label".to_owned(), 20)]);
        let output = extract_from_str_with_lengths(&source, &counter_ctx(), &limits).unwrap();
        let note = output.ir.types.iter().find(|ty| ty.name == "Note").unwrap();
        let IrTypeKind::Struct { fields } = &note.kind else {
            panic!("expected Note struct")
        };
        assert_eq!(fields[0].ty, IrTypeRef::String(20));
        let event = output
            .ir
            .types
            .iter()
            .find(|ty| ty.name == "Event")
            .unwrap();
        let IrTypeKind::Enum { variants } = &event.kind else {
            panic!("expected Event enum")
        };
        assert_eq!(
            variants[0].fields.as_ref().unwrap().fields()[0].ty,
            IrTypeRef::Model("Note".into())
        );
        assert_eq!(variants[1].payload, Some(IrTypeRef::Model("Note".into())));
    }

    #[test]
    fn validates_config_against_ir_and_diagnoses_mismatches() {
        let ext = extract_from_str(COUNTER_SRC, &counter_ctx()).unwrap();

        let ok_cfg =
            make_loaded_with_ranges("[generation.ranges]\n\"State.count\" = [0, 3]", "step");
        assert!(validate_config_against_ir(&ok_cfg, &ext).is_ok());

        let bad_trans = make_loaded_with_ranges("", "other_step");
        let err = validate_config_against_ir(&bad_trans, &ext).unwrap_err();
        assert_eq!(err.diagnostics[0].code, "TRANSITION_NAME_MISMATCH");

        let mut bad_src = ok_cfg.clone();
        bad_src.config.target.source = "src/other.rs".to_owned();
        assert_eq!(
            validate_config_against_ir(&bad_src, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "IR_CONFIG_MISMATCH"
        );

        let mut bad_mod = ok_cfg.clone();
        bad_mod.config.target.module = "other".to_owned();
        assert_eq!(
            validate_config_against_ir(&bad_mod, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "IR_CONFIG_MISMATCH"
        );

        let missing_ty =
            make_loaded_with_ranges("[generation.ranges]\n\"Nope.count\" = [0, 3]", "step");
        assert_eq!(
            validate_config_against_ir(&missing_ty, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_TYPE_NOT_FOUND"
        );

        let enum_ty =
            make_loaded_with_ranges("[generation.ranges]\n\"Event.Inc\" = [0, 1]", "step");
        assert_eq!(
            validate_config_against_ir(&enum_ty, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_NOT_STRUCT"
        );

        let missing_field =
            make_loaded_with_ranges("[generation.ranges]\n\"State.missing\" = [0, 3]", "step");
        assert_eq!(
            validate_config_against_ir(&missing_field, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_FIELD_NOT_FOUND"
        );

        let out_of_bounds =
            make_loaded_with_ranges("[generation.ranges]\n\"State.count\" = [0, 256]", "step");
        assert_eq!(
            validate_config_against_ir(&out_of_bounds, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_OUT_OF_BOUNDS"
        );

        let bool_src = COUNTER_SRC.replace("pub count: u8", "pub flag: bool");
        let bool_ext = extract_from_str(&bool_src, &counter_ctx()).unwrap();
        let bool_cfg =
            make_loaded_with_ranges("[generation.ranges]\n\"State.flag\" = [0, 1]", "step");
        assert_eq!(
            validate_config_against_ir(&bool_cfg, &bool_ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_NON_INTEGER_FIELD"
        );

        let mut empty_cfg = ok_cfg.clone();
        empty_cfg
            .config
            .generation
            .ranges
            .insert("State.count".into(), RangeSpec { min: 5, max: 2 });
        assert_eq!(
            validate_config_against_ir(&empty_cfg, &ext)
                .unwrap_err()
                .diagnostics[0]
                .code,
            "RANGE_EMPTY"
        );
    }
}
