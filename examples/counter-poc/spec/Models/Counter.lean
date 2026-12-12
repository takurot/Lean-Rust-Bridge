import Generated.Counter

namespace Spec

def initial : State :=
  { count := 0 }

def inv (s : State) : Bool :=
  s.count <= 3

def step : Step
  | s, .Inc =>
    if s.count < 3 then
      .ok { count := s.count + 1 }
    else
      .error .Full
  | s, .Dec =>
    if s.count > 0 then
      .ok { count := s.count - 1 }
    else
      .error .Empty

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  let c : Nat := s.count.toNat
  if c > 3 then
    false
  else
    match e with
    | .Inc =>
      if c < 3 then
        match r with
        | .ok t => t.count.toNat == c + 1
        | .error _ => false
      else
        match r with
        | .error .Full => true
        | _ => false
    | .Dec =>
      if c > 0 then
        match r with
        | .ok t => t.count.toNat == c - 1
        | .error _ => false
      else
        match r with
        | .error .Empty => true
        | _ => false

end Spec
