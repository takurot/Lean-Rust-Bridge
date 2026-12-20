//! Deterministic Rust integration test generator (`tests/lean_bridge_generated.rs`).

use crate::config::{Config, RangeSpec, TraceConfig};
use crate::ident::{
    is_reserved_generated_module_name, is_rust_ident, is_rust_lean_ident, is_valid_module_path,
    is_valid_target_id_ident,
};
use crate::ir::{
    normalize_source_rel_path, IrDocument, IrPrimitive, IrTypeDef, IrTypeKind, IrTypeRef,
};
use crate::sync_engine::{ManagedFile, MarkerKind};
use lean_bridge_runtime::coverage::{CoverageSpec, DomainSchema, VerificationMode};
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use thiserror::Error;

const DEFAULT_MAX_SHRINK_ITERS: u32 = 1024;

/// Errors raised when generating `tests/lean_bridge_generated.rs` from Normalized IR and config.
#[derive(Debug, Error)]
pub enum TestGenError {
    #[error("invalid configuration or IR input for Rust test generation: {0}")]
    InvalidInput(String),
    #[error("unknown model type reference '{0}' in IR")]
    UnknownModelReference(String),
    #[error("cyclic model type dependency involving '{0}'")]
    CyclicTypes(String),
}

impl TestGenError {
    /// All IR / config / path validation errors map to `ExitCode::ConfigOrSyntaxError` (4).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

/// Generates a deterministic Rust integration test file backed by `lean_bridge_runtime::harness`.
pub fn generate_rust_test_file(
    ir: &IrDocument,
    ir_digest: &str,
    config: &Config,
) -> Result<ManagedFile, TestGenError> {
    validate_inputs_for_test_gen(ir, ir_digest, config)?;
    let ordered_types = topological_sort_types(&ir.types)?;

    let rust_header = MarkerKind::Rust.format_header(ir.ir_version, ir_digest);
    let base_offset = compute_base_offset(&config.project.rust_manifest)?;
    let cases_rel =
        normalize_source_rel_path(&config.target.cases_file).map_err(TestGenError::InvalidInput)?;

    let crate_mod_prefix = render_module_prefix(&ir.module_path);
    let state_ty = &ir.transition.state_type;
    let event_ty = &ir.transition.event_type;
    let error_ty = &ir.transition.error_type;
    let transition_fn = &ir.transition.name;

    let type_map: BTreeMap<&str, &IrTypeDef> = ordered_types
        .iter()
        .map(|t| (t.name.as_str(), *t))
        .collect();
    let event_tags = match &type_map[event_ty.as_str()].kind {
        IrTypeKind::Enum { variants } => {
            variants.iter().map(|v| v.name.as_str()).collect::<Vec<_>>()
        }
        IrTypeKind::Struct { .. } => unreachable!("validated above"),
    };

    let mut out = String::with_capacity(8192);
    out.push_str(&rust_header);
    out.push_str("#![allow(warnings, clippy::all, clippy::pedantic)]\n\n");

    render_baked_constants(&mut out, ir, ir_digest, config, &base_offset, &cases_rel);
    render_type_aliases_and_checks(
        &mut out,
        &crate_mod_prefix,
        &ordered_types,
        state_ty,
        event_ty,
        error_ty,
        transition_fn,
    );
    render_wire_codecs(
        &mut out,
        &ordered_types,
        &crate_mod_prefix,
        state_ty,
        event_ty,
        error_ty,
    );
    render_strategies(
        &mut out,
        &ordered_types,
        &config.generation.ranges,
        state_ty,
        event_ty,
    );
    let coverage_spec = compute_coverage_spec(ir, config)?;
    render_enumerators(
        &mut out,
        &ordered_types,
        &type_map,
        &config.generation.ranges,
        state_ty,
        event_ty,
    );
    render_coverage_spec_fn(&mut out, &coverage_spec);
    let state_generator = config
        .generation
        .state_generator
        .as_deref()
        .map(|path| format!("::{}::{path}", ir.crate_name));
    render_conformance_test(
        &mut out,
        &event_tags,
        state_ty,
        event_ty,
        state_generator.as_deref(),
        config.verification.trace,
    );

    Ok(ManagedFile {
        content: out.into_bytes(),
        marker_kind: MarkerKind::Rust,
    })
}

fn validate_inputs_for_test_gen(
    ir: &IrDocument,
    ir_digest: &str,
    config: &Config,
) -> Result<(), TestGenError> {
    if ir_digest.len() != 64 || !ir_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(TestGenError::InvalidInput(format!(
            "ir_digest must be a 64-char hex SHA-256 digest, got '{ir_digest}'"
        )));
    }
    if !is_valid_target_id_ident(&ir.target_id) || is_reserved_generated_module_name(&ir.target_id)
    {
        return Err(TestGenError::InvalidInput(format!(
            "invalid or reserved target.id '{}'",
            ir.target_id
        )));
    }
    validate_module_path_segments(&ir.module_path)?;
    if config
        .generation
        .state_generator
        .as_deref()
        .is_some_and(|path| !is_valid_module_path(path) || !is_rust_ident(&ir.crate_name))
    {
        return Err(TestGenError::InvalidInput(
            "invalid crate or generation.state_generator path".to_owned(),
        ));
    }

    if !is_rust_lean_ident(&ir.transition.name) {
        return Err(TestGenError::InvalidInput(format!(
            "invalid transition name '{}'",
            ir.transition.name
        )));
    }
    if config.verification.oracle_timeout_ms == 0
        || config.verification.test_timeout_ms == 0
        || config.verification.exhaustive_threshold == 0
    {
        return Err(TestGenError::InvalidInput(
            "verification exhaustive_threshold, oracle_timeout_ms, and test_timeout_ms must be > 0"
                .to_owned(),
        ));
    }

    let mut type_map = BTreeMap::new();
    for ty in &ir.types {
        if !is_rust_lean_ident(&ty.name) {
            return Err(TestGenError::InvalidInput(format!(
                "invalid model type name '{}'",
                ty.name
            )));
        }
        if type_map.insert(ty.name.as_str(), ty).is_some() {
            return Err(TestGenError::InvalidInput(format!(
                "duplicate model type '{}'",
                ty.name
            )));
        }
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                if fields.is_empty() {
                    return Err(TestGenError::InvalidInput(format!(
                        "struct '{}' cannot be empty",
                        ty.name
                    )));
                }
                for field in fields {
                    if !is_rust_lean_ident(&field.name) {
                        return Err(TestGenError::InvalidInput(format!(
                            "invalid struct field '{}.{}'",
                            ty.name, field.name
                        )));
                    }
                }
            }
            IrTypeKind::Enum { variants } => {
                if variants.is_empty() {
                    return Err(TestGenError::InvalidInput(format!(
                        "enum '{}' cannot be empty",
                        ty.name
                    )));
                }
                for variant in variants {
                    if !is_rust_lean_ident(&variant.name) || !variant.valid_fields() {
                        return Err(TestGenError::InvalidInput(format!(
                            "invalid enum variant '{}::{}'",
                            ty.name, variant.name
                        )));
                    }
                }
            }
        }
    }

    for role in [
        ir.transition.state_type.as_str(),
        ir.transition.event_type.as_str(),
        ir.transition.error_type.as_str(),
    ] {
        if !type_map.contains_key(role) {
            return Err(TestGenError::UnknownModelReference(role.to_owned()));
        }
    }

    match &type_map[ir.transition.event_type.as_str()].kind {
        IrTypeKind::Enum { .. } => {}
        _ => {
            return Err(TestGenError::InvalidInput(format!(
                "Event type '{}' must be an enum",
                ir.transition.event_type
            )));
        }
    }

    validate_ranges(&type_map, &config.generation.ranges)?;
    let cov_spec = compute_coverage_spec(ir, config)?;
    if let Some(trace) = config.verification.trace {
        if !(2..=lean_bridge_runtime::record::MAX_TRACE_EVENTS).contains(&trace.max_events)
            || config.verification.mode != VerificationMode::Random
        {
            return Err(TestGenError::InvalidInput(
                "trace generation requires verification mode random and max_events between 2 and 64".to_owned(),
            ));
        }
    }
    if config.verification.mode == VerificationMode::Exhaustive {
        cov_spec
            .resolve_execution_mode()
            .map_err(TestGenError::InvalidInput)?;
    }
    Ok(())
}

/// Computes exact `u128` configured input-domain cardinality, recursive [`DomainSchema`],
/// boundary targets, and unbounded field paths from Normalized IR and `lean-bridge.toml`.
pub fn compute_coverage_spec(
    ir: &IrDocument,
    config: &Config,
) -> Result<CoverageSpec, TestGenError> {
    let type_map: BTreeMap<&str, &IrTypeDef> =
        ir.types.iter().map(|t| (t.name.as_str(), t)).collect();
    for role in [
        ir.transition.state_type.as_str(),
        ir.transition.event_type.as_str(),
        ir.transition.error_type.as_str(),
    ] {
        if !type_map.contains_key(role) {
            return Err(TestGenError::UnknownModelReference(role.to_owned()));
        }
    }
    let _ = topological_sort_types(&ir.types)?;

    let mut unbounded_fields = Vec::new();
    let (state_schema, state_space) = build_type_domain(
        &IrTypeRef::Model(ir.transition.state_type.clone()),
        None,
        &ir.transition.state_type,
        &type_map,
        &config.generation.ranges,
        &mut unbounded_fields,
    );

    let event_def = type_map[ir.transition.event_type.as_str()];
    let mut event_unbounded = Vec::new();
    let (event_schema, event_space) = build_type_domain(
        &IrTypeRef::Model(ir.transition.event_type.clone()),
        None,
        &ir.transition.event_type,
        &type_map,
        &config.generation.ranges,
        &mut event_unbounded,
    );
    unbounded_fields.extend(event_unbounded);

    let event_tags = match &event_def.kind {
        IrTypeKind::Enum { variants } => variants.iter().map(|v| v.name.clone()).collect(),
        IrTypeKind::Struct { .. } => {
            return Err(TestGenError::InvalidInput(format!(
                "Event type '{}' must be an enum",
                ir.transition.event_type
            )));
        }
    };

    let (error_tags, error_struct_name) = match &type_map[ir.transition.error_type.as_str()].kind {
        IrTypeKind::Enum { variants } => (variants.iter().map(|v| v.name.clone()).collect(), None),
        IrTypeKind::Struct { .. } => (
            vec![ir.transition.error_type.clone()],
            Some(ir.transition.error_type.clone()),
        ),
    };

    let configured_input_space = opt_checked_mul(state_space, event_space);
    let configured_ranges = config
        .generation
        .ranges
        .iter()
        .map(|(k, r)| (k.clone(), (r.min, r.max)))
        .collect();

    Ok(CoverageSpec {
        requested_mode: config.verification.mode,
        exhaustive_threshold: config.verification.exhaustive_threshold,
        event_tags,
        error_tags,
        error_struct_name,
        state_type_name: ir.transition.state_type.clone(),
        state_schema: Some(state_schema),
        event_schema: Some(event_schema),
        configured_state_space: state_space,
        configured_event_space: event_space,
        configured_input_space,
        configured_ranges,
        unbounded_fields,
    })
}

fn opt_checked_mul(a: Option<u128>, b: Option<u128>) -> Option<u128> {
    a?.checked_mul(b?)
}

fn opt_checked_add(a: Option<u128>, b: Option<u128>) -> Option<u128> {
    a?.checked_add(b?)
}

