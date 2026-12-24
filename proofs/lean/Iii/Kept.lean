import Iii.Proven

/-!
# What a store says when it says `proven`

A proof of a handler is about the world of `Iii/Store.lean`: it says nothing if the store does
something else. `Keeps` is the proof of the other side. The code of a store is asked one question at
a time, while nobody else can reach its memory, and each of its answers is one that the world gives.
So what is proved of a handler in the world holds of the handler on this store: `Keeps.ends`.
-/

namespace Iii

variable {k : Kinds} {Reply : Type}

/-- The entity that a question is about. A `call` is about none. -/
def Ask.about : Ask k → Option Name
  | .read entity _ | .scan entity _ | .update entity _ _ | .delete entity _ => some entity
  | .call .. => none

/-- A store of one entity, as its worker runs it. -/
structure Keeper where
  /-- The entity, such as `state:Entry`. -/
  entity : Name
  /-- What the code is generic in: the proof is for all of it. -/
  Setting : Type 1
  kinds : Setting → Kinds
  Memory : Setting → Type
  /-- What it has when it starts with nothing. -/
  start : (w : Setting) → Memory w
  /-- What the code answers, with the memory locked. `none` is a panic. -/
  code : (w : Setting) → (question : Ask (kinds w)) → Memory w →
    Option ((asks (kinds w)).Answer question × Memory w)

/-- The entries of one entity, as the world has them. -/
def entries (entity : Name) (held : k.Place → Option k.Value) (told : List (Name × k.Message)) :
    Store k :=
  ⟨fun e place => if e = entity then held place else none, told⟩

/-! What a store must show for each of its answers, in the words of its own entries. -/

theorem entries_held (entity : Name) (held : k.Place → Option k.Value) (told) (place : k.Place) :
    (entries entity held told).held entity place = held place := by simp [entries]

theorem Answers.of_read {entity : Name} {held : k.Place → Option k.Value} {told} {place : k.Place} :
    Answers steady (.read entity place) (entries entity held told) (entries entity held told)
      (some (held place)) := by
  have := Answers.read (fails := steady) (entity := entity) (place := place)
    (store := entries entity held told)
  rwa [entries_held] at this

theorem Answers.of_scan {entity : Name} {held : k.Place → Option k.Value} {told} {query : k.Query}
    {found : k.Found query} (finds : k.Finds query held found) :
    Answers steady (.scan entity query) (entries entity held told) (entries entity held told)
      (some found) := by
  refine .scan ?_
  have same : (entries entity held told).held entity = held := funext (entries_held entity held told)
  rwa [same]

theorem Answers.of_update {entity : Name} {held after : k.Place → Option k.Value} {told}
    {place : k.Place} {step : Option k.Value → k.Result × Option k.Value} {seen : k.Result}
    {new : Option k.Value} (stamp : k.Stamp) (is : step (held place) = (seen, new))
    (then_ : ∀ p, after p = if p = place then new.or (held place) else held p) :
    Answers steady (.update entity place step) (entries entity held told) (entries entity after told)
      (some (seen, stamp)) := by
  have done := Answers.update (fails := steady) (entity := entity) (place := place) (step := step)
    (store := entries entity held told) stamp
  rw [entries_held, is] at done
  have same : (entries entity held told).write entity place new = entries entity after told := by
    cases new with
    | none =>
      simp only [Store.write, entries, Store.mk.injEq, and_true]
      funext e p
      split
      · rw [then_]; split
        · rename_i here; rw [here]; rfl
        · rfl
      · rfl
    | some value =>
      simp only [Store.write, Store.put, entries, Store.mk.injEq, and_true]
      funext e p
      by_cases about : e = entity <;> by_cases here : p = place <;> simp [about, here, then_]
  rwa [same] at done

