-- @lean-bridge:managed DO NOT EDIT (schema_version=1, ir_digest=1e0e146817d85b24cbfc60d617f7327013295dc91a4029cdc5462e763c6853f5)
import Lean.Data.Json

namespace Spec

inductive Phase where
  | Idle
  | Assigned
  | Executing
  | Paused
  | Completed
  | Failed
  | Cancelled
  deriving Repr, DecidableEq

structure State where
  phase : Phase
  priority : UInt8
  deriving Repr, DecidableEq

inductive Event where
  | Assign
  | Start
  | Pause
  | Resume
  | Complete
  | Fail
  | Cancel
  deriving Repr, DecidableEq

inductive Error where
  | AlreadyActive
  | TerminalTask
  | InvalidTransition
  deriving Repr, DecidableEq

abbrev Step := State → Event → Except Error State

end Spec

namespace BridgeCodec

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

def decodeType_Phase (j : Json) : Except String _root_.Spec.Phase := do
  let _lrb_pairs ← match j with
    | .obj kvs => .ok kvs.toList
    | _ => .error "expected JSON object"
  let _lrb_tag_json ← getField _lrb_pairs "tag"
  let _lrb_tag ← match _lrb_tag_json with
    | .str s => .ok s
    | _ => .error "field 'tag' must be a string"
  match _lrb_tag with
  | "Idle" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Idle
  | "Assigned" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Assigned
  | "Executing" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Executing
  | "Paused" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Paused
  | "Completed" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Completed
  | "Failed" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Failed
  | "Cancelled" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Phase.Cancelled
  | other => .error s!"unknown Phase tag: {other}"

def encodeType_Phase (_lrb_x : _root_.Spec.Phase) : Json :=
  match _lrb_x with
  | _root_.Spec.Phase.Idle => Json.mkObj [("tag", Json.str "Idle")]
  | _root_.Spec.Phase.Assigned => Json.mkObj [("tag", Json.str "Assigned")]
  | _root_.Spec.Phase.Executing => Json.mkObj [("tag", Json.str "Executing")]
  | _root_.Spec.Phase.Paused => Json.mkObj [("tag", Json.str "Paused")]
  | _root_.Spec.Phase.Completed => Json.mkObj [("tag", Json.str "Completed")]
  | _root_.Spec.Phase.Failed => Json.mkObj [("tag", Json.str "Failed")]
  | _root_.Spec.Phase.Cancelled => Json.mkObj [("tag", Json.str "Cancelled")]

def decodeType_State (j : Json) : Except String _root_.Spec.State := do
  let _lrb_pairs ← expectExactFields j ["phase", "priority"]
  let _lrb_j_0 ← getField _lrb_pairs "phase"
  let _lrb_f_0 ← decodeType_Phase _lrb_j_0
  let _lrb_j_1 ← getField _lrb_pairs "priority"
  let _lrb_f_1 ← decodeUInt8 _lrb_j_1
  .ok { phase := _lrb_f_0, priority := _lrb_f_1 }

def encodeType_State (_lrb_x : _root_.Spec.State) : Json :=
  Json.mkObj [("phase", encodeType_Phase _lrb_x.phase), ("priority", encodeUInt8 _lrb_x.priority)]

def decodeType_Event (j : Json) : Except String _root_.Spec.Event := do
  let _lrb_pairs ← match j with
    | .obj kvs => .ok kvs.toList
    | _ => .error "expected JSON object"
  let _lrb_tag_json ← getField _lrb_pairs "tag"
  let _lrb_tag ← match _lrb_tag_json with
    | .str s => .ok s
    | _ => .error "field 'tag' must be a string"
  match _lrb_tag with
  | "Assign" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Assign
  | "Start" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Start
  | "Pause" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Pause
  | "Resume" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Resume
  | "Complete" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Complete
  | "Fail" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Fail
  | "Cancel" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Event.Cancel
  | other => .error s!"unknown Event tag: {other}"

def encodeType_Event (_lrb_x : _root_.Spec.Event) : Json :=
  match _lrb_x with
  | _root_.Spec.Event.Assign => Json.mkObj [("tag", Json.str "Assign")]
  | _root_.Spec.Event.Start => Json.mkObj [("tag", Json.str "Start")]
  | _root_.Spec.Event.Pause => Json.mkObj [("tag", Json.str "Pause")]
  | _root_.Spec.Event.Resume => Json.mkObj [("tag", Json.str "Resume")]
  | _root_.Spec.Event.Complete => Json.mkObj [("tag", Json.str "Complete")]
  | _root_.Spec.Event.Fail => Json.mkObj [("tag", Json.str "Fail")]
  | _root_.Spec.Event.Cancel => Json.mkObj [("tag", Json.str "Cancel")]

def decodeType_Error (j : Json) : Except String _root_.Spec.Error := do
  let _lrb_pairs ← match j with
    | .obj kvs => .ok kvs.toList
    | _ => .error "expected JSON object"
  let _lrb_tag_json ← getField _lrb_pairs "tag"
  let _lrb_tag ← match _lrb_tag_json with
    | .str s => .ok s
    | _ => .error "field 'tag' must be a string"
  match _lrb_tag with
  | "AlreadyActive" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Error.AlreadyActive
  | "TerminalTask" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Error.TerminalTask
  | "InvalidTransition" =>
    let _ ← expectExactFields j ["tag"]
    .ok _root_.Spec.Error.InvalidTransition
  | other => .error s!"unknown Error tag: {other}"

def encodeType_Error (_lrb_x : _root_.Spec.Error) : Json :=
  match _lrb_x with
  | _root_.Spec.Error.AlreadyActive => Json.mkObj [("tag", Json.str "AlreadyActive")]
  | _root_.Spec.Error.TerminalTask => Json.mkObj [("tag", Json.str "TerminalTask")]
  | _root_.Spec.Error.InvalidTransition => Json.mkObj [("tag", Json.str "InvalidTransition")]

def decodeResult (j : Json) : Except String (Except _root_.Spec.Error _root_.Spec.State) := do
  match j with
  | .obj kvs =>
    match kvs.toList with
    | [("ok", v)] => .ok (.ok (← decodeType_State v))
    | [("err", v)] => .ok (.error (← decodeType_Error v))
    | _ => .error "result object must contain exactly one key: 'ok' or 'err'"
  | _ => .error "expected JSON object for result"

def encodeResult (_lrb_r : Except _root_.Spec.Error _root_.Spec.State) : Json :=
  match _lrb_r with
  | .ok _lrb_s => Json.mkObj [("ok", encodeType_State _lrb_s)]
  | .error _lrb_e => Json.mkObj [("err", encodeType_Error _lrb_e)]

end BridgeCodec
