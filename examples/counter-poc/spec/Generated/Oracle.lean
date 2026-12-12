import Generated.Goals
import Lean.Data.Json

namespace BridgeOracle

open Lean

private def skipWs (bytes : ByteArray) (pos : Nat) : Nat :=
  if h : pos < bytes.size then
    let b := bytes[pos]
    if b == 0x20 || b == 0x09 || b == 0x0D || b == 0x0A then skipWs bytes (pos + 1) else pos
  else pos
termination_by bytes.size - pos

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

private partial def parseStrLoop (bytes : ByteArray) (pos : Nat) (acc : ByteArray) :
    Except String (String × Nat) :=
  if h : pos < bytes.size then
    let b := bytes[pos]
    if b == 0x22 then
      match String.fromUTF8? acc with
      | some s => .ok (s, pos + 1)
      | none => .error "invalid UTF-8 in string"
    else if b == 0x5C then
      if pos + 1 < bytes.size then
        let esc := bytes[pos + 1]!
        match esc with
        | 0x22 => parseStrLoop bytes (pos + 2) (acc.push 0x22)
        | 0x5C => parseStrLoop bytes (pos + 2) (acc.push 0x5C)
        | 0x2F => parseStrLoop bytes (pos + 2) (acc.push 0x2F)
        | 0x62 => parseStrLoop bytes (pos + 2) (acc.push 0x08)
        | 0x66 => parseStrLoop bytes (pos + 2) (acc.push 0x0C)
        | 0x6E => parseStrLoop bytes (pos + 2) (acc.push 0x0A)
        | 0x72 => parseStrLoop bytes (pos + 2) (acc.push 0x0D)
        | 0x74 => parseStrLoop bytes (pos + 2) (acc.push 0x09)
        | 0x75 => do
          let (code, nextPos) ← parseHex4 bytes (pos + 2)
          if 0xD800 ≤ code && code ≤ 0xDBFF then
            if nextPos + 2 ≤ bytes.size && bytes[nextPos]! == 0x5C && bytes[nextPos + 1]! == 0x75 then
              let (low, afterLow) ← parseHex4 bytes (nextPos + 2)
              if 0xDC00 ≤ low && low ≤ 0xDFFF then
                let cp := 0x10000 + ((code - 0xD800) * 1024 + (low - 0xDC00))
                let s := String.singleton (Char.ofNat cp)
                parseStrLoop bytes afterLow (acc ++ s.toUTF8)
              else .error "invalid low surrogate"
            else .error "unpaired high surrogate"
          else if 0xDC00 ≤ code && code ≤ 0xDFFF then
            .error "unexpected low surrogate"
          else
            let s := String.singleton (Char.ofNat code)
            parseStrLoop bytes nextPos (acc ++ s.toUTF8)
        | _ => .error "invalid string escape"
      else .error "unterminated escape"
    else if b < 0x20 then .error "unescaped control character"
    else parseStrLoop bytes (pos + 1) (acc.push b)
  else .error "unterminated string"

private def parseStringStart (bytes : ByteArray) (pos : Nat) : Except String (String × Nat) :=
  if h : pos < bytes.size then
    if bytes[pos] == 0x22 then parseStrLoop bytes (pos + 1) ByteArray.empty
    else .error "expected '\"'"
  else .error "expected string"

private def skipDigits (bytes : ByteArray) (pos : Nat) : Nat :=
  if h : pos < bytes.size then
    let b := bytes[pos]
    if 0x30 ≤ b && b ≤ 0x39 then skipDigits bytes (pos + 1) else pos
  else pos
termination_by bytes.size - pos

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

private def expectBytes (bytes : ByteArray) (pos : Nat) (lit : ByteArray) : Except String Nat :=
  if pos + lit.size > bytes.size then .error "unexpected EOF in literal"
  else
    let rec loop (i : Nat) : Bool :=
      if i < lit.size then
        if bytes[pos + i]! == lit[i]! then loop (i + 1) else false
      else true
    if loop 0 then .ok (pos + lit.size) else .error "invalid literal"

