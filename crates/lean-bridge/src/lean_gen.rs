//! Deterministic Lean 4 (`v4.34.1`) code generator for Generated modules and initial scaffolds.

use crate::ident::{
    is_lean_enum_variant_collision, is_lean_generated_type_collision,
    is_lean_struct_field_collision, is_reserved_generated_module_name, is_rust_lean_ident,
    is_valid_target_id_ident,
};
use crate::ir::{IrDocument, IrPrimitive, IrTypeDef, IrTypeKind, IrTypeRef};
use crate::sync_engine::{ManagedFile, MarkerKind, ScaffoldFile};
use lean_bridge_runtime::oracle::ExitCode;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use thiserror::Error;

/// Generated Lean 4 files keyed by POSIX paths relative to `<lean_dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedLeanBundle {
    pub managed_files: BTreeMap<String, ManagedFile>,
    pub scaffold_files: BTreeMap<String, ScaffoldFile>,
}

/// Errors raised when generating Lean modules from Normalized IR.
#[derive(Debug, Error)]
pub enum LeanGenError {
    #[error("invalid target identifier or digest for Lean generation: {0}")]
    InvalidInput(String),
    #[error("unknown model type reference '{0}' in IR")]
    UnknownModelReference(String),
    #[error("cyclic model type dependency involving '{0}'")]
    CyclicTypes(String),
}

impl LeanGenError {
    /// All IR / naming errors map to `ExitCode::ConfigOrSyntaxError` (4).
    pub fn exit_code(&self) -> ExitCode {
        ExitCode::ConfigOrSyntaxError
    }
}