theorem Answers.of_delete {entity : Name} {held after : k.Place → Option k.Value} {told}
    {place : k.Place} (stamp : k.Stamp)
    (then_ : ∀ p, after p = if p = place then none else held p) :
    Answers steady (.delete entity place) (entries entity held told) (entries entity after told)
      (some (held place, stamp)) := by
  have done := Answers.delete (fails := steady) (entity := entity) (place := place)
    (store := entries entity held told) stamp
  rw [entries_held] at done
  have same : (entries entity held told).put entity place none = entries entity after told := by
    simp only [Store.put, entries, Store.mk.injEq, and_true]
    funext e p
    by_cases about : e = entity <;> by_cases here : p = place <;> simp [about, here, then_]
  rwa [same] at done

/-- For every question about its entity: the code never panics, and the answer and what it holds
after it are the ones of the world. It starts empty. A store with no entry to ask for proves
nothing. -/
def Keeps (keeper : Keeper) : Prop :=
  (∃ w, Nonempty (keeper.kinds w).Place ∧ Nonempty (keeper.kinds w).Value) ∧
  ∀ w, ∃ (good : keeper.Memory w → Prop)
      (held : keeper.Memory w → (keeper.kinds w).Place → Option (keeper.kinds w).Value),
    good (keeper.start w) ∧ (∀ place, held (keeper.start w) place = none) ∧
    ∀ question memory, question.about = some keeper.entity → good memory →
      ∃ answer after, keeper.code w question memory = some (answer, after) ∧ good after ∧
        ∀ told, Answers steady question (entries keeper.entity (held memory) told)
          (entries keeper.entity (held after) told) answer

/-- **The store of a handler is proven too.** The entries that the handler works with are the ones of
this store, and the store `Keeps` them. The engine writes this statement itself, as it writes `Proven`.
What a handler asks of any other entity is still assumed to be answered as the world answers it. -/
def Stands (handler : Handler) (keeper : Keeper) : Prop :=
  Keeps keeper ∧ ∀ w, ∃ v, handler.kinds w = keeper.kinds v

/-- A handler on a store: the store answers for its entity, and `heard` is what each call answers.
`none`: the store panicked. -/
def Keeper.runs (keeper : Keeper) {w : keeper.Setting} (heard : (keeper.kinds w).Heard) :
    Run (asks (keeper.kinds w)) Reply → keeper.Memory w → List (Name × (keeper.kinds w).Message) →
    Option (Reply × keeper.Memory w × List (Name × (keeper.kinds w).Message))
  | .done reply, memory, told => some (reply, memory, told)
  | .ask (.call function message) next, memory, told =>
    keeper.runs heard (next heard) memory ((function, message) :: told)
  | .ask (.read entity place) next, memory, told =>
    (keeper.code w (.read entity place) memory).bind fun (answer, after) =>
      keeper.runs heard (next answer) after told
  | .ask (.scan entity query) next, memory, told =>
    (keeper.code w (.scan entity query) memory).bind fun (answer, after) =>
      keeper.runs heard (next answer) after told
  | .ask (.update entity place step) next, memory, told =>
    (keeper.code w (.update entity place step) memory).bind fun (answer, after) =>
      keeper.runs heard (next answer) after told
  | .ask (.delete entity place) next, memory, told =>
    (keeper.code w (.delete entity place) memory).bind fun (answer, after) =>
      keeper.runs heard (next answer) after told

/-- Every question of the run is about the entity, or is a call. -/
inductive Only (entity : Name) : Run (asks k) Reply → Prop where
  | done (reply : Reply) : Only entity (.done reply)
  | ask {question next} : (question.about = some entity ∨ question.about = none) →
      (∀ answer, Only entity (next answer)) → Only entity (.ask question next)