fn build_type_domain(
    ty_ref: &IrTypeRef,
    custom_range: Option<RangeSpec>,
    path: &str,
    type_map: &BTreeMap<&str, &IrTypeDef>,
    ranges: &BTreeMap<String, RangeSpec>,
    unbounded_out: &mut Vec<String>,
) -> (DomainSchema, Option<u128>) {
    match ty_ref {
        IrTypeRef::Primitive(IrPrimitive::Bool) => (DomainSchema::Bool, Some(2)),
        IrTypeRef::String(max_bytes) => (
            DomainSchema::BoundedString {
                max_bytes: *max_bytes,
            },
            None,
        ),
        IrTypeRef::Vec { max_len, element } => {
            let (element, _) = build_type_domain(
                element,
                None,
                &format!("{path}.item"),
                type_map,
                ranges,
                unbounded_out,
            );
            (
                DomainSchema::BoundedVec {
                    max_len: *max_len,
                    element: Box::new(element),
                },
                None,
            )
        }
        IrTypeRef::Option(inner) => {
            let (schema, count) = build_type_domain(
                inner,
                None,
                &format!("{path}::Some"),
                type_map,
                ranges,
                unbounded_out,
            );
            (
                DomainSchema::Enum {
                    variants: vec![("None".to_owned(), None), ("Some".to_owned(), Some(schema))],
                },
                opt_checked_add(count, Some(1)),
            )
        }
        IrTypeRef::Primitive(prim) if prim.signed_bounds().is_some() => {
            let (min, max) = prim.signed_bounds().expect("signed primitive");
            unbounded_out.push(path.to_owned());
            let card = u128::from(max.abs_diff(min)) + 1;
            (
                DomainSchema::Int {
                    min,
                    max,
                    boundaries: signed_boundaries(min, max).to_vec(),
                },
                Some(card),
            )
        }
        IrTypeRef::Primitive(prim) => {
            let max_allowed = prim.max_uint_value().expect("uint primitive");
            let (min, max) = match custom_range {
                Some(r) => (r.min, r.max),
                None => {
                    unbounded_out.push(path.to_owned());
                    (0, max_allowed)
                }
            };
            let boundaries = collect_uint_boundaries(*prim, min, max);
            let card = u128::from(max - min).checked_add(1);
            (
                DomainSchema::Uint {
                    min,
                    max,
                    boundaries,
                },
                card,
            )
        }
        IrTypeRef::Model(name) => match &type_map[name.as_str()].kind {
            IrTypeKind::Struct { fields } => {
                let mut total: Option<u128> = Some(1);
                let mut schema_fields = Vec::with_capacity(fields.len());
                for field in fields {
                    let range_key = format!("{name}.{}", field.name);
                    let field_range = ranges.get(&range_key).copied();
                    let field_path = format!("{path}.{}", field.name);
                    let (sub_schema, sub_card) = build_type_domain(
                        &field.ty,
                        field_range,
                        &field_path,
                        type_map,
                        ranges,
                        unbounded_out,
                    );
                    total = opt_checked_mul(total, sub_card);
                    schema_fields.push((field.name.clone(), sub_schema));
                }
                (
                    DomainSchema::Struct {
                        fields: schema_fields,
                    },
                    total,
                )
            }
            IrTypeKind::Enum { variants } => {
                let mut total: Option<u128> = Some(0);
                let mut schema_variants = Vec::with_capacity(variants.len());
                for variant in variants {
                    if let Some(fields) = &variant.fields {
                        let mut product = Some(1);
                        let mut schema_fields = Vec::with_capacity(fields.fields().len());
                        for field in fields.fields() {
                            let field_path = format!("{path}::{}.{}", variant.name, field.name);
                            let (schema, card) = build_type_domain(
                                &field.ty,
                                None,
                                &field_path,
                                type_map,
                                ranges,
                                unbounded_out,
                            );
                            product = opt_checked_mul(product, card);
                            schema_fields.push((field.name.clone(), schema));
                        }
                        total = opt_checked_add(total, product);
                        schema_variants.push((
                            variant.name.clone(),
                            Some(DomainSchema::Struct {
                                fields: schema_fields,
                            }),
                        ));
                        continue;
                    }
                    match &variant.payload {
                        None => {
                            total = opt_checked_add(total, Some(1));
                            schema_variants.push((variant.name.clone(), None));
                        }
                        Some(payload) => {
                            let v_path = format!("{path}::{}", variant.name);
                            let (sub_schema, sub_card) = build_type_domain(
                                payload,
                                None,
                                &v_path,
                                type_map,
                                ranges,
                                unbounded_out,
                            );
                            total = opt_checked_add(total, sub_card);
                            schema_variants.push((variant.name.clone(), Some(sub_schema)));
                        }
                    }
                }
                (
                    DomainSchema::Enum {
                        variants: schema_variants,
                    },
                    total,
                )
            }
        },
    }
}

fn validate_module_path_segments(module_path: &str) -> Result<(), TestGenError> {
    let segs: Vec<&str> = module_path.split("::").collect();
    if module_path.is_empty() || segs.iter().any(|s| !is_rust_ident(s)) {
        return Err(TestGenError::InvalidInput(format!(
            "invalid Rust module_path '{module_path}'"
        )));
    }
    Ok(())
}

fn validate_ranges(
    type_map: &BTreeMap<&str, &IrTypeDef>,
    ranges: &BTreeMap<String, RangeSpec>,
) -> Result<(), TestGenError> {
    for (key, range) in ranges {
        let Some((ty_name, field_name)) = key.split_once('.') else {
            return Err(TestGenError::InvalidInput(format!(
                "invalid range key '{key}' (expected `<StructType>.<field>`)"
            )));
        };
        if field_name.contains('.') {
            return Err(TestGenError::InvalidInput(format!(
                "invalid nested range key '{key}'"
            )));
        }
        if range.min > range.max {
            return Err(TestGenError::InvalidInput(format!(
                "empty generation range for '{key}': min ({}) > max ({})",
                range.min, range.max
            )));
        }
        let Some(ty_def) = type_map.get(ty_name) else {
            return Err(TestGenError::InvalidInput(format!(
                "range key '{key}' references unknown model '{ty_name}'"
            )));
        };
        let IrTypeKind::Struct { fields } = &ty_def.kind else {
            return Err(TestGenError::InvalidInput(format!(
                "range key '{key}' targets enum '{ty_name}', which has no fields"
            )));
        };
        let Some(field) = fields.iter().find(|f| f.name == field_name) else {
            return Err(TestGenError::InvalidInput(format!(
                "struct '{ty_name}' has no field '{field_name}'"
            )));
        };
        let IrTypeRef::Primitive(prim) = field.ty else {
            return Err(TestGenError::InvalidInput(format!(
                "range key '{key}' targets non-primitive field"
            )));
        };
        let Some(max_allowed) = prim.max_uint_value() else {
            return Err(TestGenError::InvalidInput(format!(
                "field '{key}' has type `{}`, which does not accept integer ranges. Use an unsigned type (`u8`, `u16`, `u32`, or `u64`) or remove `{key}` from `[generation.ranges]`",
                prim.rust_name()
            )));
        };
        if range.max > max_allowed {
            return Err(TestGenError::InvalidInput(format!(
                "range max ({}) for '{key}' exceeds {}::MAX ({})",
                range.max,
                prim.rust_name(),
                max_allowed
            )));
        }
    }
    Ok(())
}

/// Computes the relative path from the directory containing `rust_manifest` back to config `base_dir`.
fn compute_base_offset(rust_manifest: &str) -> Result<String, TestGenError> {
    let norm = normalize_source_rel_path(rust_manifest).map_err(TestGenError::InvalidInput)?;
    let Some((parent, _)) = norm.rsplit_once('/') else {
        return Ok(String::new());
    };
    if parent.is_empty() {
        return Ok(String::new());
    }
    let ups = vec![".."; parent.split('/').count()];
    Ok(ups.join("/"))
}

fn render_module_prefix(module_path: &str) -> String {
    format!("::{module_path}")
}

/// Deterministically sorts types so dependencies appear before dependents, preserving IR order on ties.
fn topological_sort_types(types: &[IrTypeDef]) -> Result<Vec<&IrTypeDef>, TestGenError> {
    let n = types.len();
    let mut name_to_idx = BTreeMap::new();
    for (idx, ty) in types.iter().enumerate() {
        name_to_idx.insert(ty.name.as_str(), idx);
    }

    let mut in_degree = vec![0usize; n];
    let mut dependents = vec![BTreeSet::<usize>::new(); n];

    for (u, ty) in types.iter().enumerate() {
        let mut deps = BTreeSet::new();
        for ty_ref in ty.type_refs() {
            if let Some(dep_name) = ty_ref.model_name() {
                let &dep_idx = name_to_idx
                    .get(dep_name)
                    .ok_or_else(|| TestGenError::UnknownModelReference(dep_name.to_owned()))?;
                if dep_idx == u {
                    return Err(TestGenError::CyclicTypes(ty.name.clone()));
                }
                deps.insert(dep_idx);
            }
        }
        in_degree[u] = deps.len();
        for dep_idx in deps {
            dependents[dep_idx].insert(u);
        }
    }

    let mut ready = BTreeSet::new();
    for (idx, &deg) in in_degree.iter().enumerate() {
        if deg == 0 {
            ready.insert(idx);
        }
    }

    let mut ordered = Vec::with_capacity(n);
    while let Some(v) = ready.pop_first() {
        ordered.push(&types[v]);
        for &u in &dependents[v] {
            in_degree[u] -= 1;
            if in_degree[u] == 0 {
                ready.insert(u);
            }
        }
    }

    if ordered.len() != n {
        let cyclic_name = in_degree
            .iter()
            .enumerate()
            .find(|(_, &deg)| deg > 0)
            .map(|(i, _)| types[i].name.clone())
            .unwrap_or_else(|| "<unknown>".to_owned());
        return Err(TestGenError::CyclicTypes(cyclic_name));
    }

    Ok(ordered)
}

fn render_baked_constants(
    out: &mut String,
    ir: &IrDocument,
    ir_digest: &str,
    config: &Config,
    base_offset: &str,
    cases_rel: &str,
) {
    let _ = writeln!(out, "const __LB_TARGET_ID: &str = {:?};", ir.target_id);
    let _ = writeln!(out, "const __LB_IR_DIGEST: &str = {:?};", ir_digest);
    let _ = writeln!(out, "const __LB_BASE_OFFSET: &str = {:?};", base_offset);
    let _ = writeln!(out, "const __LB_CASES_REL_PATH: &str = {:?};", cases_rel);
    let _ = writeln!(
        out,
        "const __LB_PROPTEST_CASES: ::std::primitive::u32 = {};",
        config.verification.proptest_cases
    );
    let _ = writeln!(
        out,
        "const __LB_MAX_REJECTS: ::std::primitive::u32 = {};",
        config.verification.max_rejects
    );
    let _ = writeln!(
        out,
        "const __LB_MAX_SHRINK_ITERS: ::std::primitive::u32 = {};",
        DEFAULT_MAX_SHRINK_ITERS
    );
    let _ = writeln!(
        out,
        "const __LB_SEED: ::std::primitive::u64 = {}u64;",
        config.verification.seed
    );
    let _ = writeln!(
        out,
        "const __LB_VERIFICATION_MODE: &str = {:?};",
        config.verification.mode.as_str()
    );
    let _ = writeln!(
        out,
        "const __LB_EXHAUSTIVE_THRESHOLD: ::std::primitive::u64 = {}u64;",
        config.verification.exhaustive_threshold
    );
    let _ = writeln!(
        out,
        "const __LB_ORACLE_TIMEOUT_MS: ::std::primitive::u64 = {}u64;",
        config.verification.oracle_timeout_ms
    );
    let _ = writeln!(
        out,
        "const __LB_TEST_TIMEOUT_MS: ::std::primitive::u64 = {}u64;",
        config.verification.test_timeout_ms
    );
    out.push('\n');
}

fn render_type_aliases_and_checks(
    out: &mut String,
    crate_mod_prefix: &str,
    ordered_types: &[&IrTypeDef],
    state_ty: &str,
    event_ty: &str,
    error_ty: &str,
    transition_fn: &str,
) {
    for &ty in ordered_types {
        let _ = writeln!(
            out,
            "type __LbModel_{} = {crate_mod_prefix}::{};",
            ty.name, ty.name
        );
    }
    let _ = writeln!(out, "type __LbState = __LbModel_{state_ty};");
    let _ = writeln!(out, "type __LbEvent = __LbModel_{event_ty};");
    let _ = writeln!(out, "type __LbError = __LbModel_{error_ty};");
    let _ = writeln!(
        out,
        "use {crate_mod_prefix}::{transition_fn} as __lb_transition;"
    );
    out.push_str(
        "
fn __lb_assert_clone_debug<T: ::std::clone::Clone + ::std::fmt::Debug>() {}

const _: fn() = || {
",
    );
    for &ty in ordered_types {
        let _ = writeln!(
            out,
            "    __lb_assert_clone_debug::<__LbModel_{}>();",
            ty.name
        );
    }
    out.push_str(
        "    let _: fn(__LbState, __LbEvent) -> ::std::result::Result<__LbState, __LbError> = __lb_transition;
};

",
    );
}

