import Iii.Store

/-!
# Effects

What a Function can touch, on every path, whatever it is answered. An `Effect` here is one line
of the `effects` of a registration.
-/

namespace Iii

inductive Effect where
  | read (resource : Name)
  | write (resource : Name)
  | delete (resource : Name)
  | call (function : Name)

variable {k : Kinds} {Reply Reply' : Type}

/-- The effects of each question. -/
def Ask.touches : Ask k → List Effect
  | .read entity _ => [.read entity]
  | .scan entity _ => [.read entity]
  | .update entity _ _ => [.read entity, .write entity]
  | .delete entity _ => [.read entity, .delete entity]
  | .call function _ => [.call function]

/-- On every path, for every answer, the run asks only for what is `allowed`. -/
inductive Within (allowed : List Effect) : Run (asks k) Reply → Prop where
  | done (reply : Reply) : Within allowed (.done reply)
  | ask {question next} :
      (∀ effect ∈ Ask.touches question, effect ∈ allowed) →
      (∀ answer, Within allowed (next answer)) →
      Within allowed (.ask question next)

theorem Within.map {allowed : List Effect} (say : Reply → Reply') {run : Run (asks k) Reply}
    (within : Within allowed run) : Within allowed (run.map say) := by
  induction within with
  | done reply => exact .done _
  | ask here _ ih => exact .ask here ih

/-- The bound holds for every real execution, in every world, wherever it stops. -/
theorem Within.sound {State : Type} {allowed : List Effect} {world : World (asks k) State}
    {run : Run (asks k) Reply} {s after : State} {asked : List (Ask k)}
    (within : Within allowed run) (real : Asked world run s asked after) :
    ∀ question ∈ asked, ∀ effect ∈ question.touches, effect ∈ allowed := by
  induction real with
  | stop => intro _ h; cases h
  | ask _ _ ih =>
    cases within with
    | ask here later =>
      intro question mem
      cases mem with
      | head => exact here
      | tail _ mem => exact ih (later _) question mem

/-- **What only reads can be tried again**, whatever others do meanwhile: no execution of it changes
anything. This is why the engine calls such a Function a second time by itself. -/
theorem Within.changes_nothing {allowed : List Effect} {fails : Fails}
    {run : Run (asks k) Reply} {s after : Store k} {asked : List (Ask k)}
    (within : Within allowed run) (reads : ∀ effect ∈ allowed, ∃ entity, effect = .read entity)
    (real : Asked (world fails) run s asked after) : after = s := by
  induction real with
  | stop => rfl
  | @ask question _ _ _ _ _ _ answers _ ih =>
    cases within with
    | ask here later =>
      rw [ih (later _)]
      cases question with
      | read => cases answers <;> rfl
      | scan => cases answers <;> rfl
      | update =>
        obtain ⟨_, no⟩ := reads _ (here _ (.tail _ (.head _)))
        cases no
      | delete =>
        obtain ⟨_, no⟩ := reads _ (here _ (.tail _ (.head _)))
        cases no
      | call =>
        obtain ⟨_, no⟩ := reads _ (here _ (.head _))
        cases no

/-- A bound that is wider still holds: a registration may state more than it needs. -/
theorem Within.mono {allowed wider : List Effect} {run : Run (asks k) Reply}
    (within : Within allowed run) (more : ∀ effect ∈ allowed, effect ∈ wider) :
    Within wider run := by
  induction within with
  | done reply => exact .done reply
  | ask here _ ih => exact .ask (fun e h => more e (here e h)) ih

end Iii