/-- **What is proved in the world holds on the store.** A handler that runs on a store that `Keeps`
comes to its end, and all that it did and replied is what it does and replies in the world. -/
theorem Keeps.ends {keeper : Keeper} (keeps : Keeps keeper) (w : keeper.Setting) :
    ∃ (good : keeper.Memory w → Prop)
      (held : keeper.Memory w → (keeper.kinds w).Place → Option (keeper.kinds w).Value),
    good (keeper.start w) ∧ (∀ place, held (keeper.start w) place = none) ∧
    ∀ (heard : (keeper.kinds w).Heard) (run : Run (asks (keeper.kinds w)) Reply) memory told,
      Only keeper.entity run → good memory →
      ∃ reply after told', keeper.runs heard run memory told = some (reply, after, told') ∧
        good after ∧
        Ends (world steady) run (entries keeper.entity (held memory) told)
          (entries keeper.entity (held after) told') reply := by
  obtain ⟨good, held, starts, empty, answers⟩ := keeps.2 w
  refine ⟨good, held, starts, empty, fun heard run => ?_⟩
  induction run with
  | done reply => exact fun memory told _ fine => ⟨_, _, _, rfl, fine, .done _ _⟩
  | ask question next ih =>
    intro memory told only fine
    cases only with
    | ask about only =>
      cases question with
      | call function message =>
        obtain ⟨reply, after, told', runs, fine, ends⟩ := ih heard memory _ (only heard) fine
        exact ⟨reply, after, told', runs, fine, .ask (.call heard) ends⟩
      | read | scan | update | delete =>
        obtain ⟨answer, middle, code, fine, answered⟩ :=
          answers _ memory (about.resolve_right (by simp [Ask.about])) fine
        obtain ⟨reply, after, told', runs, fine, ends⟩ := ih answer middle told (only answer) fine
        exact ⟨reply, after, told', by simp only [Keeper.runs, code, Option.bind_some, runs], fine,
          .ask (answered told) ends⟩

/-- What an effect is about, when it is not a call. -/
def Effect.about : Effect → Option Name
  | .read entity | .write entity | .delete entity => some entity
  | .call _ => none

/-- A run that touches nothing but `entity`, and calls. -/
theorem Within.only {entity : Name} {effects : List Effect} {run : Run (asks k) Reply}
    (within : Within effects run)
    (about : ∀ effect ∈ effects, effect.about = some entity ∨ effect.about = none) :
    Only entity run := by
  induction within with
  | done reply => exact .done reply
  | @ask question _ here _ ih =>
    refine .ask ?_ ih
    cases question with
    | read => exact about _ (here _ (.head _))
    | scan => exact about _ (here _ (.head _))
    | update => exact about _ (here _ (.head _))
    | delete => exact about _ (here _ (.head _))
    | call => exact .inr rfl

/-- **Both together**: the code of a proven handler, on a store that is proven too, comes to its end
from anything that the store can hold, and what it did and replied is what it does in the world. -/
theorem Proven.on_store {handler : Handler} {effects : List Effect} {laws : List Law} {keeper : Keeper}
    (proven : Proven handler effects laws) (stands : Stands handler keeper)
    (about : ∀ effect ∈ effects, effect.about = some keeper.entity ∨ effect.about = none)
    (w : handler.Setting) (request : handler.Request w) :
    ∃ (v : keeper.Setting) (run : Run (asks (keeper.kinds v)) (handler.Reply w))
      (good : keeper.Memory v → Prop)
      (held : keeper.Memory v → (keeper.kinds v).Place → Option (keeper.kinds v).Value),
      (∃ same : handler.kinds w = keeper.kinds v, (handler.code w request).Is (same ▸ run)) ∧
      good (keeper.start v) ∧
      ∀ (heard : (keeper.kinds v).Heard) memory told, good memory →
        ∃ reply after told', keeper.runs heard run memory told = some (reply, after, told') ∧
          good after ∧ Ends (world steady) run (entries keeper.entity (held memory) told)
            (entries keeper.entity (held after) told') reply := by
  obtain ⟨run, code, within, -⟩ := proven.2 w request
  obtain ⟨v, same⟩ := stands.2 w
  obtain ⟨good, held, starts, -, ends⟩ := stands.1.ends (Reply := handler.Reply w) v
  have cast : ∀ {k k' : Kinds} (same : k = k') (run : Run (asks k) (handler.Reply w)),
      Within effects run → ∃ run' : Run (asks k') (handler.Reply w),
        same ▸ run' = run ∧ Within effects run' := by
    intro k k' same run within; subst same; exact ⟨run, rfl, within⟩
  obtain ⟨run', back, within⟩ := cast same run within
  exact ⟨v, run', good, held, ⟨same, by rw [back]; exact code⟩, starts,
    fun heard memory told fine => ends heard run' memory told (within.only about) fine⟩

end Iii