/// Generates all deterministic Lean 4 managed modules and initial user scaffolds from `IrDocument`.
pub fn generate_lean_bundle(
    ir: &IrDocument,
    ir_digest: &str,
) -> Result<GeneratedLeanBundle, LeanGenError> {
    validate_ir_for_lean_gen(ir, ir_digest)?;
    let ordered_types = topological_sort_types(&ir.types)?;

    let header = MarkerKind::Lean.format_header(ir.ir_version, ir_digest);
    let target = &ir.target_id;

    let mut managed_files = BTreeMap::new();
    managed_files.insert(
        format!("Generated/{target}.lean"),
        ManagedFile {
            content: render_target_types(ir, &ordered_types, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );
    managed_files.insert(
        "Generated/Goals.lean".to_owned(),
        ManagedFile {
            content: render_goals_module(ir, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );
    managed_files.insert(
        "Generated/Audit.lean".to_owned(),
        ManagedFile {
            content: render_audit_module(ir, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );
    managed_files.insert(
        "Generated/Oracle.lean".to_owned(),
        ManagedFile {
            content: render_oracle_module(ir, ir_digest, &header).into_bytes(),
            marker_kind: MarkerKind::Lean,
        },
    );

    let mut scaffold_files = BTreeMap::new();
    scaffold_files.insert(
        format!("Models/{target}.lean"),
        ScaffoldFile {
            content: render_models_scaffold(ir).into_bytes(),
        },
    );
    scaffold_files.insert(
        format!("Proofs/{target}.lean"),
        ScaffoldFile {
            content: render_proofs_scaffold(ir).into_bytes(),
        },
    );

    Ok(GeneratedLeanBundle {
        managed_files,
        scaffold_files,
    })
}

fn validate_ir_for_lean_gen(ir: &IrDocument, ir_digest: &str) -> Result<(), LeanGenError> {
    if ir_digest.len() != 64 || !ir_digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(LeanGenError::InvalidInput(format!(
            "ir_digest must be a 64-char hex SHA-256 digest, got '{ir_digest}'"
        )));
    }
    if !is_valid_target_id_ident(&ir.target_id)
        || is_reserved_generated_module_name(&ir.target_id)
        || is_lean_generated_type_collision(&ir.target_id)
    {
        return Err(LeanGenError::InvalidInput(format!(
            "invalid or reserved target.id '{}'",
            ir.target_id
        )));
    }
    let tr = &ir.transition.name;
    if !is_rust_lean_ident(tr) || is_lean_generated_type_collision(tr) {
        return Err(LeanGenError::InvalidInput(format!(
            "invalid or reserved transition name '{tr}'"
        )));
    }

    let mut type_map = BTreeMap::new();
    for ty in &ir.types {
        if !is_rust_lean_ident(&ty.name) || is_lean_generated_type_collision(&ty.name) {
            return Err(LeanGenError::InvalidInput(format!(
                "invalid or reserved model type '{}'",
                ty.name
            )));
        }
        if ty.name == *tr {
            return Err(LeanGenError::InvalidInput(format!(
                "model type '{}' collides with transition function '{}'",
                ty.name, tr
            )));
        }
        if type_map.insert(ty.name.as_str(), ty).is_some() {
            return Err(LeanGenError::InvalidInput(format!(
                "duplicate model type '{}'",
                ty.name
            )));
        }
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                if fields.is_empty() {
                    return Err(LeanGenError::InvalidInput(format!(
                        "struct '{}' cannot be empty",
                        ty.name
                    )));
                }
                for f in fields {
                    if !is_rust_lean_ident(&f.name) || is_lean_struct_field_collision(&f.name) {
                        return Err(LeanGenError::InvalidInput(format!(
                            "invalid or reserved struct field '{}.{}'",
                            ty.name, f.name
                        )));
                    }
                }
            }
            IrTypeKind::Enum { variants } => {
                if variants.is_empty() {
                    return Err(LeanGenError::InvalidInput(format!(
                        "enum '{}' cannot be empty",
                        ty.name
                    )));
                }
                for v in variants {
                    if !is_rust_lean_ident(&v.name)
                        || is_lean_enum_variant_collision(&v.name)
                        || !v.valid_fields()
                    {
                        return Err(LeanGenError::InvalidInput(format!(
                            "invalid or reserved enum variant '{}::{}'",
                            ty.name, v.name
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
            return Err(LeanGenError::UnknownModelReference(role.to_owned()));
        }
    }

    let event_ty = type_map[ir.transition.event_type.as_str()];
    match &event_ty.kind {
        IrTypeKind::Enum { .. } => {}
        _ => {
            return Err(LeanGenError::InvalidInput(format!(
                "Event type '{}' must be an enum",
                event_ty.name
            )));
        }
    }

    Ok(())
}

/// Deterministically sorts types so dependencies appear before dependents, preserving IR order on ties.
fn topological_sort_types(types: &[IrTypeDef]) -> Result<Vec<&IrTypeDef>, LeanGenError> {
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
                    .ok_or_else(|| LeanGenError::UnknownModelReference(dep_name.to_owned()))?;
                if dep_idx == u {
                    return Err(LeanGenError::CyclicTypes(ty.name.clone()));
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
        return Err(LeanGenError::CyclicTypes(cyclic_name));
    }

    Ok(ordered)
}

fn format_lean_type_ref(ty: &IrTypeRef, seen_field_names: &BTreeSet<&str>) -> String {
    match ty {
        IrTypeRef::Primitive(p) => {
            let name = p.lean_name();
            if p.signed_bounds().is_some() || seen_field_names.contains(name) {
                format!("_root_.{name}")
            } else {
                name.to_owned()
            }
        }
        IrTypeRef::Vec { element, .. } => format!(
            "(_root_.List {})",
            format_lean_type_ref(element, seen_field_names)
        ),
        IrTypeRef::String(_) => "_root_.String".to_owned(),
        IrTypeRef::Option(inner) => format!(
            "(_root_.Option {})",
            format_lean_type_ref(inner, seen_field_names)
        ),
        IrTypeRef::Model(name) => {
            if seen_field_names.contains(name.as_str()) {
                format!("_root_.Spec.{name}")
            } else {
                name.clone()
            }
        }
    }
}

fn codec_decode_fn_for_ref(ty: &IrTypeRef) -> String {
    match ty {
        IrTypeRef::Primitive(primitive) => format!("decode{}", primitive.lean_name()),
        IrTypeRef::Model(name) => format!("decodeType_{name}"),
        IrTypeRef::Vec { max_len, element } => format!(
            "(decodeBoundedList {max_len} {})",
            codec_decode_fn_for_ref(element)
        ),
        IrTypeRef::String(max) => format!("(decodeBoundedString {max})"),
        IrTypeRef::Option(inner) => format!("(decodeOption {})", codec_decode_fn_for_ref(inner)),
    }
}

fn codec_encode_fn_for_ref(ty: &IrTypeRef) -> String {
    match ty {
        IrTypeRef::Primitive(primitive) => format!("encode{}", primitive.lean_name()),
        IrTypeRef::Model(name) => format!("encodeType_{name}"),
        IrTypeRef::Vec { element, .. } => {
            format!("(encodeBoundedList {})", codec_encode_fn_for_ref(element))
        }
        IrTypeRef::String(_) => "Json.str".to_owned(),
        IrTypeRef::Option(inner) => format!("(encodeOption {})", codec_encode_fn_for_ref(inner)),
    }
}

const LEAN_BRIDGE_CODEC_PRELUDE: &str = r#"namespace BridgeCodec

open Lean

private def skipWs (bytes : ByteArray) (pos : Nat) : Nat := Id.run do
  let mut cur := pos
  for _ in [:bytes.size + 1] do
    if h : cur < bytes.size then
      let b := bytes[cur]
      if b == 0x20 || b == 0x09 || b == 0x0D || b == 0x0A then cur := cur + 1
      else return cur
    else return cur
  return cur

private def skipDigits (bytes : ByteArray) (pos : Nat) : Nat := Id.run do
  let mut cur := pos
  for _ in [:bytes.size + 1] do
    if h : cur < bytes.size then
      let b := bytes[cur]
      if 0x30 ≤ b && b ≤ 0x39 then cur := cur + 1
      else return cur
    else return cur
  return cur

private def hexVal (b : UInt8) : Option Nat :=
  if 0x30 ≤ b && b ≤ 0x39 then some (b.toNat - 0x30)
  else if 0x61 ≤ b && b ≤ 0x66 then some (b.toNat - 0x61 + 10)
  else if 0x41 ≤ b && b ≤ 0x46 then some (b.toNat - 0x41 + 10)
  else none

private def parseHex4 (bytes : ByteArray) (pos : Nat) : Except String (Nat × Nat) :=
  if pos + 4 > bytes.size then .error "truncated \\u escape"
  else
    match hexVal bytes[pos]!, hexVal bytes[pos + 1]!, hexVal bytes[pos + 2]!, hexVal bytes[pos + 3]! with
    | some a, some b, some c, some d => .ok (a * 4096 + b * 256 + c * 16 + d, pos + 4)
    | _, _, _, _ => .error "invalid hex digit in \\u escape"

private def expectBytes (bytes : ByteArray) (pos : Nat) (lit : ByteArray) : Except String Nat := do
  if pos + lit.size > bytes.size then throw "unexpected EOF in literal"
  for i in [:lit.size] do
    if bytes[pos + i]! != lit[i]! then
      throw "invalid literal"
  return pos + lit.size

private def parseStringStart (bytes : ByteArray) (pos : Nat) : Except String (String × Nat) := do
  if h0 : pos < bytes.size then
    if bytes[pos] != 0x22 then
      throw "expected '\"'"
    let mut cur := pos + 1
    let mut acc := ByteArray.empty
    for _ in [:bytes.size + 1] do
      if h : cur < bytes.size then
        let b := bytes[cur]
        if b == 0x22 then
          match String.fromUTF8? acc with
          | some s => return (s, cur + 1)
          | none => throw "invalid UTF-8 in string"
        else if b == 0x5C then
          if cur + 1 < bytes.size then
            let esc := bytes[cur + 1]!
            match esc with
            | 0x22 => acc := acc.push 0x22; cur := cur + 2
            | 0x5C => acc := acc.push 0x5C; cur := cur + 2
            | 0x2F => acc := acc.push 0x2F; cur := cur + 2
            | 0x62 => acc := acc.push 0x08; cur := cur + 2
            | 0x66 => acc := acc.push 0x0C; cur := cur + 2
            | 0x6E => acc := acc.push 0x0A; cur := cur + 2
            | 0x72 => acc := acc.push 0x0D; cur := cur + 2
            | 0x74 => acc := acc.push 0x09; cur := cur + 2
            | 0x75 =>
              let (code, nextPos) ← parseHex4 bytes (cur + 2)
              if 0xD800 ≤ code && code ≤ 0xDBFF then
                if nextPos + 2 ≤ bytes.size && bytes[nextPos]! == 0x5C && bytes[nextPos + 1]! == 0x75 then
                  let (low, afterLow) ← parseHex4 bytes (nextPos + 2)
                  if 0xDC00 ≤ low && low ≤ 0xDFFF then
                    let cp := 0x10000 + ((code - 0xD800) * 1024 + (low - 0xDC00))
                    let s := String.singleton (Char.ofNat cp)
                    acc := acc ++ s.toUTF8
                    cur := afterLow
                  else throw "invalid low surrogate"
                else throw "unpaired high surrogate"
              else if 0xDC00 ≤ code && code ≤ 0xDFFF then
                throw "unexpected low surrogate"
              else
                let s := String.singleton (Char.ofNat code)
                acc := acc ++ s.toUTF8
                cur := nextPos
            | _ => throw "invalid string escape"
          else throw "unterminated escape"
        else if b < 0x20 then
          throw "unescaped control character"
        else
          acc := acc.push b
          cur := cur + 1
      else
        throw "unterminated string"
    throw "unterminated string"
  else
    .error "expected string"

private def parseNumber (bytes : ByteArray) (pos0 : Nat) : Except String Nat := do
  let pos := if pos0 < bytes.size && bytes[pos0]! == 0x2D then pos0 + 1 else pos0
  if h : pos < bytes.size then
    let b := bytes[pos]
    let posInt ←
      if b == 0x30 then .ok (pos + 1)
      else if 0x31 ≤ b && b ≤ 0x39 then .ok (skipDigits bytes (pos + 1))
      else .error "invalid number"
    let posFrac ←
      if posInt < bytes.size && bytes[posInt]! == 0x2E then
        let afterDot := posInt + 1
        if afterDot < bytes.size && 0x30 ≤ bytes[afterDot]! && bytes[afterDot]! ≤ 0x39 then
          .ok (skipDigits bytes (afterDot + 1))
        else .error "expected digit after '.'"
      else .ok posInt
    if posFrac < bytes.size && (bytes[posFrac]! == 0x65 || bytes[posFrac]! == 0x45) then
      let posSign :=
        if posFrac + 1 < bytes.size && (bytes[posFrac + 1]! == 0x2B || bytes[posFrac + 1]! == 0x2D) then
          posFrac + 2
        else posFrac + 1
      if posSign < bytes.size && 0x30 ≤ bytes[posSign]! && bytes[posSign]! ≤ 0x39 then
        .ok (skipDigits bytes (posSign + 1))
      else .error "expected digit in exponent"
    else .ok posFrac
  else .error "expected number"

private inductive JsonFrame where
  | obj (keys : List String)
  | arr

private inductive ParsePhase where
  | value
  | objKey
  | afterValue

/-- Strictly validates RFC 8259 JSON syntax, nesting depth <= 128, and no duplicate object keys at any depth. -/
def validateNoDuplicateKeys (input : String) : Except String Unit := do
  let bytes := input.toUTF8
  let mut cur : Nat := 0
  let mut stack : Array JsonFrame := #[]
  let mut phase : ParsePhase := .value
  for _ in [:2 * bytes.size + 2] do
    match phase with
    | .value =>
      cur := skipWs bytes cur
      if h : cur < bytes.size then
        let b := bytes[cur]
        if b == 0x7B then
          if stack.size >= 128 then throw "max JSON depth exceeded"
          let p1 := skipWs bytes (cur + 1)
          if p1 < bytes.size && bytes[p1]! == 0x7D then
            cur := p1 + 1
            phase := .afterValue
          else
            stack := stack.push (.obj [])
            cur := p1
            phase := .objKey
        else if b == 0x5B then
          if stack.size >= 128 then throw "max JSON depth exceeded"
          let p1 := skipWs bytes (cur + 1)
          if p1 < bytes.size && bytes[p1]! == 0x5D then
            cur := p1 + 1
            phase := .afterValue
          else
            stack := stack.push .arr
            cur := p1
            phase := .value
        else if b == 0x22 then
          let res ← parseStringStart bytes cur
          cur := res.2
          phase := .afterValue
        else if b == 0x74 then
          cur ← expectBytes bytes cur "true".toUTF8
          phase := .afterValue
        else if b == 0x66 then
          cur ← expectBytes bytes cur "false".toUTF8
          phase := .afterValue
        else if b == 0x6E then
          cur ← expectBytes bytes cur "null".toUTF8
          phase := .afterValue
        else if b == 0x2D || (0x30 ≤ b && b ≤ 0x39) then
          cur ← parseNumber bytes cur
          phase := .afterValue
        else
          throw "unexpected token"
      else
        throw "unexpected EOF"
    | .objKey =>
      cur := skipWs bytes cur
      let (k, afterK) ← parseStringStart bytes cur
      match stack.back? with
      | some (.obj keys) =>
        if keys.contains k then
          throw s!"duplicate object key: {k}"
        stack := stack.pop.push (.obj (k :: keys))
      | _ => throw "internal parser state error"
      let afterWs1 := skipWs bytes afterK
      if !(afterWs1 < bytes.size && bytes[afterWs1]! == 0x3A) then
        throw "expected ':'"
      cur := afterWs1 + 1
      phase := .value
    | .afterValue =>
      cur := skipWs bytes cur
      match stack.back? with
      | none =>
        if cur != bytes.size then
          throw "trailing characters after JSON"
        return ()
      | some (.obj _) =>
        if h : cur < bytes.size then
          let sep := bytes[cur]
          if sep == 0x2C then
            cur := cur + 1
            phase := .objKey
          else if sep == 0x7D then
            stack := stack.pop
            cur := cur + 1
            phase := .afterValue
          else
            throw "expected ',' or '}'"
        else
          throw "unterminated object"
      | some .arr =>
        if h : cur < bytes.size then
          let sep := bytes[cur]
          if sep == 0x2C then
            cur := cur + 1
            phase := .value
          else if sep == 0x5D then
            stack := stack.pop
            cur := cur + 1
            phase := .afterValue
          else
            throw "expected ',' or ']'"
        else
          throw "unterminated array"
  throw "unterminated JSON"

/-- Parses JSON after verifying strict RFC 8259 compliance and unique object keys across all depths. -/
def parseStrictJson (input : String) : Except String Json := do
  validateNoDuplicateKeys input
  Json.parse input

/-- Checks that `j` is a JSON object whose keys match `allowed` with no missing or unknown fields. -/
def expectExactFields (j : Json) (allowed : List String) : Except String (List (String × Json)) := do
  match j with
  | .obj kvs =>
    let pairs := kvs.toList
    for (k, _) in pairs do
      if !allowed.contains k then
        throw s!"unknown JSON key: {k}"
    for k in allowed do
      if !pairs.any (fun p => p.1 == k) then
        throw s!"missing JSON key: {k}"
    .ok pairs
  | _ => .error "expected JSON object"

/-- Extracts `key` from an object field list. -/
def getField (pairs : List (String × Json)) (key : String) : Except String Json :=
  match pairs.find? (·.1 == key) with
  | some (_, v) => .ok v
  | none => .error s!"missing JSON key: {key}"

/-- Parses a canonical unsigned base-10 string (`"0"` or `[1-9][0-9]*`) bounded by `maxVal`. -/
def parseCanonicalNat (s : String) (maxVal : Nat) (tyName : String) : Except String Nat := do
  if s.isEmpty then throw s!"empty {tyName} integer string"
  let bs := s.toUTF8
  if s != "0" && bs[0]! == 0x30 then
    throw s!"leading zero in {tyName} integer string: {s}"
  let mut acc : Nat := 0
  for i in [:bs.size] do
    let b := bs[i]!
    if !(0x30 ≤ b && b ≤ 0x39) then
      throw s!"non-digit in {tyName} integer string: {s}"
    acc := acc * 10 + (b.toNat - 0x30)
    if acc > maxVal then
      throw s!"{tyName} out of range: {s}"
  .ok acc

def decodeBool (j : Json) : Except String Bool :=
  match j with
  | .bool b => .ok b
  | _ => .error "expected boolean"

def encodeBool (b : Bool) : Json :=
  Json.bool b

def decodeUInt8 (j : Json) : Except String UInt8 := do
  match j with
  | .str s => .ok (UInt8.ofNat (← parseCanonicalNat s 255 "UInt8"))
  | _ => .error "UInt8 must be encoded as canonical decimal string"

def encodeUInt8 (v : UInt8) : Json :=
  Json.str (toString v.toNat)

def decodeUInt16 (j : Json) : Except String UInt16 := do
  match j with
  | .str s => .ok (UInt16.ofNat (← parseCanonicalNat s 65535 "UInt16"))
  | _ => .error "UInt16 must be encoded as canonical decimal string"

def encodeUInt16 (v : UInt16) : Json :=
  Json.str (toString v.toNat)

def decodeUInt32 (j : Json) : Except String UInt32 := do
  match j with
  | .str s => .ok (UInt32.ofNat (← parseCanonicalNat s 4294967295 "UInt32"))
  | _ => .error "UInt32 must be encoded as canonical decimal string"

def encodeUInt32 (v : UInt32) : Json :=
  Json.str (toString v.toNat)

def decodeUInt64 (j : Json) : Except String UInt64 := do
  match j with
  | .str s => .ok (UInt64.ofNat (← parseCanonicalNat s 18446744073709551615 "UInt64"))
  | _ => .error "UInt64 must be encoded as canonical decimal string"

def encodeUInt64 (v : UInt64) : Json :=
  Json.str (toString v.toNat)
"#;

const LEAN_SIGNED_CODEC: &str = r#"private def parseCanonicalInt (j : Json) (min max : Int) (tyName : String) :
    Except String Int := do
  let .str s := j | throw s!"{tyName} must be encoded as canonical decimal string"
  if s.startsWith "-" then
    let n ← parseCanonicalNat (s.drop 1).toString min.natAbs tyName
    if n == 0 then throw s!"negative zero in {tyName} integer string"
    return -(Int.ofNat n)
  return Int.ofNat (← parseCanonicalNat s max.toNat tyName)

"#;

const LEAN_COLLECTION_CODEC: &str = r#"def decodeBoundedString (maxBytes : Nat) (j : Json) : Except String String :=
  match j with
  | .str value =>
    if value.utf8ByteSize ≤ maxBytes then .ok value
    else .error s!"string exceeds {maxBytes} UTF-8 bytes"
  | _ => .error "expected JSON string"

def decodeBoundedList (maxLen : Nat) (decode : Json → Except String α) (j : Json) :
    Except String (List α) := do
  match j with
  | .arr values =>
    if values.size ≤ maxLen then values.toList.mapM decode
    else .error s!"array exceeds {maxLen} elements"
  | _ => .error "expected JSON array"

def encodeBoundedList (encode : α → Json) (values : List α) : Json :=
  .arr (values.toArray.map encode)

"#;

const LEAN_OPTION_CODEC: &str = r#"def decodeOption (decode : Json → Except String α) (j : Json) :
    Except String (Option α) := do
  let .obj obj := j | throw "expected option object"
  match ← getField obj.toList "tag" with
  | .str "None" =>
    let _ ← expectExactFields j ["tag"]
    return none
  | .str "Some" =>
    let fields ← expectExactFields j ["tag", "value"]
    return some (← decode (← getField fields "value"))
  | _ => throw "expected option tag 'None' or 'Some'"

def encodeOption (encode : α → Json) : Option α → Json
  | none => Json.mkObj [("tag", Json.str "None")]
  | some value => Json.mkObj [("tag", Json.str "Some"), ("value", encode value)]

"#;

fn render_target_types(ir: &IrDocument, ordered: &[&IrTypeDef], header: &str) -> String {
    let mut out = String::new();
    out.push_str(header);
    out.push_str("import Lean.Data.Json\n\nnamespace Spec\n\n");

    for ty in ordered {
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                let _ = writeln!(out, "structure {} where", ty.name);
                let mut seen_fields = BTreeSet::new();
                for f in fields {
                    let ty_str = format_lean_type_ref(&f.ty, &seen_fields);
                    let _ = writeln!(out, "  {} : {ty_str}", f.name);
                    seen_fields.insert(f.name.as_str());
                }
                out.push_str("  deriving Repr, DecidableEq\n\n");
            }
            IrTypeKind::Enum { variants } => {
                let empty_seen = BTreeSet::new();
                let _ = writeln!(out, "inductive {} where", ty.name);
                for v in variants {
                    if let Some(fields) = &v.fields {
                        let _ = write!(out, "  | {}", v.name);
                        for (idx, field) in fields.fields().iter().enumerate() {
                            let ty_str = format_lean_type_ref(&field.ty, &empty_seen);
                            let _ = write!(out, " (_lrb_v_{idx} : {ty_str})");
                        }
                        out.push('\n');
                        continue;
                    }
                    match &v.payload {
                        None => {
                            let _ = writeln!(out, "  | {}", v.name);
                        }
                        Some(payload_ty) => {
                            let ty_str = format_lean_type_ref(payload_ty, &empty_seen);
                            let _ = writeln!(out, "  | {} (value : {ty_str})", v.name);
                        }
                    }
                }
                out.push_str("  deriving Repr, DecidableEq\n\n");
            }
        }
    }

    let _ = writeln!(
        out,
        "abbrev Step := {} → {} → Except {} {}\n",
        ir.transition.state_type,
        ir.transition.event_type,
        ir.transition.error_type,
        ir.transition.state_type
    );
    out.push_str("end Spec\n\n");
    out.push_str(LEAN_BRIDGE_CODEC_PRELUDE);
    out.push('\n');

    if ordered
        .iter()
        .flat_map(|ty| ty.type_refs())
        .any(IrTypeRef::uses_signed_integer)
    {
        out.push_str(LEAN_SIGNED_CODEC);
        for primitive in [
            IrPrimitive::I8,
            IrPrimitive::I16,
            IrPrimitive::I32,
            IrPrimitive::I64,
        ] {
            let name = primitive.lean_name();
            let (min, max) = primitive.signed_bounds().expect("signed primitive");
            let _ = writeln!(
                out,
                "def decode{name} (j : Json) : Except String {name} := do\n  return {name}.ofInt (← parseCanonicalInt j ({min}) {max} \"{name}\")\n\ndef encode{name} (v : {name}) : Json :=\n  Json.str (toString v.toInt)\n"
            );
        }
    }
    if ordered
        .iter()
        .flat_map(|ty| ty.type_refs())
        .any(IrTypeRef::uses_option)
    {
        out.push_str(LEAN_OPTION_CODEC);
    }
    if ordered
        .iter()
        .flat_map(|ty| ty.type_refs())
        .any(IrTypeRef::uses_collection)
    {
        out.push_str(LEAN_COLLECTION_CODEC);
    }

    for ty in ordered {
        let name = &ty.name;
        match &ty.kind {
            IrTypeKind::Struct { fields } => {
                let allowed_list = fields
                    .iter()
                    .map(|f| format!("\"{}\"", f.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(
                    out,
                    "def decodeType_{name} (j : Json) : Except String _root_.Spec.{name} := do"
                );
                let _ = writeln!(
                    out,
                    "  let _lrb_pairs ← expectExactFields j [{allowed_list}]"
                );
                let mut assign_parts = Vec::with_capacity(fields.len());
                let mut encode_parts = Vec::with_capacity(fields.len());
                for (idx, f) in fields.iter().enumerate() {
                    let fname = &f.name;
                    let dec_fn = codec_decode_fn_for_ref(&f.ty);
                    let enc_fn = codec_encode_fn_for_ref(&f.ty);
                    let _ = writeln!(out, "  let _lrb_j_{idx} ← getField _lrb_pairs \"{fname}\"");
                    let _ = writeln!(out, "  let _lrb_f_{idx} ← {dec_fn} _lrb_j_{idx}");
                    assign_parts.push(format!("{fname} := _lrb_f_{idx}"));
                    encode_parts.push(format!("(\"{fname}\", {enc_fn} _lrb_x.{fname})"));
                }
                let _ = writeln!(out, "  .ok {{ {} }}\n", assign_parts.join(", "));

                let _ = writeln!(
                    out,
                    "def encodeType_{name} (_lrb_x : _root_.Spec.{name}) : Json :="
                );
                let _ = writeln!(out, "  Json.mkObj [{}]\n", encode_parts.join(", "));
            }
            IrTypeKind::Enum { variants } => {
                let _ = writeln!(
                    out,
                    "def decodeType_{name} (j : Json) : Except String _root_.Spec.{name} := do"
                );
                out.push_str("  let _lrb_pairs ← match j with\n");
                out.push_str("    | .obj kvs => .ok kvs.toList\n");
                out.push_str("    | _ => .error \"expected JSON object\"\n");
                out.push_str("  let _lrb_tag_json ← getField _lrb_pairs \"tag\"\n");
                out.push_str("  let _lrb_tag ← match _lrb_tag_json with\n");
                out.push_str("    | .str s => .ok s\n");
                out.push_str("    | _ => .error \"field 'tag' must be a string\"\n");
                out.push_str("  match _lrb_tag with\n");
                for v in variants {
                    let vname = &v.name;
                    let _ = writeln!(out, "  | \"{vname}\" =>");
                    if let Some(fields) = &v.fields {
                        let fields = fields.fields();
                        let allowed = fields
                            .iter()
                            .map(|f| format!("{:?}", f.name))
                            .collect::<Vec<_>>()
                            .join(", ");
                        out.push_str(
                            "    let _lrb_vpairs ← expectExactFields j [\"tag\", \"value\"]\n",
                        );
                        out.push_str("    let _lrb_val_json ← getField _lrb_vpairs \"value\"\n");
                        let _ = writeln!(
                            out,
                            "    let _lrb_fields ← expectExactFields _lrb_val_json [{allowed}]"
                        );
                        for (idx, field) in fields.iter().enumerate() {
                            let dec_fn = codec_decode_fn_for_ref(&field.ty);
                            let _ = writeln!(
                                out,
                                "    let _lrb_j_{idx} ← getField _lrb_fields {:?}",
                                field.name
                            );
                            let _ = writeln!(out, "    let _lrb_v_{idx} ← {dec_fn} _lrb_j_{idx}");
                        }
                        let args = (0..fields.len())
                            .map(|idx| format!("_lrb_v_{idx}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let _ = writeln!(out, "    .ok (_root_.Spec.{name}.{vname} {args})");
                        continue;
                    }
                    match &v.payload {
                        None => {
                            out.push_str("    let _ ← expectExactFields j [\"tag\"]\n");
                            let _ = writeln!(out, "    .ok _root_.Spec.{name}.{vname}");
                        }
                        Some(payload_ty) => {
                            let dec_fn = codec_decode_fn_for_ref(payload_ty);
                            out.push_str(
                                "    let _lrb_vpairs ← expectExactFields j [\"tag\", \"value\"]\n",
                            );
                            out.push_str(
                                "    let _lrb_val_json ← getField _lrb_vpairs \"value\"\n",
                            );
                            let _ = writeln!(out, "    let _lrb_val ← {dec_fn} _lrb_val_json");
                            let _ = writeln!(out, "    .ok (_root_.Spec.{name}.{vname} _lrb_val)");
                        }
                    }
                }
                let _ = writeln!(
                    out,
                    "  | other => .error s!\"unknown {name} tag: {{other}}\"\n"
                );

                let _ = writeln!(
                    out,
                    "def encodeType_{name} (_lrb_x : _root_.Spec.{name}) : Json :="
                );
                out.push_str("  match _lrb_x with\n");
                for v in variants {
                    let vname = &v.name;
                    if let Some(fields) = &v.fields {
                        let args = (0..fields.fields().len())
                            .map(|idx| format!("_lrb_v_{idx}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        let encoded = fields
                            .fields()
                            .iter()
                            .enumerate()
                            .map(|(idx, field)| {
                                let enc_fn = codec_encode_fn_for_ref(&field.ty);
                                format!("({:?}, {enc_fn} _lrb_v_{idx})", field.name)
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        let _ = writeln!(out, "  | _root_.Spec.{name}.{vname} {args} => Json.mkObj [(\"tag\", Json.str \"{vname}\"), (\"value\", Json.mkObj [{encoded}])]");
                        continue;
                    }
                    match &v.payload {
                        None => {
                            let _ = writeln!(
                                out,
                                "  | _root_.Spec.{name}.{vname} => Json.mkObj [(\"tag\", Json.str \"{vname}\")]"
                            );
                        }
                        Some(payload_ty) => {
                            let enc_fn = codec_encode_fn_for_ref(payload_ty);
                            let _ = writeln!(
                                out,
                                "  | _root_.Spec.{name}.{vname} _lrb_v => Json.mkObj [(\"tag\", Json.str \"{vname}\"), (\"value\", {enc_fn} _lrb_v)]"
                            );
                        }
                    }
                }
                out.push('\n');
            }
        }
    }

    let state_ty = &ir.transition.state_type;
    let err_ty = &ir.transition.error_type;
    let _ = writeln!(
        out,
        "def decodeResult (j : Json) : Except String (Except _root_.Spec.{err_ty} _root_.Spec.{state_ty}) := do"
    );
    out.push_str("  match j with\n");
    out.push_str("  | .obj kvs =>\n");
    out.push_str("    match kvs.toList with\n");
    let _ = writeln!(
        out,
        "    | [(\"ok\", v)] => .ok (.ok (← decodeType_{state_ty} v))"
    );
    let _ = writeln!(
        out,
        "    | [(\"err\", v)] => .ok (.error (← decodeType_{err_ty} v))"
    );
    out.push_str(
        "    | _ => .error \"result object must contain exactly one key: 'ok' or 'err'\"\n",
    );
    out.push_str("  | _ => .error \"expected JSON object for result\"\n\n");

    let _ = writeln!(
        out,
        "def encodeResult (_lrb_r : Except _root_.Spec.{err_ty} _root_.Spec.{state_ty}) : Json :="
    );
    out.push_str("  match _lrb_r with\n");
    let _ = writeln!(
        out,
        "  | .ok _lrb_s => Json.mkObj [(\"ok\", encodeType_{state_ty} _lrb_s)]"
    );
    let _ = writeln!(
        out,
        "  | .error _lrb_e => Json.mkObj [(\"err\", encodeType_{err_ty} _lrb_e)]\n"
    );
    out.push_str("end BridgeCodec\n");
    out
}

const STRICT_LINE_READER: &str = r#"def readStrictLine (stream : IO.FS.Stream) : IO (Except String (Option String)) := do
  let mut bytes := ByteArray.empty
  for _ in [:maxLineBytes + 2] do
    let next ← stream.read 1
    if next.isEmpty || next[0]! == 0x0A then
      if next.isEmpty && bytes.isEmpty then
        return .ok none
      let size := bytes.size
      let endPos := if size > 0 && bytes[size - 1]! == 0x0D then size - 1 else size
      if endPos > maxLineBytes then
        return .error s!"request line exceeded {maxLineBytes} bytes"
      return match String.fromUTF8? (bytes.extract 0 endPos) with
      | some line => .ok (some line)
      | none => .error "request line contains invalid UTF-8"
    bytes := bytes.push next[0]!
  return .error s!"request line exceeded {maxLineBytes} bytes"

"#;

const STRICT_READ_LOOP: &str = r#"  let read ← BridgeOracle.readStrictLine stdin
  let line ← match read with
    | .ok (some line) => pure line
    | .ok none => return 0
    | .error msg =>
      stderr.putStrLn s!"oracle protocol error: {msg}"
      stderr.flush
      return 1
"#;

const LEGACY_READ_LOOP: &str = r#"  let raw ← stdin.getLine
  if raw.isEmpty then
    return 0
  let line := BridgeOracle.stripOneNewline raw
  if line.toUTF8.size > BridgeOracle.maxLineBytes then
    stderr.putStrLn s!"oracle protocol error: request line exceeded {BridgeOracle.maxLineBytes} bytes"
    stderr.flush
    return 1
"#;

const ORACLE_TEMPLATE: &str = r#"__HEADER__import Generated.Goals
import Lean.Data.Json

namespace BridgeOracle

open Lean

def expectedTarget : String := "__TARGET__"
def expectedDigest : String := "__DIGEST__"
def maxLineBytes : Nat := 1024 * 1024
def maxUInt64Nat : Nat := 18446744073709551615

def getStrField (pairs : List (String × Json)) (key : String) : Except String String := do
  match ← _root_.BridgeCodec.getField pairs key with
  | .str s => .ok s
  | _ => .error s!"field '{key}' must be a string"

def getNatField (pairs : List (String × Json)) (key : String) : Except String Nat := do
  match ← _root_.BridgeCodec.getField pairs key with
  | .num n =>
    if n.exponent == 0 && n.mantissa >= 0 && n.mantissa.toNat <= maxUInt64Nat then
      .ok n.mantissa.toNat
    else
      .error s!"field '{key}' must be an exact non-negative UInt64 integer"
  | _ => .error s!"field '{key}' must be a JSON number"

def stripOneNewline (s : String) : String :=
  let bs := s.toUTF8
  let n1 := if bs.size > 0 && bs[bs.size - 1]! == 0x0A then bs.size - 1 else bs.size
  let n2 := if n1 > 0 && bs[n1 - 1]! == 0x0D then n1 - 1 else n1
  if n2 == bs.size then s
  else String.fromUTF8! (bs.extract 0 n2)

inductive HandleAction where
  | respond (nextId : Option Nat) (payload : Json)
  | handshakeFailed (payload : Json) (diagnostic : String)

def handleLine (lastId : Option Nat) (line : String) : Except String HandleAction := do
  let root ← _root_.BridgeCodec.parseStrictJson line
  let obj ← match root with
    | .obj kvs => .ok kvs.toList
    | _ => .error "request must be a JSON object"
  let v ← getNatField obj "v"
  if v != 1 then throw s!"unsupported protocol version: {v}"
  let id ← getNatField obj "id"
  let op ← getStrField obj "op"
  match op with
  | "handshake" =>
    if lastId.isSome then throw "duplicate handshake"
    if id != 0 then throw s!"handshake id must be 0, got {id}"
    let _ ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "target", "ir_digest"]
    let target ← getStrField obj "target"
    let digest ← getStrField obj "ir_digest"
    let ok := target == expectedTarget && digest == expectedDigest
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("ok", Json.bool ok),
      ("target", Json.str expectedTarget),
      ("ir_digest", Json.str expectedDigest)
    ]
    if ok then
      .ok (.respond (some 0) resp)
    else
      .ok (.handshakeFailed resp s!"handshake mismatch: target={target} (expected {expectedTarget}), ir_digest={digest} (expected {expectedDigest})")
  | "validate" =>
    let prevId ← match lastId with
      | some p => .ok p
      | none => .error "handshake required before validate"
    if id <= prevId then
      throw s!"non-monotonic request id: {id} (previous {prevId})"
    let pairs ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "state"]
    let stateJson ← _root_.BridgeCodec.getField pairs "state"
    let s ← _root_.BridgeCodec.decodeType___STATE__ stateJson
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool (_root_.Spec.inv s))
    ]
    .ok (.respond (some id) resp)
  | "check" =>
    let prevId ← match lastId with
      | some p => .ok p
      | none => .error "handshake required before check"
    if id <= prevId then
      throw s!"non-monotonic request id: {id} (previous {prevId})"
    let pairs ← _root_.BridgeCodec.expectExactFields root ["v", "id", "op", "state", "event", "actual"]
    let s ← _root_.BridgeCodec.decodeType___STATE__ (← _root_.BridgeCodec.getField pairs "state")
    let e ← _root_.BridgeCodec.decodeType___EVENT__ (← _root_.BridgeCodec.getField pairs "event")
    let actual ← _root_.BridgeCodec.decodeResult (← _root_.BridgeCodec.getField pairs "actual")
    let valid := _root_.Spec.inv s
    let expected := _root_.Spec.__TRANSITION__ s e
__EXPECTED_PREP__    let expectedValid := _root_.Spec.validResult expected
    let expectedPost := _root_.Spec.post s e expected
    let actualValid := _root_.Spec.validResult actual
    let postOk := _root_.Spec.post s e actual
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool valid),
      ("expected", __EXPECTED_WIRE__),
      ("expectedValid", Json.bool expectedValid),
      ("expectedPost", Json.bool expectedPost),
      ("actualValid", Json.bool actualValid),
      ("post", Json.bool postOk)
    ]
    .ok (.respond (some id) resp)
  | other => .error s!"unknown op: {other}"

__STRICT_LINE_READER__end BridgeOracle

partial def loop (stdin stdout stderr : IO.FS.Stream) (lastId : Option Nat) : IO UInt32 := do
__READ_LOOP__  match BridgeOracle.handleLine lastId line with
  | .ok (.respond nextId resp) =>
    stdout.putStrLn resp.compress
    stdout.flush
    loop stdin stdout stderr nextId
  | .ok (.handshakeFailed resp msg) =>
    stdout.putStrLn resp.compress
    stdout.flush
    stderr.putStrLn s!"oracle protocol error: {msg}"
    stderr.flush
    return 1
  | .error msg =>
    stderr.putStrLn s!"oracle protocol error: {msg}"
    stderr.flush
    return 1

def main : IO UInt32 := do
  loop (← IO.getStdin) (← IO.getStdout) (← IO.getStderr) none
"#;

fn render_oracle_module(ir: &IrDocument, ir_digest: &str, header: &str) -> String {
    let has_collections = ir
        .types
        .iter()
        .flat_map(IrTypeDef::type_refs)
        .any(IrTypeRef::uses_collection);
    ORACLE_TEMPLATE
        .replace(
            "__STRICT_LINE_READER__",
            if has_collections { STRICT_LINE_READER } else { "" },
        )
        .replace(
            "__READ_LOOP__",
            if has_collections {
                STRICT_READ_LOOP
            } else {
                LEGACY_READ_LOOP
            },
        )
        .replace(
            "__EXPECTED_PREP__",
            if has_collections {
                "    let expectedWire := _root_.BridgeCodec.encodeResult expected\n    let _ ← _root_.BridgeCodec.decodeResult expectedWire\n"
            } else {
                ""
            },
        )
        .replace(
            "__EXPECTED_WIRE__",
            if has_collections {
                "expectedWire"
            } else {
                "_root_.BridgeCodec.encodeResult expected"
            },
        )
        .replace("__HEADER__", header)
        .replace("__TARGET__", &ir.target_id)
        .replace("__DIGEST__", ir_digest)
        .replace("__STATE__", &ir.transition.state_type)
        .replace("__EVENT__", &ir.transition.event_type)
        .replace("__TRANSITION__", &ir.transition.name)
}

fn render_goals_module(ir: &IrDocument, header: &str) -> String {
    let target = &ir.target_id;
    let state = &ir.transition.state_type;
    let event = &ir.transition.event_type;
    let err = &ir.transition.error_type;
    let trans = &ir.transition.name;

    format!(
        "{header}\nimport Models.{target}\n\nnamespace Spec\n\n\
def validResult (r : Except _root_.Spec.{err} _root_.Spec.{state}) : Bool :=\n  \
  match r with\n  \
  | .ok t    => _root_.Spec.inv t\n  \
  | .error _ => true\n\n\
def InitGoal : Prop := _root_.Spec.inv _root_.Spec.initial = true\n\n\
def StepGoal : Prop :=\n  \
  ∀ (s : _root_.Spec.{state}) (e : _root_.Spec.{event}), _root_.Spec.inv s = true →\n    \
    _root_.Spec.validResult (_root_.Spec.{trans} s e) = true ∧ _root_.Spec.post s e (_root_.Spec.{trans} s e) = true\n\n\
end Spec\n"
    )
}

fn render_audit_module(ir: &IrDocument, header: &str) -> String {
    let target = &ir.target_id;
    let trans = &ir.transition.name;
    // Keep indentation/formatting uniform and LF-terminated across OSes.
    format!(
        r#"{header}
import Lean
import Generated.Goals
import Proofs.{target}

-- Kernel compile-time goal type checks (docs/SPEC.md §5 item 2)
example : Spec.InitGoal := Spec.init_ok
example : Spec.StepGoal := Spec.step_ok

namespace BridgeAudit

open Lean

def allowedAxioms : Array Name := #[
  `propext,
  `Classical.choice,
  `Quot.sound
]

structure RootSpec where
  name : Name
  expectedModule : Name
  kind : String
  checkComputable : Bool

def rootSpecs : Array RootSpec := #[
  {{ name := `Spec.init_ok,     expectedModule := `Proofs.{target},  kind := "theorem",    checkComputable := false }},
  {{ name := `Spec.step_ok,     expectedModule := `Proofs.{target},  kind := "theorem",    checkComputable := false }},
  {{ name := `Spec.initial,     expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.inv,         expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.{trans},     expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.post,        expectedModule := `Models.{target},  kind := "definition", checkComputable := true }},
  {{ name := `Spec.validResult, expectedModule := `Generated.Goals, kind := "definition", checkComputable := true }},
  {{ name := `Spec.InitGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false }},
  {{ name := `Spec.StepGoal,    expectedModule := `Generated.Goals, kind := "prop",       checkComputable := false }}
]

def collectProjectModules (env : Environment) (localLibReal : System.FilePath) : IO NameSet := do
  let sep := System.FilePath.pathSeparator.toString
  let rawPrefix := localLibReal.toString
  let prefixStr := if rawPrefix.endsWith sep then rawPrefix else rawPrefix ++ sep
  let mut mods : NameSet := {{}}
  for modName in env.allImportedModuleNames do
    if modName == `Generated.Audit || modName == `Generated.Oracle then
      continue
    try
      let oleanPath ← Lean.findOLean modName
      let realOlean ← IO.FS.realPath oleanPath
      if realOlean.toString.startsWith prefixStr then
        mods := mods.insert modName
    catch _ =>
      pure ()
  return mods

def moduleNameOf (env : Environment) (declName : Name) : Option Name :=
  match env.getModuleIdxFor? declName with
  | some idx =>
    let mods := env.allImportedModuleNames
    mods[idx.toNat]?
  | none => none

def cinfoKind (c : ConstantInfo) : String :=
  match c with
  | .axiomInfo _  => "axiom"
  | .defnInfo _   => "definition"
  | .thmInfo _    => "theorem"
  | .opaqueInfo _ => "opaque"
  | .quotInfo _   => "quot"
  | .inductInfo _ => "inductive"
  | .ctorInfo _   => "ctor"
  | .recInfo _    => "recursor"

def collectReachableProjectConsts
    (env : Environment) (projectMods : NameSet) (roots : Array Name) : Array Name := Id.run do
  let mut visited : NameSet := {{}}
  let mut stack : List Name := roots.toList
  let mut result : Array Name := #[]
  while !stack.isEmpty do
    match stack with
    | [] => break
    | cur :: rest =>
      stack := rest
      if visited.contains cur then
        continue
      visited := visited.insert cur
      if let some modName := moduleNameOf env cur then
        if projectMods.contains modName then
          result := result.push cur
      if let some cinfo := env.find? cur then
        let mut deps : NameSet := {{}}
        for d in cinfo.type.getUsedConstants do
          deps := deps.insert d
        match cinfo with
        | .defnInfo v   => for d in v.value.getUsedConstants do deps := deps.insert d
        | .thmInfo v    => for d in v.value.getUsedConstants do deps := deps.insert d
        | .opaqueInfo v => for d in v.value.getUsedConstants do deps := deps.insert d
        | .inductInfo v => for d in v.ctors do deps := deps.insert d
        | _             => pure ()
        for d in deps.toList do
          if !visited.contains d then
            stack := d :: stack
  return result

def jsonViolation (name modName kind detail : String) : Json :=
  Json.mkObj [
    ("name", Json.str name),
    ("module", Json.str modName),
    ("kind", Json.str kind),
    ("detail", Json.str detail)
  ]

def checkDeclOverrides
    (env : Environment) (declName : Name) (cinfo : ConstantInfo) (modStr : String) :
    Array Json := Id.run do
  let mut out : Array Json := #[]
  if cinfo.isUnsafe then
    out := out.push (jsonViolation declName.toString modStr "unsafe" "declaration is unsafe")
  if cinfo.isPartial then
    out := out.push (jsonViolation declName.toString modStr "partial" "declaration is partial")
  if let .opaqueInfo _ := cinfo then
    out := out.push (jsonViolation declName.toString modStr "opaque" "declaration is opaque or partial-compiled")
  if let some impl := Lean.Compiler.getImplementedBy? env declName then
    out := out.push (jsonViolation declName.toString modStr "implemented_by" s!"overridden via @[implemented_by {{impl}}]")
  if Lean.isExtern env declName then
    out := out.push (jsonViolation declName.toString modStr "extern" "overridden via @[extern]")
  if Lean.Compiler.hasCSimpAttribute env declName then
    out := out.push (jsonViolation declName.toString modStr "csimp" "marked with @[csimp]")
  return out

def runAudit (env : Environment) (localLibReal : System.FilePath) : IO (Bool × Json) := do
  let projectMods ← collectProjectModules env localLibReal
  let mut passed := true
  let mut symbolJson : Array Json := #[]
  let mut violations : Array Json := #[]
  let mut execRoots : Array Name := #[]

  for spec in rootSpecs do
    match env.find? spec.name with
    | none =>
      passed := false
      violations := violations.push (jsonViolation spec.name.toString "<missing>" "missing_symbol" "required symbol missing from environment")
      symbolJson := symbolJson.push <| Json.mkObj [
        ("name", Json.str spec.name.toString),
        ("kind", Json.str spec.kind),
        ("axioms", Json.arr #[]),
        ("disallowed_axioms", Json.arr #[Json.str "<missing>"])
      ]
    | some cinfo =>
      let modOpt := moduleNameOf env spec.name
      let modStr := modOpt.map Name.toString |>.getD "<unknown>"
      if modOpt != some spec.expectedModule then
        passed := false
        violations := violations.push (jsonViolation spec.name.toString modStr "wrong_module" s!"expected module {{spec.expectedModule}}, got {{modStr}}")
      if spec.checkComputable then
        execRoots := execRoots.push spec.name
      let ctx : Core.Context := {{ fileName := "<audit>", fileMap := FileMap.ofString "" }}
      let axioms ← Core.CoreM.toIO' (Lean.collectAxioms spec.name) ctx {{ env := env }}
      let axiomNames := axioms.map Name.toString
      let disallowed := axioms.filter fun ax => !allowedAxioms.contains ax
      if !disallowed.isEmpty then
        passed := false
      symbolJson := symbolJson.push <| Json.mkObj [
        ("name", Json.str spec.name.toString),
        ("kind", Json.str (cinfoKind cinfo)),
        ("axioms", Json.arr (axiomNames.map Json.str)),
        ("disallowed_axioms", Json.arr (disallowed.map (Json.str ∘ Name.toString)))
      ]

  let execReachable := collectReachableProjectConsts env projectMods execRoots
  for declName in execReachable do
    if let some (.defnInfo _) := env.find? declName then
      if Lean.isNoncomputable env declName then
        passed := false
        let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
        violations := violations.push (jsonViolation declName.toString modStr "noncomputable" "executable definition is marked noncomputable")

  let allDecls := env.constants.fold (init := (#[] : Array (Name × ConstantInfo))) fun acc n c =>
    match moduleNameOf env n with
    | some modName => if projectMods.contains modName then acc.push (n, c) else acc
    | none => acc

  for (declName, cinfo) in allDecls do
    let modStr := (moduleNameOf env declName).map Name.toString |>.getD "<unknown>"
    let declViolations := checkDeclOverrides env declName cinfo modStr
    if !declViolations.isEmpty then
      passed := false
      violations := violations ++ declViolations

  let report := Json.mkObj [
    ("schema_version", Json.num 1),
    ("target", Json.str "{target}"),
    ("lean_version", Json.str Lean.versionString),
    ("passed", Json.bool passed),
    ("allowed_axioms", Json.arr (allowedAxioms.map (Json.str ∘ Name.toString))),
    ("symbols", Json.arr symbolJson),
    ("violations", Json.arr violations)
  ]
  return (passed, report)

end BridgeAudit

unsafe def main : IO UInt32 := do
  let sysroot ← Lean.findSysroot
  let cwd ← IO.currentDir
  let localLib := cwd / ".lake" / "build" / "lib" / "lean"
  let localLibReal ← try IO.FS.realPath localLib catch _ => pure localLib
  Lean.initSearchPath sysroot [localLib]
  Lean.enableInitializersExecution
  let env ← Lean.importModules #[{{ module := `Generated.Goals }}, {{ module := `Proofs.{target} }}] {{}} (loadExts := true)
  let (passed, report) ← BridgeAudit.runAudit env localLibReal
  let out ← IO.getStdout
  out.putStrLn report.compress
  out.flush
  return if passed then 0 else 2
"#
    )
}

fn render_placeholder_expr(
    type_map: &BTreeMap<&str, &IrTypeDef>,
    ty_ref: &IrTypeRef,
    depth: usize,
) -> String {
    if depth > type_map.len() + 1 {
        return "sorry".to_owned();
    }
    match ty_ref {
        IrTypeRef::Primitive(IrPrimitive::Bool) => "false".to_owned(),
        IrTypeRef::Primitive(_) => "0".to_owned(),
        IrTypeRef::Option(_) => "none".to_owned(),
        IrTypeRef::Vec { .. } => "[]".to_owned(),
        IrTypeRef::String(_) => "\"\"".to_owned(),
        IrTypeRef::Model(name) => {
            let Some(def) = type_map.get(name.as_str()) else {
                return "sorry".to_owned();
            };
            match &def.kind {
                IrTypeKind::Struct { fields } => {
                    let assigns: Vec<String> = fields
                        .iter()
                        .map(|f| {
                            format!(
                                "{} := {}",
                                f.name,
                                render_placeholder_expr(type_map, &f.ty, depth + 1)
                            )
                        })
                        .collect();
                    format!("{{ {} }}", assigns.join(", "))
                }
                IrTypeKind::Enum { variants } => {
                    let Some(first) = variants.first() else {
                        return "sorry".to_owned();
                    };
                    if let Some(fields) = &first.fields {
                        let args = fields
                            .fields()
                            .iter()
                            .map(|field| render_placeholder_expr(type_map, &field.ty, depth + 1))
                            .collect::<Vec<_>>()
                            .join(" ");
                        return format!("(_root_.Spec.{name}.{} {args})", first.name);
                    }
                    match &first.payload {
                        None => format!("_root_.Spec.{name}.{}", first.name),
                        Some(payload_ty) => format!(
                            "(_root_.Spec.{name}.{} {})",
                            first.name,
                            render_placeholder_expr(type_map, payload_ty, depth + 1)
                        ),
                    }
                }
            }
        }
    }
}

fn render_models_scaffold(ir: &IrDocument) -> String {
    let target = &ir.target_id;
    let state = &ir.transition.state_type;
    let event = &ir.transition.event_type;
    let err = &ir.transition.error_type;
    let trans = &ir.transition.name;
    let type_map: BTreeMap<&str, &IrTypeDef> =
        ir.types.iter().map(|t| (t.name.as_str(), t)).collect();
    // Avoid `sorry` in nullary `def initial` so compiled native `audit` does not panic at C startup
    // while `inv`, `<trans>`, `post`, `init_ok`, and `step_ok` still fail Audit with `sorryAx`.
    let initial_expr = render_placeholder_expr(&type_map, &IrTypeRef::Model(state.clone()), 0);

    format!(
        "-- User-owned specification model for {target}.\n\
-- Replace all TODO placeholders and `sorry`s with your domain model matching the Rust target.\n\
import Generated.{target}\n\n\
namespace Spec\n\n\
def initial : {state} :=\n  \
  -- TODO: verify/replace with your domain's initial state (`inv initial = true`).\n  \
  {initial_expr}\n\n\
def inv (_s : {state}) : Bool :=\n  \
  -- TODO: define the boolean state invariant.\n  \
  sorry\n\n\
def {trans} (_s : {state}) (_e : {event}) : Except {err} {state} :=\n  \
  -- TODO: define the deterministic reference transition (`Step`).\n  \
  sorry\n\n\
def post (_s : {state}) (_e : {event}) (_r : Except {err} {state}) : Bool :=\n  \
  -- TODO: define the executable postcondition.\n  \
  sorry\n\n\
end Spec\n"
    )
}

fn render_proofs_scaffold(ir: &IrDocument) -> String {
    let target = &ir.target_id;
    format!(
        "-- User-owned formal proofs for {target}.\n\
-- Replace every `sorry` with kernel-checked proofs of `InitGoal` and `StepGoal`.\n\
import Generated.Goals\n\n\
namespace Spec\n\n\
theorem init_ok : InitGoal := by\n  \
  -- TODO: prove `inv initial = true`.\n  \
  sorry\n\n\
theorem step_ok : StepGoal := by\n  \
  -- TODO: prove invariant preservation and `post` for all valid `(s, e)`.\n  \
  sorry\n\n\
end Spec\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::{extract_from_str, ExtractContext};
    use crate::ir::{
        IrEnumVariant, IrMappingRules, IrStructField, IrTransition, IR_SCHEMA_VERSION,
    };

    fn extract_vault() -> (IrDocument, String) {
        let src = r#"
/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct State {
    pub core: Inner,
    pub UInt8: u8,
    pub extra_byte: u8,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub struct Inner {
    pub armed: bool,
    pub Inner: bool,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Event {
    Arm,
    Disarm,
}

/// @lean_bridge model
#[derive(Clone, Debug)]
pub enum Error {
    Locked(u16),
    InnerErr(Inner),
}

/// @lean_bridge transition
pub fn apply_event(s: State, _e: Event) -> Result<State, Error> {
    Ok(s)
}
"#;
        let ctx = ExtractContext {
            target_id: "Vault".to_owned(),
            crate_name: "vault_crate".to_owned(),
            module: "vault".to_owned(),
            source_rel_path: "src/vault.rs".to_owned(),
        };
        let ext = extract_from_str(src, &ctx).unwrap();
        (ext.ir, ext.ir_digest)
    }

    #[test]
    fn generates_deterministic_toposorted_modules_with_root_qualification_and_parameterization() {
        let (ir, digest) = extract_vault();
        let a = generate_lean_bundle(&ir, &digest).unwrap();
        let b = generate_lean_bundle(&ir, &digest).unwrap();
        assert_eq!(a, b);

        for file in a.managed_files.values() {
            let s = std::str::from_utf8(&file.content).unwrap();
            assert!(!s.contains('\r'));
            assert!(s.ends_with('\n'));
            assert!(
                s.starts_with("-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=")
            );
        }
        for scaffold in a.scaffold_files.values() {
            let s = std::str::from_utf8(&scaffold.content).unwrap();
            assert!(!s.contains("@lean-bridge:managed"));
            assert!(s.contains("sorry"));
        }

        let vault_lean =
            std::str::from_utf8(&a.managed_files["Generated/Vault.lean"].content).unwrap();
        // `Inner` must be emitted before `State` despite forward reference in source.
        let inner_pos = vault_lean.find("structure Inner where").unwrap();
        let state_pos = vault_lean.find("structure State where").unwrap();
        assert!(inner_pos < state_pos);
        // Earlier field `UInt8` shadows `UInt8` for `extra_byte`.
        assert!(vault_lean.contains("extra_byte : _root_.UInt8"));
        assert!(vault_lean.contains("| Locked (value : UInt16)"));
        assert!(vault_lean.contains("| InnerErr (value : Inner)"));
        assert!(vault_lean.contains("abbrev Step := State → Event → Except Error State"));

        let goals_lean =
            std::str::from_utf8(&a.managed_files["Generated/Goals.lean"].content).unwrap();
        assert!(goals_lean.contains("import Models.Vault"));
        assert!(goals_lean.contains("_root_.Spec.apply_event s e"));

        let audit_lean =
            std::str::from_utf8(&a.managed_files["Generated/Audit.lean"].content).unwrap();
        assert!(audit_lean.contains("import Proofs.Vault"));
        assert!(audit_lean.contains("`Proofs.Vault"));
        assert!(audit_lean.contains("`Models.Vault"));
        assert!(audit_lean.contains("`Spec.apply_event"));
        assert!(audit_lean.contains("(\"target\", Json.str \"Vault\")"));
        assert!(audit_lean.contains("System.FilePath.pathSeparator.toString"));

        // Verify BridgeCodec & Generated/Oracle.lean emission and totality invariants
        assert_eq!(a.managed_files.len(), 4);
        assert!(vault_lean.contains("namespace BridgeCodec"));
        assert!(vault_lean.contains("def decodeType_State"));
        assert!(vault_lean.contains("def encodeType_Error"));
        assert!(vault_lean.contains("_root_.Spec.Error.InnerErr"));
        assert!(vault_lean.contains("expectExactFields j [\"tag\"]"));
        assert!(vault_lean.contains("expectExactFields j [\"tag\", \"value\"]"));
        for forbidden in ["partial ", "unsafe ", "opaque ", "noncomputable "] {
            assert!(
                !vault_lean.contains(forbidden),
                "Generated/<Target>.lean must remain total/computable, found '{forbidden}'"
            );
        }

        let oracle_lean =
            std::str::from_utf8(&a.managed_files["Generated/Oracle.lean"].content).unwrap();
        assert!(oracle_lean.contains("_root_.BridgeCodec.parseStrictJson"));
        assert!(oracle_lean.contains("_root_.BridgeCodec.decodeType_State"));
        assert!(oracle_lean.contains("_root_.BridgeCodec.decodeType_Event"));
        assert!(oracle_lean.contains("_root_.BridgeCodec.encodeResult"));
        assert!(oracle_lean.contains("_root_.Spec.apply_event s e"));
        assert!(oracle_lean.contains(&format!("expectedDigest : String := \"{digest}\"")));

        let models_lean =
            std::str::from_utf8(&a.scaffold_files["Models/Vault.lean"].content).unwrap();
        assert!(models_lean.contains("def apply_event"));
        assert!(models_lean.contains(
            "{ core := { armed := false, Inner := false }, UInt8 := 0, extra_byte := 0 }"
        ));
    }

    #[test]
    fn rejects_ir_names_and_shapes_that_cannot_generate_lean() {
        let (ir, digest) = extract_vault();
        let err = generate_lean_bundle(&ir, &"z".repeat(64)).unwrap_err();
        assert!(err.to_string().contains("hex SHA-256"));

        type InvalidModel = (&'static str, fn(&mut IrDocument));
        let cases: [InvalidModel; 16] = [
            ("target.id", |ir| ir.target_id = "bad-target".into()),
            ("target.id", |ir| ir.target_id = "Oracle".into()),
            ("target.id", |ir| ir.target_id = "UInt8".into()),
            ("transition name", |ir| {
                ir.transition.name = "bad-step".into()
            }),
            ("transition name", |ir| ir.transition.name = "UInt8".into()),
            ("model type", |ir| ir.types[0].name = "bad-type".into()),
            ("model type", |ir| ir.types[0].name = "UInt8".into()),
            ("collides with transition", |ir| {
                ir.types[0].name = ir.transition.name.clone()
            }),
            ("duplicate model type", |ir| {
                ir.types.push(ir.types[0].clone())
            }),
            ("cannot be empty", |ir| {
                ir.types[0].kind = IrTypeKind::Struct { fields: Vec::new() }
            }),
            ("cannot be empty", |ir| {
                ir.types[0].kind = IrTypeKind::Enum {
                    variants: Vec::new(),
                }
            }),
            ("struct field", |ir| {
                ir.types[0].kind = IrTypeKind::Struct {
                    fields: vec![IrStructField {
                        name: "bad-field".into(),
                        ty: IrTypeRef::Primitive(IrPrimitive::Bool),
                    }],
                }
            }),
            ("enum variant", |ir| {
                ir.types[0].kind = IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "Valid".into(),
                        payload: None,
                        fields: Some(crate::ir::IrVariantFields::Named(Vec::new())),
                    }],
                }
            }),
            ("struct field", |ir| {
                ir.types[0].kind = IrTypeKind::Struct {
                    fields: vec![IrStructField {
                        name: "mk".into(),
                        ty: IrTypeRef::Primitive(IrPrimitive::Bool),
                    }],
                }
            }),
            ("enum variant", |ir| {
                ir.types[0].kind = IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "bad-variant".into(),
                        payload: None,
                        fields: None,
                    }],
                }
            }),
            ("enum variant", |ir| {
                ir.types[0].kind = IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "recOn".into(),
                        payload: None,
                        fields: None,
                    }],
                }
            }),
        ];
        for (message, change) in cases {
            let mut candidate = ir.clone();
            change(&mut candidate);
            let err = generate_lean_bundle(&candidate, &digest).unwrap_err();
            assert_eq!(err.exit_code(), ExitCode::ConfigOrSyntaxError);
            assert!(err.to_string().contains(message), "{err}");
        }
    }

    #[test]
    fn rejects_invalid_cycles_unknown_refs_and_reserved_names() {
        let (mut ir, digest) = extract_vault();
        assert_eq!(
            generate_lean_bundle(&ir, "short").unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let mut cycle_ir = ir.clone();
        cycle_ir.types = vec![
            IrTypeDef {
                name: "State".to_owned(),
                kind: IrTypeKind::Struct {
                    fields: vec![IrStructField {
                        name: "next".to_owned(),
                        ty: IrTypeRef::Model("State".to_owned()),
                    }],
                },
            },
            IrTypeDef {
                name: "Event".to_owned(),
                kind: IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "Go".to_owned(),
                        payload: None,
                        fields: None,
                    }],
                },
            },
            IrTypeDef {
                name: "Error".to_owned(),
                kind: IrTypeKind::Enum {
                    variants: vec![IrEnumVariant {
                        name: "Fail".to_owned(),
                        payload: None,
                        fields: None,
                    }],
                },
            },
        ];
        cycle_ir.transition = IrTransition {
            name: "step".to_owned(),
            state_type: "State".to_owned(),
            event_type: "Event".to_owned(),
            error_type: "Error".to_owned(),
        };
        assert_eq!(
            generate_lean_bundle(&cycle_ir, &digest)
                .unwrap_err()
                .exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        ir.transition.state_type = "MissingState".to_owned();
        assert_eq!(
            generate_lean_bundle(&ir, &digest).unwrap_err().exit_code(),
            ExitCode::ConfigOrSyntaxError
        );

        let _ = (IR_SCHEMA_VERSION, IrMappingRules::mvp_v1(), IrPrimitive::U8);
    }
}