mutual
  private partial def parseVal (bytes : ByteArray) (depth : Nat) (pos : Nat) : Except String Nat := do
    if depth > 128 then .error "max JSON depth exceeded"
    let p := skipWs bytes pos
    if h : p < bytes.size then
      let b := bytes[p]
      if b == 0x7B then parseObj bytes (depth + 1) (p + 1)
      else if b == 0x5B then parseArr bytes (depth + 1) (p + 1)
      else if b == 0x22 then return (← parseStringStart bytes p).2
      else if b == 0x74 then expectBytes bytes p "true".toUTF8
      else if b == 0x66 then expectBytes bytes p "false".toUTF8
      else if b == 0x6E then expectBytes bytes p "null".toUTF8
      else if b == 0x2D || (0x30 ≤ b && b ≤ 0x39) then parseNumber bytes p
      else .error "unexpected token"
    else .error "unexpected EOF"

  private partial def parseObj (bytes : ByteArray) (depth : Nat) (pos0 : Nat) : Except String Nat := do
    if depth > 128 then .error "max JSON depth exceeded"
    let p := skipWs bytes pos0
    if p < bytes.size && bytes[p]! == 0x7D then return p + 1
    let mut keys : List String := []
    let mut cur := p
    repeat do
      cur := skipWs bytes cur
      let (k, afterK) ← parseStringStart bytes cur
      if keys.contains k then
        throw s!"duplicate object key: {k}"
      keys := k :: keys
      let afterWs1 := skipWs bytes afterK
      if !(afterWs1 < bytes.size && bytes[afterWs1]! == 0x3A) then
        throw "expected ':'"
      let afterVal ← parseVal bytes depth (afterWs1 + 1)
      let afterWs2 := skipWs bytes afterVal
      if h : afterWs2 < bytes.size then
        let sep := bytes[afterWs2]
        if sep == 0x2C then
          cur := afterWs2 + 1
        else if sep == 0x7D then
          return afterWs2 + 1
        else
          throw "expected ',' or '}'"
      else throw "unterminated object"
    throw "unreachable"

  private partial def parseArr (bytes : ByteArray) (depth : Nat) (pos0 : Nat) : Except String Nat := do
    if depth > 128 then .error "max JSON depth exceeded"
    let p := skipWs bytes pos0
    if p < bytes.size && bytes[p]! == 0x5D then return p + 1
    let mut cur := p
    repeat do
      let afterVal ← parseVal bytes depth cur
      let afterWs := skipWs bytes afterVal
      if h : afterWs < bytes.size then
        let sep := bytes[afterWs]
        if sep == 0x2C then
          cur := afterWs + 1
        else if sep == 0x5D then
          return afterWs + 1
        else
          throw "expected ',' or ']'"
      else throw "unterminated array"
    throw "unreachable"
end

/-- Strictly validates RFC 8259 JSON syntax, depth <= 128, and rejects duplicate keys at every depth. -/
def validateNoDuplicateKeys (input : String) : Except String Unit := do
  let bytes := input.toUTF8
  let endPos ← parseVal bytes 0 0
  if skipWs bytes endPos != bytes.size then
    .error "trailing characters after JSON"
  else
    .ok ()

def parseStrictJson (line : String) : Except String Json := do
  validateNoDuplicateKeys line
  Json.parse line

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

def getStrField (pairs : List (String × Json)) (key : String) : Except String String :=
  match pairs.find? (·.1 == key) with
  | some (_, .str s) => .ok s
  | some _ => .error s!"field '{key}' must be a string"
  | none => .error s!"missing field '{key}'"

def getObjField (pairs : List (String × Json)) (key : String) : Except String Json :=
  match pairs.find? (·.1 == key) with
  | some (_, v@(.obj _)) => .ok v
  | some _ => .error s!"field '{key}' must be an object"
  | none => .error s!"missing field '{key}'"

def getNatField (pairs : List (String × Json)) (key : String) : Except String Nat :=
  match pairs.find? (·.1 == key) with
  | some (_, .num n) =>
    if n.exponent == 0 && n.mantissa >= 0 then .ok n.mantissa.toNat
    else .error s!"field '{key}' must be a non-negative integer"
  | some _ => .error s!"field '{key}' must be a JSON number"
  | none => .error s!"missing field '{key}'"

def parseCanonicalUInt8 (s : String) : Except String UInt8 := do
  if s.isEmpty then throw "empty integer string"
  let bs := s.toUTF8
  if s != "0" then
    if bs[0]! == 0x30 then throw s!"leading zero in integer string: {s}"
  let mut acc : Nat := 0
  for i in [:bs.size] do
    let b := bs[i]!
    if !(0x30 ≤ b && b ≤ 0x39) then
      throw s!"non-digit in integer string: {s}"
    acc := acc * 10 + (b.toNat - 0x30)
    if acc > 255 then
      throw s!"UInt8 out of range: {s}"
  .ok (UInt8.ofNat acc)

def decodeState (j : Json) : Except String Spec.State := do
  let pairs ← expectExactFields j ["count"]
  let countStr ← getStrField pairs "count"
  let count ← parseCanonicalUInt8 countStr
  .ok { count }