fn render_wire_codecs(
    out: &mut String,
    ordered_types: &[&IrTypeDef],
    crate_mod_prefix: &str,
    state_ty: &str,
    event_ty: &str,
    error_ty: &str,
) {
    let strict_records = ordered_types.iter().any(|ty| {
        ty.type_refs().any(|ty_ref| match ty_ref {
            IrTypeRef::Primitive(primitive) => primitive.signed_bounds().is_some(),
            IrTypeRef::Model(_) => false,
            IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_) => true,
        }) || matches!(&ty.kind, IrTypeKind::Enum { variants } if variants.iter().any(|variant| {
            variant.fields.is_some() || (ty.name == event_ty && variant.has_payload())
        }))
    });
    for &ty in ordered_types {
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                render_struct_wire_type(out, ty, fields, crate_mod_prefix, strict_records);
            }
            IrTypeKind::Enum { variants } => {
                render_enum_wire_type(out, ty, variants, crate_mod_prefix, strict_records);
            }
        }
    }

    let _ = writeln!(out, "struct __LbCodec;");
    let _ = writeln!(
        out,
        "impl ::lean_bridge_runtime::harness::BridgeCodec for __LbCodec {{"
    );
    let _ = writeln!(out, "    type State = __LbState;");
    let _ = writeln!(out, "    type Event = __LbEvent;");
    let _ = writeln!(
        out,
        "    type Output = ::std::result::Result<__LbState, __LbError>;"
    );
    let _ = writeln!(out, "    type WireState = __LbWire_{state_ty};");
    let _ = writeln!(out, "    type WireEvent = __LbWire_{event_ty};");
    let _ = writeln!(
        out,
        "    type WireResult = ::lean_bridge_runtime::protocol::WireResult<__LbWire_{state_ty}, __LbWire_{error_ty}>;"
    );
    let _ = writeln!(
        out,
        "    fn encode_state(&self, state: &Self::State) -> Self::WireState {{ __lb_encode_{state_ty}(state) }}"
    );
    let _ = writeln!(
        out,
        "    fn decode_state(&self, wire: &Self::WireState) -> ::std::result::Result<Self::State, ::std::string::String> {{ __lb_decode_{state_ty}(wire) }}"
    );
    let _ = writeln!(
        out,
        "    fn encode_event(&self, event: &Self::Event) -> Self::WireEvent {{ __lb_encode_{event_ty}(event) }}"
    );
    let _ = writeln!(
        out,
        "    fn decode_event(&self, wire: &Self::WireEvent) -> ::std::result::Result<Self::Event, ::std::string::String> {{ __lb_decode_{event_ty}(wire) }}"
    );
    let _ = writeln!(
        out,
        "    fn encode_output(&self, output: &Self::Output) -> Self::WireResult {{"
    );
    out.push_str(
        "        match output {\n\
         \x20           ::std::result::Result::Ok(s) => ::lean_bridge_runtime::protocol::WireResult::Ok(self.encode_state(s)),\n",
    );
    let _ = writeln!(
        out,
        "            ::std::result::Result::Err(e) => ::lean_bridge_runtime::protocol::WireResult::Err(__lb_encode_{error_ty}(e)),"
    );
    out.push_str("        }\n    }\n");
    let _ = writeln!(
        out,
        "    fn event_tag<'a>(&self, wire: &'a Self::WireEvent) -> &'a str {{ wire.tag_name() }}"
    );
    out.push_str("}\n\n");
}

fn render_wire_field_type(ty_ref: &IrTypeRef) -> String {
    match ty_ref {
        IrTypeRef::Primitive(p) => format!("::std::primitive::{}", p.rust_name()),
        IrTypeRef::Vec { max_len, element } => format!(
            "::lean_bridge_runtime::collections::WireVec<{}, {max_len}>",
            render_nested_wire_field_type(element)
        ),
        IrTypeRef::String(max) => format!("::lean_bridge_runtime::collections::WireString<{max}>"),
        IrTypeRef::Option(inner) => format!(
            "::lean_bridge_runtime::strict_json::WireOption<{}>",
            render_nested_wire_field_type(inner)
        ),
        IrTypeRef::Model(name) => format!("__LbWire_{name}"),
    }
}

fn render_nested_wire_field_type(ty_ref: &IrTypeRef) -> String {
    let field = render_wire_field_type(ty_ref);
    match ty_ref {
        IrTypeRef::Primitive(p) if *p != IrPrimitive::Bool => {
            format!("::lean_bridge_runtime::strict_json::WireDecimal<{field}>")
        }
        _ => field,
    }
}

fn render_encode_container(ty: &IrTypeRef, input: &str) -> String {
    match ty {
        IrTypeRef::String(_) => {
            format!("::lean_bridge_runtime::collections::WireString(({input}).clone())")
        }
        IrTypeRef::Primitive(IrPrimitive::Bool) => format!("*({input})"),
        IrTypeRef::Primitive(_) => {
            format!("::lean_bridge_runtime::strict_json::WireDecimal(*({input}))")
        }
        IrTypeRef::Model(name) => format!("__lb_encode_{name}({input})"),
        IrTypeRef::Option(inner) => {
            let value = render_encode_container(inner, "__lb_item");
            format!("::lean_bridge_runtime::strict_json::WireOption(({input}).as_ref().map(|__lb_item| {value}))")
        }
        IrTypeRef::Vec { element, .. } => {
            let value = render_encode_container(element, "__lb_item");
            format!("::lean_bridge_runtime::collections::WireVec(({input}).iter().map(|__lb_item| {value}).collect())")
        }
    }
}

fn render_decode_container(ty: &IrTypeRef, input: &str) -> String {
    let (inner, iter, collect, fallible_finish) = match ty {
        IrTypeRef::String(_) => return format!("({input}).0.clone()"),
        IrTypeRef::Primitive(IrPrimitive::Bool) => return format!("*({input})"),
        IrTypeRef::Primitive(_) => return format!("({input}).0"),
        IrTypeRef::Model(name) => return format!("__lb_decode_{name}({input})?"),
        IrTypeRef::Option(inner) => (inner, "as_ref()", "", ".transpose()?"),
        IrTypeRef::Vec { element, .. } => (
            element,
            "iter()",
            ".collect()",
            ".collect::<::std::result::Result<_, _>>()?",
        ),
    };
    let value = render_decode_container(inner, "__lb_item");
    if inner.model_name().is_some() {
        format!("({input}).0.{iter}.map(|__lb_item| -> ::std::result::Result<_, ::std::string::String> {{ ::std::result::Result::Ok({value}) }}){fallible_finish}")
    } else {
        format!("({input}).0.{iter}.map(|__lb_item| {value}){collect}")
    }
}

fn render_decimal_serde_mod(prim: IrPrimitive) -> Option<&'static str> {
    match prim {
        IrPrimitive::Bool => None,
        IrPrimitive::U8 => Some("::lean_bridge_runtime::strict_json::u8_str"),
        IrPrimitive::I8 => Some("::lean_bridge_runtime::strict_json::i8_str"),
        IrPrimitive::U16 => Some("::lean_bridge_runtime::strict_json::u16_str"),
        IrPrimitive::I16 => Some("::lean_bridge_runtime::strict_json::i16_str"),
        IrPrimitive::U32 => Some("::lean_bridge_runtime::strict_json::u32_str"),
        IrPrimitive::I32 => Some("::lean_bridge_runtime::strict_json::i32_str"),
        IrPrimitive::U64 => Some("::lean_bridge_runtime::strict_json::u64_str"),
        IrPrimitive::I64 => Some("::lean_bridge_runtime::strict_json::i64_str"),
    }
}

fn render_wire_record(
    out: &mut String,
    wire_name: &str,
    fields: &[crate::ir::IrStructField],
    strict_records: bool,
) {
    out.push_str("#[derive(::serde::Serialize, ::serde::Deserialize)]\n");
    out.push_str("#[serde(deny_unknown_fields)]\n");
    if strict_records {
        out.push_str("#[serde(remote = \"Self\")]\n");
    }
    let _ = writeln!(out, "struct {wire_name} {{");
    for field in fields {
        if let IrTypeRef::Primitive(prim) = field.ty {
            if let Some(serde_mod) = render_decimal_serde_mod(prim) {
                let _ = writeln!(out, "    #[serde(with = \"{serde_mod}\")]");
            }
        }
        let _ = writeln!(
            out,
            "    {}: {},",
            field.name,
            render_wire_field_type(&field.ty)
        );
    }
    out.push_str("}\n");
    if strict_records {
        let _ = writeln!(
            out,
            r#"impl ::serde::Serialize for {wire_name} {{
    fn serialize<S: ::serde::Serializer>(&self, serializer: S) -> ::std::result::Result<S::Ok, S::Error> {{
        Self::serialize(self, serializer)
    }}
}}
impl<'de> ::serde::Deserialize<'de> for {wire_name} {{
    fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> ::std::result::Result<Self, D::Error> {{
        Self::deserialize(::lean_bridge_runtime::strict_json::ObjectOnlyDeserializer(deserializer))
    }}
}}"#
        );
    }

    let _ = writeln!(
        out,
        "impl ::lean_bridge_runtime::value::ToCanonicalValue for {wire_name} {{"
    );
    out.push_str(
        "    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {\n\
         \x20       let mut __lb_fields = ::std::collections::BTreeMap::new();\n",
    );
    for field in fields {
        let _ = writeln!(
            out,
            "        __lb_fields.insert({:?}.to_owned(), ::lean_bridge_runtime::value::ToCanonicalValue::to_canonical_value(&self.{}));",
            field.name, field.name
        );
    }
    out.push_str(
        "        ::lean_bridge_runtime::value::CanonicalValue::Struct(__lb_fields)\n    }\n}\n",
    );
}

fn render_struct_wire_type(
    out: &mut String,
    ty: &IrTypeDef,
    fields: &[crate::ir::IrStructField],
    crate_mod_prefix: &str,
    strict_records: bool,
) {
    let wire_name = format!("__LbWire_{}", ty.name);
    let domain_path = format!("{crate_mod_prefix}::{}", ty.name);

    render_wire_record(out, &wire_name, fields, strict_records);

    // encode helper
    let _ = writeln!(
        out,
        "fn __lb_encode_{}(__lb_v: &{domain_path}) -> {wire_name} {{",
        ty.name
    );
    let _ = writeln!(out, "    {wire_name} {{");
    for field in fields {
        match &field.ty {
            IrTypeRef::Primitive(_) => {
                let _ = writeln!(out, "        {name}: __lb_v.{name},", name = field.name);
            }
            ty_ref @ (IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)) => {
                let expr = render_encode_container(ty_ref, &format!("&__lb_v.{}", field.name));
                let _ = writeln!(out, "        {}: {expr},", field.name);
            }
            IrTypeRef::Model(dep) => {
                let _ = writeln!(
                    out,
                    "        {name}: __lb_encode_{dep}(&__lb_v.{name}),",
                    name = field.name
                );
            }
        }
    }
    out.push_str("    }\n}\n");

    // decode helper
    let _ = writeln!(
        out,
        "fn __lb_decode_{}(__lb_w: &{wire_name}) -> ::std::result::Result<{domain_path}, ::std::string::String> {{",
        ty.name
    );
    let _ = writeln!(out, "    ::std::result::Result::Ok({domain_path} {{");
    for field in fields {
        match &field.ty {
            IrTypeRef::Primitive(_) => {
                let _ = writeln!(out, "        {name}: __lb_w.{name},", name = field.name);
            }
            ty_ref @ (IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)) => {
                let expr = render_decode_container(ty_ref, &format!("&__lb_w.{}", field.name));
                let _ = writeln!(out, "        {}: {expr},", field.name);
            }
            IrTypeRef::Model(dep) => {
                let _ = writeln!(
                    out,
                    "        {name}: __lb_decode_{dep}(&__lb_w.{name})?,",
                    name = field.name
                );
            }
        }
    }
    out.push_str("    })\n}\n\n");
}

