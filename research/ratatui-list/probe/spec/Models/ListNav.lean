import Generated.ListNav

namespace Spec

def initial : State := ⟨0, 0⟩

def inv (s : State) : Bool :=
  decide (s.items <= 3) && decide (s.selection <= s.items)

def step : Step
  | s, .Next =>
    .ok { s with selection := UInt8.ofNat (min s.items.toNat (s.selection.toNat + 1)) }

def post (s : State) (e : Event) (r : Except Error State) : Bool :=
  match e, r with
  | .Next, .ok t =>
    let i := s.selection.toNat
    t.items == s.items &&
      t.selection.toNat == (if i < s.items.toNat then i + 1 else i)
  | _, .error _ => false

end Spec
