# Proof patterns for state machines

Both patterns use the generated `InitGoal` and `StepGoal`. Read the actual goals in `spec/Generated/Goals.lean` before adapting a pattern. Keep the target's model, proof, and Lake module names aligned.

## Finite phase and event enums

Use this pattern when the transition branches on the current phase and event. Introduce the state, event, and invariant hypothesis. Destructure the state, then split on each constructor. Use the invariant hypothesis to simplify any guards on fields retained across the transition.

```lean
import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨phase, priority⟩
  simp only [inv] at hs
  cases phase <;> cases e <;> simp [step, validResult, post, Except.map, inv, hs]

end Spec
```

This template uses the [AMR task model](https://github.com/takurot/Lean-Rust-Bridge/blob/3642fad1427775733e1440e3ba540b063417d0c5/examples/amr-task-fsm/spec/Models/AmrTask.lean). Review idle, running, and error transitions against [the AMR proof](https://github.com/takurot/Lean-Rust-Bridge/blob/3642fad1427775733e1440e3ba540b063417d0c5/examples/amr-task-fsm/spec/Proofs/AmrTask.lean) and its independent fixture cases.

## Small bounded counters

When an unsigned value has a small range, move its invariant to `Nat`. Enumerate that range, rewrite the original unsigned value, and use `decide` on the closed goals. For larger bounds, prove the guard, increment, and decrement cases with arithmetic lemmas on `toNat` instead of enumerating values.

```lean
import Generated.Goals

namespace Spec

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨c⟩
  cases e
  all_goals
    have hc : c.toNat ≤ 3 := by
      simpa [inv, UInt8.le_iff_toNat_le] using hs
    have hcases : c.toNat = 0 ∨ c.toNat = 1 ∨ c.toNat = 2 ∨ c.toNat = 3 := by
      omega
    rcases hcases with h | h | h | h
    all_goals
      have hcu : c = UInt8.ofNat (c.toNat) := by
        simp [UInt8.ofNat_toNat]
      rw [hcu, h]
      decide

end Spec
```

This template uses the [bounded Counter model](https://github.com/takurot/Lean-Rust-Bridge/blob/3642fad1427775733e1440e3ba540b063417d0c5/examples/counter/spec/Models/Counter.lean). Include success, overflow rejection, and underflow rejection in the review of [the Counter proof](https://github.com/takurot/Lean-Rust-Bridge/blob/3642fad1427775733e1440e3ba540b063417d0c5/examples/counter/spec/Proofs/Counter.lean) and fixture cases.