fn render_enum_wire_type(
    out: &mut String,
    ty: &IrTypeDef,
    variants: &[crate::ir::IrEnumVariant],
    crate_mod_prefix: &str,
    strict_records: bool,
) {
    let wire_name = format!("__LbWire_{}", ty.name);
    let domain_path = format!("{crate_mod_prefix}::{}", ty.name);

    for (idx, variant) in variants.iter().enumerate() {
        if let Some(fields) = &variant.fields {
            render_wire_record(
                out,
                &format!("{wire_name}_V{idx}"),
                fields.fields(),
                strict_records,
            );
        }
    }

    // Internal positional variants `__LbV0`..`__LbVn` avoid any user variant / keyword collisions.
    let _ = writeln!(out, "enum {wire_name} {{");
    for (idx, variant) in variants.iter().enumerate() {
        if variant.fields.is_some() {
            let _ = writeln!(out, "    __LbV{idx}({wire_name}_V{idx}),");
            continue;
        }
        match &variant.payload {
            None => {
                let _ = writeln!(out, "    __LbV{idx},");
            }
            Some(payload) => {
                let _ = writeln!(out, "    __LbV{idx}({}),", render_wire_field_type(payload));
            }
        }
    }
    out.push_str("}\n");

    let _ = writeln!(out, "impl {wire_name} {{");
    out.push_str("    fn tag_name(&self) -> &'static str {\n        match self {\n");
    for (idx, variant) in variants.iter().enumerate() {
        let pat = if variant.has_payload() {
            format!("Self::__LbV{idx}(_)")
        } else {
            format!("Self::__LbV{idx}")
        };
        let _ = writeln!(out, "            {pat} => {:?},", variant.name);
    }
    out.push_str("        }\n    }\n}\n");

    // Serialize
    let _ = writeln!(out, "impl ::serde::Serialize for {wire_name} {{");
    out.push_str(
        "    fn serialize<S: ::serde::Serializer>(&self, __lb_ser: S) -> ::std::result::Result<S::Ok, S::Error> {\n        match self {\n",
    );
    for (idx, variant) in variants.iter().enumerate() {
        if variant.fields.is_some() {
            let _ = writeln!(
                out,
                "            Self::__LbV{idx}(__lb_p) => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WirePayloadEnum {{ tag: {:?}.to_owned(), value: __lb_p }}, __lb_ser),",
                variant.name
            );
            continue;
        }
        match &variant.payload {
            None => {
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx} => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WireUnitEnum {{ tag: {:?}.to_owned() }}, __lb_ser),",
                    variant.name
                );
            }
            Some(IrTypeRef::Primitive(IrPrimitive::Bool)) => {
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx}(__lb_p) => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WirePayloadEnum {{ tag: {:?}.to_owned(), value: *__lb_p }}, __lb_ser),",
                    variant.name
                );
            }
            Some(IrTypeRef::Primitive(prim)) => {
                let serde_mod = render_decimal_serde_mod(*prim).expect("non-bool primitive");
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx}(__lb_p) => {{\n                struct __LbSerUint<'a>(&'a ::std::primitive::{});\n                impl ::serde::Serialize for __LbSerUint<'_> {{\n                    fn serialize<S2: ::serde::Serializer>(&self, s2: S2) -> ::std::result::Result<S2::Ok, S2::Error> {{ {serde_mod}::serialize(self.0, s2) }}\n                }}\n                ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WirePayloadEnum {{ tag: {:?}.to_owned(), value: __LbSerUint(__lb_p) }}, __lb_ser)\n            }}",
                    prim.rust_name(),
                    variant.name
                );
            }
            Some(
                IrTypeRef::Model(_)
                | IrTypeRef::Option(_)
                | IrTypeRef::Vec { .. }
                | IrTypeRef::String(_),
            ) => {
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx}(__lb_p) => ::serde::Serialize::serialize(&::lean_bridge_runtime::protocol::WirePayloadEnum {{ tag: {:?}.to_owned(), value: __lb_p }}, __lb_ser),",
                    variant.name
                );
            }
        }
    }
    out.push_str("        }\n    }\n}\n");

    // Deserialize via strict WireEnum
    let _ = writeln!(
        out,
        "impl<'de> ::serde::Deserialize<'de> for {wire_name} {{"
    );
    out.push_str(
        "    fn deserialize<D: ::serde::Deserializer<'de>>(__lb_de: D) -> ::std::result::Result<Self, D::Error> {\n        let __lb_w = <::lean_bridge_runtime::protocol::WireEnum as ::serde::Deserialize>::deserialize(__lb_de)?;\n        match __lb_w.tag.as_str() {\n",
    );
    for (idx, variant) in variants.iter().enumerate() {
        let _ = writeln!(out, "            {:?} => {{", variant.name);
        if variant.fields.is_some() {
            let _ = writeln!(
                out,
                "                if !__lb_w.value.as_ref().is_some_and(|v| v.is_object()) {{ return ::std::result::Result::Err(::serde::de::Error::custom(\"expected payload object\")); }}\n                let (_, __lb_val) = __lb_w.expect_payload::<{wire_name}_V{idx}>().map_err(::serde::de::Error::custom)?;\n                ::std::result::Result::Ok(Self::__LbV{idx}(__lb_val))\n            }}",
            );
            continue;
        }
        match &variant.payload {
            None => {
                out.push_str(
                    "                __lb_w.expect_unit().map_err(::serde::de::Error::custom)?;\n",
                );
                let _ = writeln!(
                    out,
                    "                ::std::result::Result::Ok(Self::__LbV{idx})"
                );
            }
            Some(IrTypeRef::Primitive(prim)) if *prim != IrPrimitive::Bool => {
                let parse_fn = format!(
                    "::lean_bridge_runtime::strict_json::parse_{}_str",
                    prim.rust_name()
                );
                out.push_str(
                    "                let (_, __lb_raw) = __lb_w.expect_payload::<::std::string::String>().map_err(::serde::de::Error::custom)?;\n",
                );
                let _ = writeln!(
                    out,
                    "                let __lb_val = {parse_fn}(&__lb_raw).map_err(::serde::de::Error::custom)?;"
                );
                let _ = writeln!(
                    out,
                    "                ::std::result::Result::Ok(Self::__LbV{idx}(__lb_val))"
                );
            }
            Some(payload) => {
                let target_ty = render_wire_field_type(payload);
                let _ = writeln!(
                    out,
                    "                let (_, __lb_val) = __lb_w.expect_payload::<{target_ty}>().map_err(::serde::de::Error::custom)?;"
                );
                let _ = writeln!(
                    out,
                    "                ::std::result::Result::Ok(Self::__LbV{idx}(__lb_val))"
                );
            }
        }
        out.push_str("            }\n");
    }
    let _ = writeln!(
        out,
        "            __lb_other => ::std::result::Result::Err(::serde::de::Error::custom(::std::format!(\"unknown enum variant '{{}}' for {}\", __lb_other))),",
        ty.name
    );
    out.push_str("        }\n    }\n}\n");

    // ToCanonicalValue
    let _ = writeln!(
        out,
        "impl ::lean_bridge_runtime::value::ToCanonicalValue for {wire_name} {{"
    );
    out.push_str(
        "    fn to_canonical_value(&self) -> ::lean_bridge_runtime::value::CanonicalValue {\n        match self {\n",
    );
    for (idx, variant) in variants.iter().enumerate() {
        match variant.has_payload() {
            false => {
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx} => ::lean_bridge_runtime::value::CanonicalValue::Enum {{ tag: {:?}.to_owned(), value: ::std::option::Option::None }},",
                    variant.name
                );
            }
            true => {
                let _ = writeln!(
                    out,
                    "            Self::__LbV{idx}(__lb_p) => ::lean_bridge_runtime::value::CanonicalValue::Enum {{ tag: {:?}.to_owned(), value: ::std::option::Option::Some(::std::boxed::Box::new(::lean_bridge_runtime::value::ToCanonicalValue::to_canonical_value(__lb_p))) }},",
                    variant.name
                );
            }
        }
    }
    out.push_str("        }\n    }\n}\n");

    // encode helper
    let _ = writeln!(
        out,
        "fn __lb_encode_{}(__lb_v: &{domain_path}) -> {wire_name} {{",
        ty.name
    );
    out.push_str("    match __lb_v {\n");
    for (idx, variant) in variants.iter().enumerate() {
        if let Some(fields) = &variant.fields {
            let ctor = format!("{domain_path}::{}", variant.name);
            let bindings = (0..fields.fields().len())
                .map(|idx| format!("__lb_f{idx}"))
                .collect::<Vec<_>>();
            let pattern = render_variant_fields(&ctor, fields, &bindings);
            let encoded = fields
                .fields()
                .iter()
                .zip(&bindings)
                .map(|(field, binding)| {
                    let expr = match &field.ty {
                        IrTypeRef::Primitive(_) => format!("*{binding}"),
                        IrTypeRef::Model(dep) => format!("__lb_encode_{dep}({binding})"),
                        ty_ref @ (IrTypeRef::Option(_)
                        | IrTypeRef::Vec { .. }
                        | IrTypeRef::String(_)) => render_encode_container(ty_ref, binding),
                    };
                    format!("{}: {expr}", field.name)
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "        {pattern} => {wire_name}::__LbV{idx}({wire_name}_V{idx} {{ {encoded} }}),"
            );
            continue;
        }
        match &variant.payload {
            None => {
                let _ = writeln!(
                    out,
                    "        {domain_path}::{} => {wire_name}::__LbV{idx},",
                    variant.name
                );
            }
            Some(IrTypeRef::Primitive(_)) => {
                let _ = writeln!(
                    out,
                    "        {domain_path}::{}(__lb_p) => {wire_name}::__LbV{idx}(*__lb_p),",
                    variant.name
                );
            }
            Some(
                ty_ref @ (IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)),
            ) => {
                let expr = render_encode_container(ty_ref, "__lb_p");
                let _ = writeln!(
                    out,
                    "        {domain_path}::{}(__lb_p) => {wire_name}::__LbV{idx}({expr}),",
                    variant.name
                );
            }
            Some(IrTypeRef::Model(dep)) => {
                let _ = writeln!(
                    out,
                    "        {domain_path}::{}(__lb_p) => {wire_name}::__LbV{idx}(__lb_encode_{dep}(__lb_p)),",
                    variant.name
                );
            }
        }
    }
    out.push_str("    }\n}\n");

    // decode helper
    let _ = writeln!(
        out,
        "fn __lb_decode_{}(__lb_w: &{wire_name}) -> ::std::result::Result<{domain_path}, ::std::string::String> {{",
        ty.name
    );
    out.push_str("    match __lb_w {\n");
    for (idx, variant) in variants.iter().enumerate() {
        if let Some(fields) = &variant.fields {
            let ctor = format!("{domain_path}::{}", variant.name);
            let decoded = fields
                .fields()
                .iter()
                .map(|field| {
                    let member = &field.name;
                    match &field.ty {
                        IrTypeRef::Primitive(_) => format!("__lb_p.{member}"),
                        IrTypeRef::Model(dep) => format!("__lb_decode_{dep}(&__lb_p.{member})?"),
                        ty_ref @ (IrTypeRef::Option(_)
                        | IrTypeRef::Vec { .. }
                        | IrTypeRef::String(_)) => {
                            render_decode_container(ty_ref, &format!("&__lb_p.{member}"))
                        }
                    }
                })
                .collect::<Vec<_>>();
            let expr = render_variant_fields(&ctor, fields, &decoded);
            let _ = writeln!(
                out,
                "        {wire_name}::__LbV{idx}(__lb_p) => ::std::result::Result::Ok({expr}),"
            );
            continue;
        }
        match &variant.payload {
            None => {
                let _ = writeln!(
                    out,
                    "        {wire_name}::__LbV{idx} => ::std::result::Result::Ok({domain_path}::{}),",
                    variant.name
                );
            }
            Some(IrTypeRef::Primitive(_)) => {
                let _ = writeln!(
                    out,
                    "        {wire_name}::__LbV{idx}(__lb_p) => ::std::result::Result::Ok({domain_path}::{}(*__lb_p)),",
                    variant.name
                );
            }
            Some(
                ty_ref @ (IrTypeRef::Option(_) | IrTypeRef::Vec { .. } | IrTypeRef::String(_)),
            ) => {
                let expr = render_decode_container(ty_ref, "__lb_p");
                let _ = writeln!(out, "        {wire_name}::__LbV{idx}(__lb_p) => ::std::result::Result::Ok({domain_path}::{}({expr})),", variant.name);
            }
            Some(IrTypeRef::Model(dep)) => {
                let _ = writeln!(
                    out,
                    "        {wire_name}::__LbV{idx}(__lb_p) => ::std::result::Result::Ok({domain_path}::{}(__lb_decode_{dep}(__lb_p)?)),",
                    variant.name
                );
            }
        }
    }
    out.push_str("    }\n}\n\n");
}

fn render_strategies(
    out: &mut String,
    ordered_types: &[&IrTypeDef],
    ranges: &BTreeMap<String, RangeSpec>,
    state_ty: &str,
    event_ty: &str,
) {
    for &ty in ordered_types {
        render_type_strategy(out, ty, ranges);
    }

    let _ = writeln!(
        out,
        "fn state_strategy() -> ::proptest::strategy::BoxedStrategy<__LbState> {{\n    __lb_strategy_{state_ty}()\n}}\n"
    );
    let _ = writeln!(
        out,
        "fn event_strategy() -> ::proptest::strategy::BoxedStrategy<__LbEvent> {{\n    __lb_strategy_{event_ty}()\n}}\n"
    );
}

fn render_type_strategy(out: &mut String, ty: &IrTypeDef, ranges: &BTreeMap<String, RangeSpec>) {
    match &ty.kind {
        IrTypeKind::Struct { fields } => {
            let _ = writeln!(
                out,
                "fn __lb_strategy_{}() -> ::proptest::strategy::BoxedStrategy<__LbModel_{}> {{",
                ty.name, ty.name
            );
            let mut field_exprs = Vec::with_capacity(fields.len());
            for field in fields {
                let range_key = format!("{}.{}", ty.name, field.name);
                let custom_range = ranges.get(&range_key).copied();
                field_exprs.push(render_type_ref_strategy(&field.ty, custom_range));
            }
            let (tuple_strat, tuple_pat) = render_tuple_strategy_and_pattern(&field_exprs, 0);
            let mut ctor_fields = String::new();
            for (idx, field) in fields.iter().enumerate() {
                if idx > 0 {
                    ctor_fields.push_str(", ");
                }
                let _ = write!(ctor_fields, "{}: __lb_f{idx}", field.name);
            }
            let _ = writeln!(
                out,
                "    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Strategy::prop_map(\n        {tuple_strat},\n        |{tuple_pat}| __LbModel_{} {{ {ctor_fields} }}\n    ))",
                ty.name
            );
            out.push_str("}\n\n");
        }
        IrTypeKind::Enum { variants } => {
            let _ = writeln!(
                out,
                "fn __lb_strategy_{}() -> ::proptest::strategy::BoxedStrategy<__LbModel_{}> {{",
                ty.name, ty.name
            );
            if variants.len() == 1 {
                let single = render_variant_strategy(ty.name.as_str(), &variants[0]);
                let _ = writeln!(out, "    {single}");
            } else {
                out.push_str("    let __lb_variants: ::std::vec::Vec<::proptest::strategy::BoxedStrategy<__LbModel_");
                out.push_str(&ty.name);
                out.push_str(">> = ::std::vec![\n");
                for variant in variants {
                    let v_expr = render_variant_strategy(ty.name.as_str(), variant);
                    let _ = writeln!(out, "        {v_expr},");
                }
                out.push_str("    ];\n");
                out.push_str("    ::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new(__lb_variants))\n");
            }
            out.push_str("}\n\n");
        }
    }
}

