import Iii.Function
import Iii.Name

/-!
# The world of iii

What a handler can ask for, and all that can happen when it does. Every proof is about this one
world, so nobody can prove a law in a world of their own.

- `read`, `update` and `delete` are for one entry of an entity. An `update` is one step: it reads,
  decides and writes while nobody else can. It never removes an entry: that is `delete`. A store
  can fail before it did the step, and it can do the step and lose the answer.
- `scan` reads any number of entries at one moment. A handler says what each of its queries must
  find, and a store that can not find it gives no answer.
- `call` calls a Function. Nothing is known here of what that does or answers.

That a store does all this is a statement of its own: `Keeps`, in `Iii/Kept.lean`.
-/

namespace Iii

/-- The types that a handler works with. -/
structure Kinds where
  /-- Where an entry of an entity is, such as a scope and a key. -/
  Place : Type
  same : DecidableEq Place
  Value : Type
  /-- What a handler wants back from an `update`. -/
  Result : Type
  /-- What a `scan` can ask for, and what of the entries of an entity answers it. -/
  Query : Type
  Found : Query → Type
  Finds : (query : Query) → (Place → Option Value) → Found query → Prop
  /-- What the store adds, such as the place of the change among all changes. -/
  Stamp : Type
  /-- What a call sends, and what it can hear back. -/
  Message : Type
  Heard : Type

instance (k : Kinds) : DecidableEq k.Place := k.same

inductive Ask (k : Kinds) where
  | read (entity : Name) (place : k.Place)
  | scan (entity : Name) (query : k.Query)
  /-- `step` gives the new value of the entry. `none` leaves the entry as it is. -/
  | update (entity : Name) (place : k.Place)
      (step : Option k.Value → k.Result × Option k.Value)
  /-- The answer is what was there. -/
  | delete (entity : Name) (place : k.Place)
  | call (function : Name) (message : k.Message)

/-- `none` is a failure that the handler hears of. -/
@[reducible] def asks (k : Kinds) : Needs where
  Ask := Ask k
  Answer
    | .read .. => Option (Option k.Value)
    | .scan _ query => Option (k.Found query)
    | .update .. => Option (k.Result × k.Stamp)
    | .delete .. => Option (Option k.Value × k.Stamp)
    | .call .. => k.Heard

/-- What is stored, and every call that was made, the last one first. -/
structure Store (k : Kinds) where
  held : Name → k.Place → Option k.Value
  told : List (Name × k.Message)

def Store.put {k : Kinds} (store : Store k) (entity : Name) (place : k.Place)
    (value : Option k.Value) : Store k :=
  { store with held := fun e p => if e = entity ∧ p = place then value else store.held e p }

/-- The store after the step of an `update`. -/
def Store.write {k : Kinds} (store : Store k) (entity : Name) (place : k.Place) :
    Option k.Value → Store k
  | none => store
  | some value => store.put entity place (some value)

/-- How a store can fail: it can be away, and it can lose the answer to a step that it did. -/
structure Fails where
  away : Prop
  loses : Prop

/-- A store that always answers. -/
def steady : Fails := ⟨False, False⟩

inductive Answers {k : Kinds} (fails : Fails) :
    (question : Ask k) → Store k → Store k → (asks k).Answer question → Prop where
  | read {entity place store} :
      Answers fails (.read entity place) store store (some (store.held entity place))
  | unread {entity place store} :
      fails.away → Answers fails (.read entity place) store store none
  | scan {entity query store found} :
      k.Finds query (store.held entity) found →
      Answers fails (.scan entity query) store store (some found)
  | unscanned {entity query store} :
      (fails.away ∨ ∀ found, ¬ k.Finds query (store.held entity) found) →
      Answers fails (.scan entity query) store store none
  | update {entity place step store} (stamp : k.Stamp) :
      Answers fails (.update entity place step) store
        (store.write entity place (step (store.held entity place)).2)
        (some ((step (store.held entity place)).1, stamp))
  | away {entity place step store} :
      fails.away → Answers fails (.update entity place step) store store none
  | lost {entity place step store} :
      fails.loses → Answers fails (.update entity place step) store
        (store.write entity place (step (store.held entity place)).2) none
  | delete {entity place store} (stamp : k.Stamp) :
      Answers fails (.delete entity place) store (store.put entity place none)
        (some (store.held entity place, stamp))
  | undeleted {entity place store} :
      fails.away → Answers fails (.delete entity place) store store none
  | deletedUnheard {entity place store} :
      fails.loses → Answers fails (.delete entity place) store
        (store.put entity place none) none
  | call {function message store} (heard : k.Heard) :
      Answers fails (.call function message) store
        { store with told := (function, message) :: store.told } heard

def world {k : Kinds} (fails : Fails) : World (asks k) (Store k) where
  answers question before after answer := Answers fails question before after answer

theorem Store.put_held {k : Kinds} (store : Store k) (entity : Name) (place : k.Place)
    (value : Option k.Value) : (store.put entity place value).held entity place = value := by
  simp [Store.put]

/-- To store the same again is to store it once. -/
theorem Store.put_again {k : Kinds} {store middle : Store k} {entity : Name} {place : k.Place}
    {value : Option k.Value}
    (was : middle.held = store.held ∨ middle.held = (store.put entity place value).held) :
    (middle.put entity place value).held = (store.put entity place value).held := by
  rcases was with same | same
  · simp only [Store.put, same]
  · simp only [Store.put, same]
    funext e p
    split <;> rfl

theorem Store.put_same {k : Kinds} (store : Store k) (entity : Name) (place : k.Place) :
    store.put entity place (store.held entity place) = store := by
  obtain ⟨held, told⟩ := store
  simp only [Store.put, Store.mk.injEq, and_true]
  funext e p
  split
  · rename_i h; rw [h.1, h.2]
  · rfl

theorem Store.write_same {k : Kinds} (store : Store k) (entity : Name) (place : k.Place) :
    store.write entity place (store.held entity place) = store := by
  cases held : store.held entity place with
  | none => rfl
  | some value => rw [Store.write, ← held]; exact store.put_same entity place

theorem Store.put_put {k : Kinds} (store : Store k) (entity : Name) (place : k.Place)
    (one two : Option k.Value) :
    (store.put entity place one).put entity place two = store.put entity place two := by
  simp only [Store.put, Store.mk.injEq, and_true]
  funext e p
  split <;> rfl

end Iii