def encodeState (s : Spec.State) : Json :=
  Json.mkObj [("count", Json.str (toString s.count.toNat))]

def decodeEvent (j : Json) : Except String Spec.Event := do
  let pairs ← expectExactFields j ["tag"]
  match ← getStrField pairs "tag" with
  | "Inc" => .ok .Inc
  | "Dec" => .ok .Dec
  | other => .error s!"unknown Event tag: {other}"

def decodeError (j : Json) : Except String Spec.Error := do
  let pairs ← expectExactFields j ["tag"]
  match ← getStrField pairs "tag" with
  | "Full" => .ok .Full
  | "Empty" => .ok .Empty
  | other => .error s!"unknown Error tag: {other}"

def encodeError (e : Spec.Error) : Json :=
  let tag := match e with
    | .Full => "Full"
    | .Empty => "Empty"
  Json.mkObj [("tag", Json.str tag)]

def decodeResult (j : Json) : Except String (Except Spec.Error Spec.State) := do
  match j with
  | .obj kvs =>
    let pairs := kvs.toList
    match pairs with
    | [("ok", v)] => .ok (.ok (← decodeState v))
    | [("err", v)] => .ok (.error (← decodeError v))
    | _ => .error "result object must contain exactly one key: 'ok' or 'err'"
  | _ => .error "expected JSON object for result"

def encodeResult (r : Except Spec.Error Spec.State) : Json :=
  match r with
  | .ok s => Json.mkObj [("ok", encodeState s)]
  | .error e => Json.mkObj [("err", encodeError e)]

def expectedTarget : String := "Counter"
def expectedDigest : String := "phase0-counter-v1"

def maxLineBytes : Nat := 1024 * 1024

def handleLine (handshaked : Bool) (line : String) : Except String (Bool × Json) := do
  if line.toUTF8.size > maxLineBytes then
    throw s!"request line exceeded {maxLineBytes} bytes"
  let root ← parseStrictJson line
  let obj ← match root with
    | .obj kvs => .ok kvs.toList
    | _ => .error "request must be a JSON object"
  let v ← getNatField obj "v"
  if v != 1 then throw s!"unsupported protocol version: {v}"
  let id ← getNatField obj "id"
  let op ← getStrField obj "op"
  match op with
  | "handshake" =>
    if handshaked then throw "duplicate handshake"
    let _ ← expectExactFields root ["v", "id", "op", "target", "ir_digest"]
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
    .ok (ok, resp)
  | "validate" =>
    if !handshaked then throw "handshake required before validate"
    let _ ← expectExactFields root ["v", "id", "op", "state"]
    let stateJson ← getObjField obj "state"
    let s ← decodeState stateJson
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool (Spec.inv s))
    ]
    .ok (true, resp)
  | "check" =>
    if !handshaked then throw "handshake required before check"
    let _ ← expectExactFields root ["v", "id", "op", "state", "event", "actual"]
    let s ← decodeState (← getObjField obj "state")
    let e ← decodeEvent (← getObjField obj "event")
    let actual ← decodeResult (← getObjField obj "actual")
    let valid := Spec.inv s
    let expected := Spec.step s e
    let expectedValid := Spec.validResult expected
    let expectedPost := Spec.post s e expected
    let actualValid := Spec.validResult actual
    let postOk := Spec.post s e actual
    let resp := Json.mkObj [
      ("v", Json.num 1),
      ("id", Json.num id),
      ("valid", Json.bool valid),
      ("expected", encodeResult expected),
      ("expectedValid", Json.bool expectedValid),
      ("expectedPost", Json.bool expectedPost),
      ("actualValid", Json.bool actualValid),
      ("post", Json.bool postOk)
    ]
    .ok (true, resp)
  | other => .error s!"unknown op: {other}"

end BridgeOracle

partial def loop (stdin stdout stderr : IO.FS.Stream) (handshaked : Bool) : IO UInt32 := do
  let raw ← stdin.getLine
  if raw.isEmpty then
    return 0
  let trimmed := raw.trimAscii.toString
  if trimmed.isEmpty then
    loop stdin stdout stderr handshaked
  else
    match BridgeOracle.handleLine handshaked trimmed with
    | .ok (nextHandshaked, resp) =>
      stdout.putStrLn resp.compress
      stdout.flush
      loop stdin stdout stderr nextHandshaked
    | .error msg =>
      stderr.putStrLn s!"oracle protocol error: {msg}"
      stderr.flush
      return 1

def main : IO UInt32 := do
  loop (← IO.getStdin) (← IO.getStdout) (← IO.getStderr) false