fn render_variant_fields(
    ctor: &str,
    fields: &crate::ir::IrVariantFields,
    values: &[String],
) -> String {
    match fields {
        crate::ir::IrVariantFields::Tuple(_) => format!("{ctor}({})", values.join(", ")),
        crate::ir::IrVariantFields::Named(fields) => {
            let members = fields
                .iter()
                .zip(values)
                .map(|(field, value)| format!("{}: {value}", field.name))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{ctor} {{ {members} }}")
        }
    }
}

fn render_variant_strategy(enum_name: &str, variant: &crate::ir::IrEnumVariant) -> String {
    if let Some(fields) = &variant.fields {
        let strategies = fields
            .fields()
            .iter()
            .map(|field| render_type_ref_strategy(&field.ty, None))
            .collect::<Vec<_>>();
        let (tuple_strategy, tuple_pattern) = render_tuple_strategy_and_pattern(&strategies, 0);
        let bindings = (0..strategies.len())
            .map(|idx| format!("__lb_f{idx}"))
            .collect::<Vec<_>>();
        let ctor = format!("__LbModel_{enum_name}::{}", variant.name);
        let constructor = render_variant_fields(&ctor, fields, &bindings);
        return format!(
            "::proptest::strategy::Strategy::boxed(::proptest::strategy::Strategy::prop_map({tuple_strategy}, |{tuple_pattern}| {constructor}))"
        );
    }
    match &variant.payload {
        None => format!(
            "::proptest::strategy::Strategy::boxed(::proptest::strategy::Just(__LbModel_{enum_name}::{}))",
            variant.name
        ),
        Some(payload) => {
            let p_strat = render_type_ref_strategy(payload, None);
            format!(
                "::proptest::strategy::Strategy::boxed(::proptest::strategy::Strategy::prop_map({p_strat}, __LbModel_{enum_name}::{}))",
                variant.name
            )
        }
    }
}

fn render_type_ref_strategy(ty_ref: &IrTypeRef, custom_range: Option<RangeSpec>) -> String {
    match ty_ref {
        IrTypeRef::Primitive(prim) => render_primitive_strategy(*prim, custom_range),
        IrTypeRef::Vec { max_len, element } => format!(
            "::lean_bridge_runtime::collections::vec_strategy({}, {max_len})",
            render_type_ref_strategy(element, None)
        ),
        IrTypeRef::String(max) => {
            format!("::lean_bridge_runtime::collections::string_strategy({max})")
        }
        IrTypeRef::Option(inner) => format!(
            "::proptest::strategy::Strategy::boxed(::proptest::option::of({}))",
            render_type_ref_strategy(inner, None)
        ),
        IrTypeRef::Model(name) => format!("__lb_strategy_{name}()"),
    }
}

fn render_primitive_strategy(prim: IrPrimitive, custom_range: Option<RangeSpec>) -> String {
    if prim == IrPrimitive::Bool {
        return "::proptest::strategy::Strategy::boxed(::proptest::bool::ANY)".to_owned();
    }

    let suffix = prim.rust_name();
    if let Some((min, max)) = prim.signed_bounds() {
        let boundaries = signed_boundaries(min, max)
            .iter()
            .map(|n| format!("{n}{suffix}"))
            .collect::<Vec<_>>();
        return render_weighted_integer_strategy(
            &format!("::proptest::num::{suffix}::ANY"),
            &boundaries,
        );
    }

    let max_allowed = prim.max_uint_value().expect("integer primitive");
    let (min, max) = match custom_range {
        Some(r) => (r.min, r.max),
        None => (0, max_allowed),
    };

    if min == max {
        return format!(
            "::proptest::strategy::Strategy::boxed(::proptest::strategy::Just({min}{suffix}))"
        );
    }

    let boundaries = collect_uint_boundaries(prim, min, max);
    let boundary_lits: Vec<String> = boundaries.iter().map(|b| format!("{b}{suffix}")).collect();
    let uniform_strat = if min == 0 && max == max_allowed {
        format!("::proptest::num::{suffix}::ANY")
    } else {
        format!("{min}{suffix}..={max}{suffix}")
    };
    render_weighted_integer_strategy(&uniform_strat, &boundary_lits)
}

fn render_weighted_integer_strategy(uniform: &str, boundaries: &[String]) -> String {
    let boundary_strat = format!(
        "::proptest::strategy::Strategy::boxed(::proptest::sample::select(::std::vec![{}]))",
        boundaries.join(", ")
    );
    let uniform_strat = format!("::proptest::strategy::Strategy::boxed({uniform})");

    format!(
        "::proptest::strategy::Strategy::boxed(::proptest::strategy::Union::new_weighted(::std::vec![(3u32, {uniform_strat}), (1u32, {boundary_strat})]))"
    )
}

fn signed_boundaries(min: i64, max: i64) -> [i64; 7] {
    [min, min + 1, -1, 0, 1, max - 1, max]
}

fn collect_uint_boundaries(prim: IrPrimitive, min: u64, max: u64) -> Vec<u64> {
    let mut pts = BTreeSet::new();
    let mut push_in_range = |v: u64| {
        if (min..=max).contains(&v) {
            pts.insert(v);
        }
    };

    push_in_range(min);
    if let Some(v) = min.checked_add(1) {
        push_in_range(v);
    }
    if let Some(v) = max.checked_sub(1) {
        push_in_range(v);
    }
    push_in_range(max);

    for &common in &[0u64, 1, 255, 256, 65_535, 65_536] {
        push_in_range(common);
    }

    if prim == IrPrimitive::U64 {
        const JS_SAFE_INT: u64 = 1u64 << 53;
        for v in [JS_SAFE_INT - 1, JS_SAFE_INT, JS_SAFE_INT + 1] {
            push_in_range(v);
        }
    }

    pts.into_iter().collect()
}

/// Builds balanced nested tuples with <= 10 elements per level so arbitrary struct sizes compile cleanly.
fn render_tuple_strategy_and_pattern(exprs: &[String], var_offset: usize) -> (String, String) {
    if exprs.len() == 1 {
        return (exprs[0].clone(), format!("__lb_f{var_offset}"));
    }
    if exprs.len() <= 10 {
        let pat_vars: Vec<String> = (0..exprs.len())
            .map(|i| format!("__lb_f{}", var_offset + i))
            .collect();
        return (
            format!("({})", exprs.join(", ")),
            format!("({})", pat_vars.join(", ")),
        );
    }
    let chunk_size = exprs.len().div_ceil(10);
    let mut sub_strats = Vec::new();
    let mut sub_pats = Vec::new();
    let mut offset = var_offset;
    for chunk in exprs.chunks(chunk_size) {
        let (s, p) = render_tuple_strategy_and_pattern(chunk, offset);
        sub_strats.push(s);
        sub_pats.push(p);
        offset += chunk.len();
    }
    (
        format!("({})", sub_strats.join(", ")),
        format!("({})", sub_pats.join(", ")),
    )
}

fn collect_reachable_types<'a>(
    type_map: &BTreeMap<&'a str, &'a IrTypeDef>,
    roots: &[&'a str],
) -> BTreeSet<&'a str> {
    let mut visited = BTreeSet::new();
    let mut stack: Vec<&str> = roots.to_vec();
    while let Some(name) = stack.pop() {
        if !visited.insert(name) {
            continue;
        }
        if let Some(ty) = type_map.get(name) {
            stack.extend(ty.type_refs().filter_map(IrTypeRef::model_name));
        }
    }
    visited
}

fn render_enumerators(
    out: &mut String,
    ordered_types: &[&IrTypeDef],
    type_map: &BTreeMap<&str, &IrTypeDef>,
    ranges: &BTreeMap<String, RangeSpec>,
    state_ty: &str,
    event_ty: &str,
) {
    let reachable = collect_reachable_types(type_map, &[state_ty, event_ty]);
    for &ty in ordered_types {
        if !reachable.contains(ty.name.as_str()) {
            continue;
        }
        let model_ty = format!("__LbModel_{}", ty.name);
        let _ = writeln!(
            out,
            "fn __lb_enum_{}() -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = {model_ty}>> {{",
            ty.name
        );
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                let iterators = fields
                    .iter()
                    .map(|field| {
                        let custom_range =
                            ranges.get(&format!("{}.{}", ty.name, field.name)).copied();
                        render_type_ref_enum_expr(&field.ty, custom_range)
                    })
                    .collect::<Vec<_>>();
                let ctor_fields = fields
                    .iter()
                    .zip(enum_product_arguments(fields.len()))
                    .map(|(field, arg)| format!("{}: {arg}", field.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let ctor = format!("{model_ty} {{ {ctor_fields} }}");
                let body = render_enum_product_level(&iterators, &ctor, &model_ty, 0);
                let _ = writeln!(out, "    {body}");
            }
            IrTypeKind::Enum { variants } => {
                let n = variants.len();
                let _ = writeln!(
                    out,
                    "    ::std::boxed::Box::new((0usize..{n}).flat_map(|__lb_idx| -> ::std::boxed::Box<dyn ::std::iter::Iterator<Item = {model_ty}>> {{"
                );
                out.push_str("        match __lb_idx {\n");
                for (idx, variant) in variants.iter().enumerate() {
                    if let Some(fields) = &variant.fields {
                        let iterators = fields
                            .fields()
                            .iter()
                            .map(|field| render_type_ref_enum_expr(&field.ty, None))
                            .collect::<Vec<_>>();
                        let ctor_path = format!("{model_ty}::{}", variant.name);
                        let ctor = render_variant_fields(
                            &ctor_path,
                            fields,
                            &enum_product_arguments(iterators.len()),
                        );
                        let product = render_enum_product_level(&iterators, &ctor, &model_ty, 0);
                        let _ = writeln!(out, "            {idx} => {product},");
                        continue;
                    }
                    match &variant.payload {
                        None => {
                            let _ = writeln!(
                                out,
                                "            {idx} => ::std::boxed::Box::new(::std::iter::once({model_ty}::{})),",
                                variant.name
                            );
                        }
                        Some(payload) => {
                            let p_enum = render_type_ref_enum_expr(payload, None);
                            let _ = writeln!(
                                out,
                                "            {idx} => ::std::boxed::Box::new({p_enum}.map({model_ty}::{})),",
                                variant.name
                            );
                        }
                    }
                }
                out.push_str("            _ => ::std::unreachable!(),\n        }\n    }))\n");
            }
        }
        out.push_str("}\n\n");
    }
}

fn render_type_ref_enum_expr(ty_ref: &IrTypeRef, custom_range: Option<RangeSpec>) -> String {
    match ty_ref {
        IrTypeRef::Primitive(IrPrimitive::Bool) => {
            "::std::boxed::Box::new([false, true].into_iter())".to_owned()
        }
        IrTypeRef::Vec { .. } | IrTypeRef::String(_) => {
            "::std::boxed::Box::new(::std::iter::empty())".to_owned()
        }
        IrTypeRef::Option(inner) => {
            let inner = render_type_ref_enum_expr(inner, None);
            format!("::std::boxed::Box::new(::std::iter::once(::std::option::Option::None).chain({inner}.map(::std::option::Option::Some)))")
        }
        IrTypeRef::Primitive(prim) if prim.signed_bounds().is_some() => {
            let suffix = prim.rust_name();
            format!("::std::boxed::Box::new(::std::primitive::{suffix}::MIN..=::std::primitive::{suffix}::MAX)")
        }
        IrTypeRef::Primitive(prim) => {
            let suffix = prim.rust_name();
            let max_allowed = prim.max_uint_value().expect("integer primitive");
            let (min, max) = match custom_range {
                Some(r) => (r.min, r.max),
                None => (0, max_allowed),
            };
            format!("::std::boxed::Box::new({min}{suffix}..={max}{suffix})")
        }
        IrTypeRef::Model(name) => format!("__lb_enum_{name}()"),
    }
}

fn enum_product_arguments(len: usize) -> Vec<String> {
    (0..len)
        .map(|idx| {
            if idx + 1 == len {
                format!("__lb_f{idx}")
            } else {
                format!("::std::clone::Clone::clone(&__lb_f{idx})")
            }
        })
        .collect()
}

