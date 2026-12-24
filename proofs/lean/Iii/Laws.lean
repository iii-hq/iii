import Iii.Effects

/-!
# Laws

`idempotent` is three questions, and a Function can answer them differently:

- `retry`: try as often as you like, whatever fails, and wherever each try stops. If nobody else
  changed the entries meanwhile, they are as after no call or as after one.
- `sameReply`: a second call, with nothing between the two, replies the same.
- `silent`: a second call, with nothing between the two, calls no Function that the first did not
  leave called: it tells nobody anything new.

A caller that lost a reply needs `retry` to try again at all, and `sameReply` to believe what it
then hears.
-/

namespace Iii

variable {k : Kinds} {Reply Reply' : Type}

/-- What any number of tries of one call can leave. -/
inductive Tried (fails : Fails) (run : Run (asks k) Reply) : Store k → Store k → Prop where
  | never (s : Store k) : Tried fails run s s
  | again {s middle after asked} :
      Tried fails run s middle → Asked (world fails) run middle asked after →
      Tried fails run s after

inductive Law where
  | retry | sameReply | silent

def Law.Holds (run : Run (asks k) Reply) : Law → Prop
  | .retry => ∀ fails s after, Tried fails run s after →
      after.held = s.held ∨
      ∃ one reply, Ends (world steady) run s one reply ∧ after.held = one.held
  | .sameReply => ∀ s one two reply again, Ends (world steady) run s one reply →
      Ends (world steady) run one two again → again = reply
  | .silent => ∀ s one two reply again, Ends (world steady) run s one reply →
      Ends (world steady) run one two again → two.told = one.told

theorem Law.Holds.map (say : Reply → Reply') {run : Run (asks k) Reply} {law : Law}
    (holds : law.Holds run) : law.Holds (run.map say) := by
  cases law with
  | retry =>
    intro fails s after tried
    have : Tried fails run s after := by
      induction tried with
      | never => exact .never _
      | again _ asked ih => exact .again ih asked.of_map
    rcases holds fails s after this with same | ⟨one, reply, ends, same⟩
    · exact .inl same
    · exact .inr ⟨one, _, ends.map say, same⟩
  | sameReply =>
    intro s one two reply again first second
    obtain ⟨_, first', rfl⟩ := first.of_map
    obtain ⟨_, second', rfl⟩ := second.of_map
    rw [holds _ _ _ _ _ first' second']
  | silent =>
    intro s one two reply again first second
    obtain ⟨_, first', _⟩ := first.of_map
    obtain ⟨_, second', _⟩ := second.of_map
    exact holds _ _ _ _ _ first' second'

/-- A Function that can only read is safe to try again. -/
theorem Law.Holds.of_reads {run : Run (asks k) Reply} {allowed : List Effect}
    (within : Within allowed run) (reads : ∀ effect ∈ allowed, ∃ entity, effect = .read entity) :
    Law.retry.Holds run := by
  intro fails s after tried
  left
  induction tried with
  | never => rfl
  | again _ asked ih => rw [within.changes_nothing reads asked]; exact ih

/-- And it tells nobody anything. -/
theorem Law.Holds.silent_of_reads {run : Run (asks k) Reply} {allowed : List Effect}
    (within : Within allowed run) (reads : ∀ effect ∈ allowed, ∃ entity, effect = .read entity) :
    Law.silent.Holds run := by
  intro s one two _ _ _ second
  obtain ⟨_, asked⟩ := second.asked
  rw [within.changes_nothing reads asked]

/-- A Function that asks for nothing keeps every law. -/
theorem Law.Holds.of_done (reply : Reply) (law : Law) :
    law.Holds (.done reply : Run (asks k) Reply) := by
  cases law with
  | retry =>
    intro fails s after tried
    left
    induction tried with
    | never => rfl
    | again _ asked ih => cases asked; exact ih
  | sameReply => intro _ _ _ _ _ first second; cases first; cases second; rfl
  | silent => intro _ _ _ _ _ first second; cases first; cases second; rfl

end Iii
