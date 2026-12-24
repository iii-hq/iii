import Iii.Effects
import Iii.Laws

/-!
# What `proven` says

The engine reads a registration, and writes `Proven handler effects laws` itself. A proof of
exactly that, which two checkers accept, is what the grade `proven` stands on.

The `Handler` is the code that runs, as the build of the worker translated it.
-/

namespace Iii

/-- A Function as its worker runs it. -/
structure Handler where
  /-- The id that it registers, such as `state::compare-and-set`. -/
  id : Name
  /-- What the code is generic in, such as the stored values: the proof is for all of it. -/
  Setting : Type 1
  kinds : Setting → Kinds
  Request : Setting → Type
  Reply : Setting → Type
  code : (w : Setting) → Request w → Code (asks (kinds w)) (Reply w)

/-- For every request: the code never panics, it can touch only `effects`, and `laws` hold. A
handler that no request can reach proves nothing. -/
def Proven (handler : Handler) (effects : List Effect) (laws : List Law) : Prop :=
  (∃ w, Nonempty (handler.Request w)) ∧
  ∀ w (request : handler.Request w), ∃ run,
    (handler.code w request).Is run ∧ Within effects run ∧ ∀ law ∈ laws, law.Holds run

end Iii