fn render_enum_product_level(
    iterators: &[String],
    ctor: &str,
    model_ty: &str,
    idx: usize,
) -> String {
    let iter_expr = &iterators[idx];

    let mut clones = String::new();
    for j in 0..idx {
        let _ = write!(
            clones,
            "let __lb_f{j} = ::std::clone::Clone::clone(&__lb_f{j}); "
        );
    }

    if idx + 1 == iterators.len() {
        format!(
            "::std::boxed::Box::new({{{clones}{iter_expr}.map(move |__lb_f{idx}| {ctor})}}) as ::std::boxed::Box<dyn ::std::iter::Iterator<Item = {model_ty}>>"
        )
    } else {
        let inner = render_enum_product_level(iterators, ctor, model_ty, idx + 1);
        format!(
            "::std::boxed::Box::new({{{clones}{iter_expr}.flat_map(move |__lb_f{idx}| {inner})}}) as ::std::boxed::Box<dyn ::std::iter::Iterator<Item = {model_ty}>>"
        )
    }
}

fn render_coverage_spec_fn(out: &mut String, spec: &CoverageSpec) {
    let state_schema_expr = match &spec.state_schema {
        Some(s) => format!(
            "::std::option::Option::Some({})",
            render_domain_schema_expr(s)
        ),
        None => "::std::option::Option::None".to_owned(),
    };
    let event_schema_expr = match &spec.event_schema {
        Some(s) => format!(
            "::std::option::Option::Some({})",
            render_domain_schema_expr(s)
        ),
        None => "::std::option::Option::None".to_owned(),
    };
    let state_space_expr = match spec.configured_state_space {
        Some(n) => format!("::std::option::Option::Some({n}u128)"),
        None => "::std::option::Option::None".to_owned(),
    };
    let event_space_expr = match spec.configured_event_space {
        Some(n) => format!("::std::option::Option::Some({n}u128)"),
        None => "::std::option::Option::None".to_owned(),
    };
    let input_space_expr = match spec.configured_input_space {
        Some(n) => format!("::std::option::Option::Some({n}u128)"),
        None => "::std::option::Option::None".to_owned(),
    };
    let event_tags_expr: Vec<String> = spec
        .event_tags
        .iter()
        .map(|t| format!("{t:?}.to_owned()"))
        .collect();
    let error_tags_expr: Vec<String> = spec
        .error_tags
        .iter()
        .map(|t| format!("{t:?}.to_owned()"))
        .collect();
    let err_struct_expr = match &spec.error_struct_name {
        Some(s) => format!("::std::option::Option::Some({s:?}.to_owned())"),
        None => "::std::option::Option::None".to_owned(),
    };
    let unbounded_expr: Vec<String> = spec
        .unbounded_fields
        .iter()
        .map(|f| format!("{f:?}.to_owned()"))
        .collect();

    out.push_str(
        "fn __lb_coverage_spec(\n    requested_mode: ::lean_bridge_runtime::coverage::VerificationMode,\n    exhaustive_threshold: ::std::primitive::u64,\n) -> ::lean_bridge_runtime::coverage::CoverageSpec {\n",
    );
    out.push_str("    let mut configured_ranges = ::std::collections::BTreeMap::new();\n");
    for (k, (min, max)) in &spec.configured_ranges {
        let _ = writeln!(
            out,
            "    configured_ranges.insert({k:?}.to_owned(), ({min}u64, {max}u64));"
        );
    }
    let _ = writeln!(
        out,
        "    ::lean_bridge_runtime::coverage::CoverageSpec {{\n        requested_mode,\n        exhaustive_threshold,\n        event_tags: ::std::vec![{}],\n        error_tags: ::std::vec![{}],\n        error_struct_name: {err_struct_expr},\n        state_type_name: {:?}.to_owned(),\n        state_schema: {state_schema_expr},\n        event_schema: {event_schema_expr},\n        configured_state_space: {state_space_expr},\n        configured_event_space: {event_space_expr},\n        configured_input_space: {input_space_expr},\n        configured_ranges,\n        unbounded_fields: ::std::vec![{}],\n    }}\n}}\n\n",
        event_tags_expr.join(", "),
        error_tags_expr.join(", "),
        spec.state_type_name,
        unbounded_expr.join(", "),
    );
}

fn render_domain_schema_expr(schema: &DomainSchema) -> String {
    match schema {
        DomainSchema::Bool => "::lean_bridge_runtime::coverage::DomainSchema::Bool".to_owned(),
        DomainSchema::Uint {
            min,
            max,
            boundaries,
        } => {
            let b_lits: Vec<String> = boundaries.iter().map(|b| format!("{b}u64")).collect();
            format!(
                "::lean_bridge_runtime::coverage::DomainSchema::Uint {{ min: {min}u64, max: {max}u64, boundaries: ::std::vec![{}] }}",
                b_lits.join(", ")
            )
        }
        DomainSchema::Int {
            min,
            max,
            boundaries,
        } => {
            let boundaries: Vec<String> = boundaries.iter().map(|n| format!("{n}i64")).collect();
            format!(
                "::lean_bridge_runtime::coverage::DomainSchema::Int {{ min: {min}i64, max: {max}i64, boundaries: ::std::vec![{}] }}",
                boundaries.join(", ")
            )
        }
        DomainSchema::BoundedString { max_bytes } => format!("::lean_bridge_runtime::coverage::DomainSchema::BoundedString {{ max_bytes: {max_bytes} }}"),
        DomainSchema::BoundedVec { max_len, element } => {
            let element = render_domain_schema_expr(element);
            format!("::lean_bridge_runtime::coverage::DomainSchema::BoundedVec {{ max_len: {max_len}, element: ::std::boxed::Box::new({element}) }}")
        }
        DomainSchema::Struct { fields } => {
            let f_exprs: Vec<String> = fields
                .iter()
                .map(|(k, sub)| format!("({k:?}.to_owned(), {})", render_domain_schema_expr(sub)))
                .collect();
            format!(
                "::lean_bridge_runtime::coverage::DomainSchema::Struct {{ fields: ::std::vec![{}] }}",
                f_exprs.join(", ")
            )
        }
        DomainSchema::Enum { variants } => {
            let v_exprs: Vec<String> = variants
                .iter()
                .map(|(tag, opt_sub)| match opt_sub {
                    None => format!("({tag:?}.to_owned(), ::std::option::Option::None)"),
                    Some(sub) => format!(
                        "({tag:?}.to_owned(), ::std::option::Option::Some({}))",
                        render_domain_schema_expr(sub)
                    ),
                })
                .collect();
            format!(
                "::lean_bridge_runtime::coverage::DomainSchema::Enum {{ variants: ::std::vec![{}] }}",
                v_exprs.join(", ")
            )
        }
    }
}

