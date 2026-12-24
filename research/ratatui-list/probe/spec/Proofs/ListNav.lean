import Generated.Goals

namespace Spec

private theorem bounded_values (v : UInt8) (h : v.toNat ≤ 3) :
    v.toNat = 0 ∨ v.toNat = 1 ∨ v.toNat = 2 ∨ v.toNat = 3 := by
  omega

theorem init_ok : InitGoal := by
  rfl

theorem step_ok : StepGoal := by
  intro s e hs
  rcases s with ⟨n, i⟩
  change (decide (n <= 3) && decide (i <= n)) = true at hs
  have h := Bool.and_eq_true_iff.mp hs
  have hn : n.toNat ≤ 3 := UInt8.le_iff_toNat_le.mp (of_decide_eq_true h.1)
  have hi : i.toNat ≤ n.toNat := UInt8.le_iff_toNat_le.mp (of_decide_eq_true h.2)
  have hi3 : i.toNat ≤ 3 := Nat.le_trans hi hn
  rcases bounded_values n hn with h0 | h1 | h2 | h3 <;>
    rcases bounded_values i hi3 with j0 | j1 | j2 | j3 <;>
    first
    | omega
    | have hn' : n = UInt8.ofNat n.toNat := by simp
      have hi' : i = UInt8.ofNat i.toNat := by simp
      first | rw [h0] at hn' | rw [h1] at hn' | rw [h2] at hn' | rw [h3] at hn'
      first | rw [j0] at hi' | rw [j1] at hi' | rw [j2] at hi' | rw [j3] at hi'
      cases e <;> rw [hn', hi'] <;> decide

end Spec
