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