fn render_conformance_test(
    out: &mut String,
    event_tags: &[&str],
    state_ty: &str,
    event_ty: &str,
    state_generator: Option<&str>,
    trace: Option<TraceConfig>,
) {
    let tags_literal: Vec<String> = event_tags
        .iter()
        .map(|t| format!("{t:?}.to_owned()"))
        .collect();

    out.push_str(
        r#"fn __lb_opt_env_utf8(name: &str) -> ::std::option::Option<::std::string::String> {
    match ::std::env::var(name) {
        ::std::result::Result::Ok(raw) => ::std::option::Option::Some(raw),
        ::std::result::Result::Err(::std::env::VarError::NotPresent) => ::std::option::Option::None,
        ::std::result::Result::Err(::std::env::VarError::NotUnicode(_)) => {
            panic!("[lean-bridge exit=4] non-UTF-8 environment variable for {name}");
        }
    }
}

fn __lb_opt_env_path(name: &str) -> ::std::option::Option<::std::path::PathBuf> {
    let raw = ::std::env::var_os(name)?;
    if raw.is_empty() {
        panic!("[lean-bridge exit=4] empty path override for {name} is not allowed");
    }
    ::std::option::Option::Some(::std::path::PathBuf::from(raw))
}

fn __lb_parse_opt_u32(name: &str) -> ::std::option::Option<::std::primitive::u32> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u32_str(&raw) {
        ::std::result::Result::Ok(v) => ::std::option::Option::Some(v),
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_parse_opt_pos_u64(name: &str) -> ::std::option::Option<::std::primitive::u64> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u64_str(&raw) {
        ::std::result::Result::Ok(v) if v > 0 => ::std::option::Option::Some(v),
        ::std::result::Result::Ok(_) => {
            panic!("[lean-bridge exit=4] invalid {name}='0': must be > 0");
        }
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_parse_opt_u64(name: &str) -> ::std::option::Option<::std::primitive::u64> {
    let raw = __lb_opt_env_utf8(name)?;
    match ::lean_bridge_runtime::strict_json::parse_u64_str(&raw) {
        ::std::result::Result::Ok(v) => ::std::option::Option::Some(v),
        ::std::result::Result::Err(err) => {
            panic!("[lean-bridge exit=4] invalid {name}='{raw}': {err}");
        }
    }
}

fn __lb_write_exit6_completion(
    artifact_dir: &::std::path::Path,
    run_id: &str,
    seed: ::std::primitive::u64,
    base: ::std::option::Option<&::lean_bridge_runtime::record::CompletionRecord>,
) {
    let record = match base {
        ::std::option::Option::Some(prev) => ::lean_bridge_runtime::record::CompletionRecord {
            schema_version: prev.schema_version,
            target_id: prev.target_id.clone(),
            run_id: prev.run_id.clone(),
            ir_digest: prev.ir_digest.clone(),
            exit_code: ::lean_bridge_runtime::oracle::ExitCode::RuntimeOrIpcError.as_i32(),
            passed: false,
            fixture_cases_executed: prev.fixture_cases_executed,
            random_valid_cases_executed: prev.random_valid_cases_executed,
            random_rejected_cases: prev.random_rejected_cases,
            exhaustive_valid_cases_executed: prev.exhaustive_valid_cases_executed,
            exhaustive_rejected_cases: prev.exhaustive_rejected_cases,
            event_counts: prev.event_counts.clone(),
            result_counts: prev.result_counts.clone(),
            duration_ms: prev.duration_ms,
            seed: prev.seed,
            rng_algorithm: prev.rng_algorithm.clone(),
            failure_code: ::std::option::Option::None,
            case_file: ::std::option::Option::None,
            coverage: ::std::option::Option::None,
        },
        ::std::option::Option::None => ::lean_bridge_runtime::record::CompletionRecord {
            schema_version: ::lean_bridge_runtime::record::RECORD_SCHEMA_VERSION,
            target_id: __LB_TARGET_ID.to_owned(),
            run_id: run_id.to_owned(),
            ir_digest: __LB_IR_DIGEST.to_owned(),
            exit_code: ::lean_bridge_runtime::oracle::ExitCode::RuntimeOrIpcError.as_i32(),
            passed: false,
            fixture_cases_executed: 0,
            random_valid_cases_executed: 0,
            random_rejected_cases: 0,
            exhaustive_valid_cases_executed: 0,
            exhaustive_rejected_cases: 0,
            event_counts: ::std::collections::BTreeMap::new(),
            result_counts: ::lean_bridge_runtime::record::ResultCounts::default(),
            duration_ms: 0,
            seed,
            rng_algorithm: "ChaCha".to_owned(),
            failure_code: ::std::option::Option::None,
            case_file: ::std::option::Option::None,
            coverage: ::std::option::Option::None,
        },
    };
    if let ::std::result::Result::Ok(path) =
        ::lean_bridge_runtime::record::completion_json_path(artifact_dir, run_id)
    {
        let _ = ::lean_bridge_runtime::record::write_json_atomic(&path, &record);
    }
}

#[test]
fn lean_bridge_conformance() {
    let oracle_bin = match ::std::env::var_os("LEAN_BRIDGE_ORACLE_BIN") {
        ::std::option::Option::Some(v) if !v.is_empty() => ::std::path::PathBuf::from(v),
        _ => {
            panic!(
                "[lean-bridge exit=6] LEAN_BRIDGE_ORACLE_BIN is not set.\n\
                 Generated conformance tests require a Lean oracle process.\n\
                 Run `lean-bridge verify` to execute them, or exclude this test during plain `cargo test` (for example: `cargo test -- --skip lean_bridge_conformance`)."
            );
        }
    };

    let run_id = __lb_opt_env_utf8("LEAN_BRIDGE_RUN_ID")
        .unwrap_or_else(|| "manual".to_owned());
    if let ::std::result::Result::Err(err) =
        ::lean_bridge_runtime::record::validate_safe_artifact_id("run_id", &run_id)
    {
        panic!("[lean-bridge exit=4] invalid LEAN_BRIDGE_RUN_ID: {err}");
    }

    let proptest_cases = __lb_parse_opt_u32("LEAN_BRIDGE_PROPTEST_CASES")
        .unwrap_or(__LB_PROPTEST_CASES);
    let max_rejects = __lb_parse_opt_u32("LEAN_BRIDGE_MAX_REJECTS")
        .unwrap_or(__LB_MAX_REJECTS);
    let max_shrink_iters = __lb_parse_opt_u32("LEAN_BRIDGE_MAX_SHRINK_ITERS")
        .unwrap_or(__LB_MAX_SHRINK_ITERS);
    let seed = __lb_parse_opt_u64("LEAN_BRIDGE_SEED").unwrap_or(__LB_SEED);
    let oracle_timeout_ms = __lb_parse_opt_pos_u64("LEAN_BRIDGE_ORACLE_TIMEOUT_MS")
        .unwrap_or(__LB_ORACLE_TIMEOUT_MS);
    let test_timeout_ms = __lb_parse_opt_pos_u64("LEAN_BRIDGE_TEST_TIMEOUT_MS")
        .unwrap_or(__LB_TEST_TIMEOUT_MS);
    let verification_mode = match __lb_opt_env_utf8("LEAN_BRIDGE_VERIFICATION_MODE") {
        ::std::option::Option::Some(raw) => {
            match ::lean_bridge_runtime::coverage::VerificationMode::parse_str(&raw) {
                ::std::result::Result::Ok(m) => m,
                ::std::result::Result::Err(err) => {
                    panic!("[lean-bridge exit=4] invalid LEAN_BRIDGE_VERIFICATION_MODE='{raw}': {err}");
                }
            }
        }
        ::std::option::Option::None => {
            match ::lean_bridge_runtime::coverage::VerificationMode::parse_str(__LB_VERIFICATION_MODE) {
                ::std::result::Result::Ok(m) => m,
                ::std::result::Result::Err(err) => {
                    panic!("[lean-bridge exit=4] invalid __LB_VERIFICATION_MODE: {err}");
                }
            }
        }
    };
    let exhaustive_threshold = __lb_parse_opt_pos_u64("LEAN_BRIDGE_EXHAUSTIVE_THRESHOLD")
        .unwrap_or(__LB_EXHAUSTIVE_THRESHOLD);
    let replay_file = __lb_opt_env_path("LEAN_BRIDGE_REPLAY_FILE");

    let base_dir = match __lb_opt_env_path("LEAN_BRIDGE_BASE_DIR") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => {
            let manifest_dir = ::std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            if __LB_BASE_OFFSET.is_empty() {
                manifest_dir
            } else {
                manifest_dir.join(__LB_BASE_OFFSET)
            }
        }
    };

    let cases_path = match __lb_opt_env_path("LEAN_BRIDGE_CASES_FILE") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => base_dir.join(__LB_CASES_REL_PATH),
    };
    let artifact_dir = match __lb_opt_env_path("LEAN_BRIDGE_ARTIFACT_DIR") {
        ::std::option::Option::Some(v) => v,
        ::std::option::Option::None => base_dir.join("target/lean-bridge"),
    };

    let mut oracle_cfg = ::lean_bridge_runtime::oracle::OracleConfig::new(
        oracle_bin,
        __LB_TARGET_ID,
        __LB_IR_DIGEST,
    );
    oracle_cfg.timeout = ::std::time::Duration::from_millis(oracle_timeout_ms);
    oracle_cfg.test_timeout = ::std::time::Duration::from_millis(test_timeout_ms);
    if let ::std::option::Option::Some(cwd) = __lb_opt_env_path("LEAN_BRIDGE_ORACLE_CWD") {
        oracle_cfg.cwd = ::std::option::Option::Some(cwd);
    }

    let mut oracle = match ::lean_bridge_runtime::oracle::OracleClient::spawn(oracle_cfg) {
        ::std::result::Result::Ok(client) => client,
        ::std::result::Result::Err(err) => {
            __lb_write_exit6_completion(&artifact_dir, &run_id, seed, ::std::option::Option::None);
            panic!("[lean-bridge exit=6] failed to start Lean oracle: {err}");
        }
    };

    let mut dep_versions = ::std::collections::BTreeMap::new();
    dep_versions.insert(
        env!("CARGO_PKG_NAME").to_owned(),
        env!("CARGO_PKG_VERSION").to_owned(),
    );
    if let ::std::result::Result::Ok(v) = ::std::env::var("LEAN_BRIDGE_PROPTEST_VERSION") {
        if !v.trim().is_empty() {
            dep_versions.insert("proptest".to_owned(), v);
        }
    }
    if let ::std::result::Result::Ok(v) = ::std::env::var("LEAN_BRIDGE_LEAN_VERSION") {
        if !v.trim().is_empty() {
            dep_versions.insert("lean".to_owned(), v);
        }
    }

    let report = match replay_file {
        ::std::option::Option::Some(replay_path) => {
            let mut replay_cfg = ::lean_bridge_runtime::harness::ReplayConfig::new(
                __LB_TARGET_ID,
                &run_id,
                __LB_IR_DIGEST,
                replay_path,
            );
            replay_cfg.fallback_seed = seed;
            replay_cfg.artifact_dir = artifact_dir.clone();
            replay_cfg.dependency_versions = dep_versions;
"#,
    );
    let replay_fn = if trace.is_some() {
        "run_replay_with_traces"
    } else {
        "run_replay"
    };
    let _ = writeln!(
        out,
        "            ::lean_bridge_runtime::harness::{replay_fn}("
    );
    out.push_str(
        r#"                &replay_cfg,
                &__LbCodec,
                &mut oracle,
                __lb_transition,
            )
        }
        ::std::option::Option::None => {
            let mut harness_cfg = ::lean_bridge_runtime::harness::HarnessConfig::new(
                __LB_TARGET_ID,
                &run_id,
                __LB_IR_DIGEST,
                cases_path,
            );
"#,
    );
    let _ = writeln!(
        out,
        "            harness_cfg.required_event_tags = ::std::vec![{}];",
        tags_literal.join(", ")
    );
    out.push_str(
        r#"            harness_cfg.proptest_cases = proptest_cases;
            harness_cfg.max_rejects = max_rejects;
            harness_cfg.max_shrink_iters = max_shrink_iters;
            harness_cfg.seed = seed;
            harness_cfg.artifact_dir = artifact_dir.clone();
            harness_cfg.dependency_versions = dep_versions;
"#,
    );
    if let Some(trace) = trace {
        use lean_bridge_runtime::record::TraceErrorPolicy;
        let policy = match trace.on_error {
            TraceErrorPolicy::KeepState => "KeepState",
            TraceErrorPolicy::Stop => "Stop",
        };
        let state = state_generator.map_or_else(
            || "state_strategy()".to_owned(),
            |path| format!("::proptest::strategy::Strategy::boxed({path}())"),
        );
        let _ = writeln!(
            out,
            r#"            let strategy = ({state}, ::proptest::collection::vec(event_strategy(), 1..={}));
            ::lean_bridge_runtime::harness::run_harness_with_traces(
                &harness_cfg,
                &__LbCodec,
                &mut oracle,
                strategy,
                __lb_transition,
                ::lean_bridge_runtime::record::TraceErrorPolicy::{policy},"#,
            trace.max_events
        );
    } else {
        out.push_str(
            r#"            harness_cfg.coverage_spec = ::std::option::Option::Some(
                __lb_coverage_spec(verification_mode, exhaustive_threshold),
            );

"#,
        );
        if let Some(state_generator) = state_generator {
            let _ = writeln!(
                out,
                r#"            let state = if matches!(
                harness_cfg.coverage_spec.as_ref().map(|spec| spec.resolve_execution_mode()),
                Some(Ok((::lean_bridge_runtime::coverage::ExecutionMode::Random, _)))
            ) {{
                ::proptest::strategy::Strategy::boxed({state_generator}())
            }} else {{
                state_strategy()
            }};
            let strategy = (state, event_strategy());"#
            );
        } else {
            out.push_str("            let strategy = (state_strategy(), event_strategy());\n");
        }
        out.push_str(
            r#"            ::lean_bridge_runtime::harness::run_harness_with_enumerator(
                &harness_cfg,
                &__LbCodec,
                &mut oracle,
                strategy,
"#,
        );
        let _ = writeln!(
        out,
        "                || __lb_enum_{state_ty}(),\n                || __lb_enum_{event_ty}(),\n                __lb_transition,"
    );
    }
    out.push_str(
        r#"            )
        }
    };

    if report.exit_code != ::lean_bridge_runtime::oracle::ExitCode::Success {
        let _ = oracle.shutdown();
        panic!(
            "[lean-bridge exit={}] {}",
            report.exit_code.as_i32(),
            report.diagnostic
        );
    }

    if let ::std::result::Result::Err(err) = oracle.shutdown() {
        __lb_write_exit6_completion(
            &artifact_dir,
            &run_id,
            seed,
            report.completion.as_ref(),
        );
        panic!("[lean-bridge exit=6] oracle shutdown failed after test run: {err}");
    }
}
"#,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{GenerationConfig, ProjectConfig, TargetConfig, VerificationConfig};
    use crate::ir::{
        IrEnumVariant, IrMappingRules, IrStructField, IrTransition, IR_SCHEMA_VERSION,
    };

    fn sample_digest() -> String {
        "a".repeat(64)
    }

    fn sample_config() -> Config {
        Config {
            schema_version: 1,
            project: ProjectConfig {
                rust_manifest: "Cargo.toml".to_owned(),
                lean_dir: "spec".to_owned(),
                generated_tests_path: "tests/lean_bridge_generated.rs".to_owned(),
            },
            target: TargetConfig {
                id: "Counter".to_owned(),
                source: "src/counter.rs".to_owned(),
                module: "counter".to_owned(),
                transition: "step".to_owned(),
                cases_file: "cases/counter.jsonl".to_owned(),
            },
            generation: GenerationConfig::default(),
            verification: VerificationConfig::default(),
        }
    }

    fn sample_ir() -> IrDocument {
        IrDocument {
            ir_version: IR_SCHEMA_VERSION,
            target_id: "Counter".to_owned(),
            crate_name: "counter_demo".to_owned(),
            module_path: "counter_demo::counter".to_owned(),
            source_rel_path: "src/counter.rs".to_owned(),
            mapping_rules: IrMappingRules::mvp_v1(),
            types: vec![
                IrTypeDef {
                    name: "State".to_owned(),
                    kind: IrTypeKind::Struct {
                        fields: vec![IrStructField {
                            name: "count".to_owned(),
                            ty: IrTypeRef::Primitive(IrPrimitive::U8),
                        }],
                    },
                },
                IrTypeDef {
                    name: "Event".to_owned(),
                    kind: IrTypeKind::Enum {
                        variants: vec![
                            IrEnumVariant {
                                name: "Inc".to_owned(),
                                payload: None,
                                fields: None,
                            },
                            IrEnumVariant {
                                name: "Dec".to_owned(),
                                payload: None,
                                fields: None,
                            },
                        ],
                    },
                },
                IrTypeDef {
                    name: "Error".to_owned(),
                    kind: IrTypeKind::Enum {
                        variants: vec![
                            IrEnumVariant {
                                name: "Full".to_owned(),
                                payload: None,
                                fields: None,
                            },
                            IrEnumVariant {
                                name: "Empty".to_owned(),
                                payload: None,
                                fields: None,
                            },
                        ],
                    },
                },
            ],
            transition: IrTransition {
                name: "step".to_owned(),
                state_type: "State".to_owned(),
                event_type: "Event".to_owned(),
                error_type: "Error".to_owned(),
            },
        }
    }

    #[test]
    fn generates_deterministic_rust_file_with_relative_offset_and_bounds() {
        let ir = sample_ir();
        let mut cfg = sample_config();
        cfg.project.rust_manifest = "crates/sub/Cargo.toml".to_owned();
        cfg.generation
            .ranges
            .insert("State.count".to_owned(), RangeSpec { min: 0, max: 3 });

        let generated = generate_rust_test_file(&ir, &sample_digest(), &cfg).unwrap();
        let src = String::from_utf8(generated.content).unwrap();

        assert!(
            src.starts_with("// @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=")
        );
        assert!(src.contains("const __LB_BASE_OFFSET: &str = \"../..\";"));
        assert!(src.contains("const __LB_CASES_REL_PATH: &str = \"cases/counter.jsonl\";"));
        assert!(src.contains("let _: fn(__LbState, __LbEvent) -> ::std::result::Result<__LbState, __LbError> = __lb_transition;"));
        assert!(src.contains("::proptest::strategy::Union::new(__lb_variants)"));
        assert!(src.contains("0u8..=3u8"));
        assert!(src.contains("::proptest::sample::select(::std::vec![0u8, 1u8, 2u8, 3u8])"));
        assert!(src.contains("LEAN_BRIDGE_REPLAY_FILE"));
        assert!(src.contains("::lean_bridge_runtime::harness::run_replay"));
        assert!(!src.contains("/Volumes/"));
    }

    #[test]
    fn handles_singleton_ranges_u64_safe_int_boundaries_and_large_struct_trees() {
        let mut ir = sample_ir();
        let many_fields: Vec<IrStructField> = (0..13)
            .map(|i| IrStructField {
                name: format!("f{i}"),
                ty: if i == 0 {
                    IrTypeRef::Primitive(IrPrimitive::U64)
                } else {
                    IrTypeRef::Primitive(IrPrimitive::Bool)
                },
            })
            .collect();
        ir.types[0].kind = IrTypeKind::Struct {
            fields: many_fields,
        };
        ir.types[1].kind = IrTypeKind::Enum {
            variants: vec![IrEnumVariant {
                name: "Ping".to_owned(),
                payload: None,
                fields: None,
            }],
        };

        let mut cfg = sample_config();
        cfg.generation.ranges.insert(
            "State.f0".to_owned(),
            RangeSpec {
                min: 9_007_199_254_740_991,
                max: 9_007_199_254_740_993,
            },
        );
        let src_range = String::from_utf8(
            generate_rust_test_file(&ir, &sample_digest(), &cfg)
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(src_range.contains("9007199254740991u64"));
        assert!(src_range.contains("9007199254740992u64"));
        assert!(src_range.contains("9007199254740993u64"));
        // Recursive nested tuple pattern cleanly wraps >10 fields without >10-arity tuple
        assert!(src_range.contains("((__lb_f0, __lb_f1),"));
        // Single-variant enum uses Just directly instead of Union
        assert!(src_range.contains("::proptest::strategy::Just(__LbModel_Event::Ping)"));

        // Singleton range -> Just(min)
        cfg.generation
            .ranges
            .insert("State.f0".to_owned(), RangeSpec { min: 7, max: 7 });
        let src_single = String::from_utf8(
            generate_rust_test_file(&ir, &sample_digest(), &cfg)
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(src_single.contains("::proptest::strategy::Just(7u64)"));

        // Recursive tuple helper stays <=10 per group even at 120 fields
        let exprs: Vec<String> = (0..120).map(|i| format!("s{i}")).collect();
        let (strat, pat) = render_tuple_strategy_and_pattern(&exprs, 0);
        assert!(strat.contains("s0"));
        assert!(strat.contains("s119"));
        assert!(pat.contains("__lb_f0"));
        assert!(pat.contains("__lb_f119"));
    }

    #[test]
    fn rejects_invalid_ir_cycles_digests_and_ranges_with_exit_4() {
        let ir = sample_ir();
        let cfg = sample_config();

        assert_eq!(
            generate_rust_test_file(&ir, "short", &cfg)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let mut bad_target = ir.clone();
        bad_target.target_id = "Oracle".to_owned();
        assert!(generate_rust_test_file(&bad_target, &sample_digest(), &cfg).is_err());

        let mut bad_mod = ir.clone();
        bad_mod.module_path = "crate::invalid-mod".to_owned();
        assert!(generate_rust_test_file(&bad_mod, &sample_digest(), &cfg).is_err());

        let mut missing_role = ir.clone();
        missing_role.transition.state_type = "Missing".to_owned();
        assert!(matches!(
            generate_rust_test_file(&missing_role, &sample_digest(), &cfg),
            Err(TestGenError::UnknownModelReference(_))
        ));

        let mut cyclic = ir.clone();
        cyclic.types.push(IrTypeDef {
            name: "Node".to_owned(),
            kind: IrTypeKind::Struct {
                fields: vec![IrStructField {
                    name: "next".to_owned(),
                    ty: IrTypeRef::Model("Node".to_owned()),
                }],
            },
        });
        assert!(matches!(
            generate_rust_test_file(&cyclic, &sample_digest(), &cfg),
            Err(TestGenError::CyclicTypes(_))
        ));

        let mut bad_cfg = cfg.clone();
        bad_cfg
            .generation
            .ranges
            .insert("State.count".to_owned(), RangeSpec { min: 10, max: 300 });
        assert!(generate_rust_test_file(&ir, &sample_digest(), &bad_cfg).is_err());

        bad_cfg.generation.ranges.clear();
        bad_cfg
            .generation
            .ranges
            .insert("State.count".to_owned(), RangeSpec { min: 5, max: 2 });
        assert!(generate_rust_test_file(&ir, &sample_digest(), &bad_cfg).is_err());

        bad_cfg.verification.oracle_timeout_ms = 0;
        assert!(generate_rust_test_file(&ir, &sample_digest(), &bad_cfg).is_err());
    }

    #[test]
    fn rejects_invalid_rust_generation_metadata() {
        let ir = sample_ir();
        let cfg = sample_config();
        let digest = sample_digest();
        let err = generate_rust_test_file(&ir, &"z".repeat(64), &cfg).unwrap_err();
        assert!(err.to_string().contains("hex SHA-256"));

        type InvalidModel = (&'static str, fn(&mut IrDocument));
        let invalid_models: [InvalidModel; 9] = [
            ("target.id", |ir| ir.target_id = "invalid-id".into()),
            ("transition name", |ir| {
                ir.transition.name = "bad-step".into()
            }),
            ("model type name", |ir| ir.types[0].name = "bad-type".into()),
            ("duplicate model type", |ir| {
                ir.types.push(ir.types[0].clone())
            }),
            ("struct 'State' cannot be empty", |ir| {
                ir.types[0].kind = IrTypeKind::Struct { fields: Vec::new() }
            }),
            ("invalid struct field", |ir| {
                let IrTypeKind::Struct { fields } = &mut ir.types[0].kind else {
                    unreachable!()
                };
                fields[0].name = "bad-field".into();
            }),
            ("enum 'Event' cannot be empty", |ir| {
                ir.types[1].kind = IrTypeKind::Enum {
                    variants: Vec::new(),
                }
            }),
            ("invalid enum variant", |ir| {
                let IrTypeKind::Enum { variants } = &mut ir.types[1].kind else {
                    unreachable!()
                };
                variants[0].name = "bad-variant".into();
            }),
            ("invalid enum variant", |ir| {
                let IrTypeKind::Enum { variants } = &mut ir.types[1].kind else {
                    unreachable!()
                };
                variants[0].fields = Some(crate::ir::IrVariantFields::Named(Vec::new()));
            }),
        ];
        for (message, change) in invalid_models {
            let mut candidate = ir.clone();
            change(&mut candidate);
            let err = generate_rust_test_file(&candidate, &digest, &cfg).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
        }
        for (path, crate_name) in [("bad-path", "valid"), ("generator", "bad-crate")] {
            let mut ir = ir.clone();
            ir.crate_name = crate_name.into();
            let mut cfg = cfg.clone();
            cfg.generation.state_generator = Some(path.into());
            let err = generate_rust_test_file(&ir, &digest, &cfg).unwrap_err();
            assert!(err.to_string().contains("state_generator path"), "{err}");
        }
        for (test_ms, threshold) in [(0, 10), (10, 0)] {
            let mut cfg = cfg.clone();
            cfg.verification.test_timeout_ms = test_ms;
            cfg.verification.exhaustive_threshold = threshold;
            let err = generate_rust_test_file(&ir, &digest, &cfg).unwrap_err();
            assert!(err.to_string().contains("must be > 0"), "{err}");
        }
        for (max_events, mode) in [(1, VerificationMode::Random), (8, VerificationMode::Auto)] {
            let mut cfg = cfg.clone();
            cfg.verification.trace = Some(TraceConfig {
                max_events,
                on_error: lean_bridge_runtime::record::TraceErrorPolicy::KeepState,
            });
            cfg.verification.mode = mode;
            let err = generate_rust_test_file(&ir, &digest, &cfg).unwrap_err();
            assert!(
                err.to_string().contains("trace generation requires"),
                "{err}"
            );
        }
    }

    #[test]
    fn generation_reports_the_field_type_for_unsupported_ranges() {
        for primitive in [
            IrPrimitive::I8,
            IrPrimitive::I16,
            IrPrimitive::I32,
            IrPrimitive::I64,
            IrPrimitive::Bool,
        ] {
            let mut ir = sample_ir();
            let IrTypeKind::Struct { fields } = &mut ir.types[0].kind else {
                unreachable!()
            };
            fields[0].ty = IrTypeRef::Primitive(primitive);
            let mut cfg = sample_config();
            cfg.generation
                .ranges
                .insert("State.count".into(), RangeSpec { min: 0, max: 3 });
            let error = generate_rust_test_file(&ir, &sample_digest(), &cfg)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!(
                    "'State.count' has type `{}`",
                    primitive.rust_name()
                )),
                "{error}"
            );
            assert!(error.contains("`u8`, `u16`, `u32`, or `u64`"), "{error}");
            assert!(error.contains("remove `State.count`"), "{error}");

            cfg.generation.ranges.clear();
            assert!(generate_rust_test_file(&ir, &sample_digest(), &cfg).is_ok());
        }
    }

    #[test]
    fn rejects_ranges_outside_unsigned_struct_fields() {
        let digest = sample_digest();
        for (key, field_type, message) in [
            (
                "State",
                IrTypeRef::Primitive(IrPrimitive::U8),
                "invalid range key",
            ),
            (
                "State.count.nested",
                IrTypeRef::Primitive(IrPrimitive::U8),
                "invalid nested range",
            ),
            (
                "Missing.count",
                IrTypeRef::Primitive(IrPrimitive::U8),
                "unknown model",
            ),
            (
                "Event.Inc",
                IrTypeRef::Primitive(IrPrimitive::U8),
                "targets enum",
            ),
            (
                "State.missing",
                IrTypeRef::Primitive(IrPrimitive::U8),
                "has no field",
            ),
            (
                "State.count",
                IrTypeRef::Model("Error".into()),
                "non-primitive field",
            ),
            (
                "State.count",
                IrTypeRef::Primitive(IrPrimitive::Bool),
                "does not accept integer ranges",
            ),
        ] {
            let mut ir = sample_ir();
            let IrTypeKind::Struct { fields } = &mut ir.types[0].kind else {
                unreachable!()
            };
            fields[0].ty = field_type;
            let mut cfg = sample_config();
            cfg.generation
                .ranges
                .insert(key.into(), RangeSpec { min: 0, max: 1 });
            let err = generate_rust_test_file(&ir, &digest, &cfg).unwrap_err();
            assert!(err.to_string().contains(message), "{key}: {err}");
        }
    }

    #[test]
    fn coverage_schema_applies_configured_ranges_inside_event_payloads() {
        use lean_bridge_runtime::value::CanonicalValue;
        let mut ir = sample_ir();
        let IrTypeKind::Enum { variants } = &mut ir.types[1].kind else {
            panic!("expected Event enum");
        };
        *variants = vec![IrEnumVariant {
            name: "Set".to_owned(),
            payload: Some(IrTypeRef::Model("Amount".to_owned())),
            fields: None,
        }];
        ir.types.push(IrTypeDef {
            name: "Amount".to_owned(),
            kind: IrTypeKind::Struct {
                fields: vec![IrStructField {
                    name: "n".to_owned(),
                    ty: IrTypeRef::Primitive(IrPrimitive::U8),
                }],
            },
        });
        let mut cfg = sample_config();
        cfg.generation
            .ranges
            .insert("Amount.n".to_owned(), RangeSpec { min: 0, max: 1 });
        let spec = compute_coverage_spec(&ir, &cfg).unwrap();
        let schema = spec.event_schema.unwrap();
        let event = |n| CanonicalValue::Enum {
            tag: "Set".to_owned(),
            value: Some(Box::new(CanonicalValue::Struct(BTreeMap::from([(
                "n".to_owned(),
                CanonicalValue::U8(n),
            )])))),
        };
        assert_eq!(spec.configured_event_space, Some(2));
        assert!(schema.is_in_domain(&event(0)));
        assert!(schema.is_in_domain(&event(1)));
        assert!(!schema.is_in_domain(&event(2)));
    }

    #[test]
    fn compute_coverage_spec_handles_u64_max_struct_error_overflow_and_enumerators() {
        let mut ir = sample_ir();
        ir.types[0] = IrTypeDef {
            name: "State".to_owned(),
            kind: IrTypeKind::Struct {
                fields: vec![IrStructField {
                    name: "big".to_owned(),
                    ty: IrTypeRef::Primitive(IrPrimitive::U64),
                }],
            },
        };
        ir.types[2] = IrTypeDef {
            name: "Error".to_owned(),
            kind: IrTypeKind::Struct {
                fields: vec![IrStructField {
                    name: "code".to_owned(),
                    ty: IrTypeRef::Primitive(IrPrimitive::U8),
                }],
            },
        };
        let mut cfg = sample_config();
        cfg.generation.ranges.insert(
            "State.big".to_owned(),
            RangeSpec {
                min: 0,
                max: u64::MAX,
            },
        );
        let spec = compute_coverage_spec(&ir, &cfg).unwrap();
        assert_eq!(spec.configured_state_space, Some(u128::from(u64::MAX) + 1));
        assert_eq!(spec.configured_event_space, Some(2));
        assert_eq!(spec.error_struct_name.as_deref(), Some("Error"));
        assert_eq!(spec.error_tags, vec!["Error".to_owned()]);

        let src = String::from_utf8(
            generate_rust_test_file(&ir, &sample_digest(), &cfg)
                .unwrap()
                .content,
        )
        .unwrap();
        assert!(src.contains("fn __lb_enum_State()"));
        assert!(src.contains("fn __lb_coverage_spec("));
        assert!(src.contains("__lb_enum_State()"));
        assert!(src.contains("__lb_enum_Event()"));

        cfg.verification.mode = VerificationMode::Exhaustive;
        assert!(generate_rust_test_file(&ir, &sample_digest(), &cfg).is_err());
    }
}
