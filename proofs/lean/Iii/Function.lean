/-!
# A Function

A Function decides. Everything outside itself, it asks for: to change a stored value, to call
another Function. The SDK does what it asks and gives it the answer. So what a Function can do
is what it can ask, and a proof about it is a proof about the questions and the answers.

Nothing here needs Mathlib: the engine checks these definitions again with each proof.
-/

namespace Iii

/-- What a Function can ask for, and the type of each answer. -/
structure Needs where
  Ask : Type
  Answer : Ask → Type

/-- One run of a Function: it ends with a reply, or it asks and goes on with the answer.
Every run is finite. A failure of what it asked for is one of the answers. -/
inductive Run (needs : Needs) (Reply : Type) : Type where
  | done (reply : Reply)
  | ask (question : needs.Ask) (next : needs.Answer question → Run needs Reply)

/-- How the world answers. `answers q before after a`: the question `q` can take the world from
`before` to `after`, all at once, with the answer `a`. More than one can be possible: a store
that is away, or one that did the work and lost the answer. -/
structure World (needs : Needs) (State : Type) where
  answers : (question : needs.Ask) → State → State → needs.Answer question → Prop

variable {needs : Needs} {Reply Reply' State : Type}

/-- `Ends world run before after reply`: the run, alone and to its end, can take `before` to
`after` and give `reply`. -/
inductive Ends (world : World needs State) :
    Run needs Reply → State → State → Reply → Prop where
  | done (reply : Reply) (s : State) : Ends world (.done reply) s s reply
  | ask {question next s middle after answer reply} :
      world.answers question s middle answer →
      Ends world (next answer) middle after reply →
      Ends world (.ask question next) s after reply

/-- The questions that a run really asked, in order, up to any moment: it may have stopped
there, because its worker died or its caller left. -/
inductive Asked (world : World needs State) :
    Run needs Reply → State → List needs.Ask → State → Prop where
  | stop (run : Run needs Reply) (s : State) : Asked world run s [] s
  | ask {question next s middle after answer rest} :
      world.answers question s middle answer →
      Asked world (next answer) middle rest after →
      Asked world (.ask question next) s (question :: rest) after

/-- A run that came to its end asked some questions. -/
theorem Ends.asked {world : World needs State} {run : Run needs Reply} {s after reply}
    (ends : Ends world run s after reply) : ∃ asked, Asked world run s asked after := by
  induction ends with
  | done reply s => exact ⟨_, .stop _ _⟩
  | ask answers _ ih => obtain ⟨_, asked⟩ := ih; exact ⟨_, .ask answers asked⟩

/-- The same run, with another way to write its reply. -/
def Run.map (say : Reply → Reply') : Run needs Reply → Run needs Reply'
  | .done reply => .done (say reply)
  | .ask question next => .ask question fun answer => (next answer).map say

theorem Ends.map {world : World needs State} (say : Reply → Reply') {run : Run needs Reply}
    {s after reply} (ends : Ends world run s after reply) :
    Ends world (run.map say) s after (say reply) := by
  induction ends with
  | done reply s => exact .done _ _
  | ask answers _ ih => exact .ask answers ih

theorem Ends.of_map {world : World needs State} {say : Reply → Reply'} {run : Run needs Reply}
    {s after reply'} (ends : Ends world (run.map say) s after reply') :
    ∃ reply, Ends world run s after reply ∧ say reply = reply' := by
  induction run generalizing s with
  | done reply => cases ends; exact ⟨_, .done _ _, rfl⟩
  | ask question next ih =>
    cases ends with
    | ask answers rest =>
      obtain ⟨reply, ends, same⟩ := ih _ rest
      exact ⟨reply, .ask answers ends, same⟩

theorem Asked.of_map {world : World needs State} {say : Reply → Reply'} {run : Run needs Reply}
    {s asked after} (real : Asked world (run.map say) s asked after) :
    Asked world run s asked after := by
  induction run generalizing s asked with
  | done reply => cases real; exact .stop _ _
  | ask question next ih =>
    cases real with
    | stop => exact .stop _ _
    | ask answers rest => exact .ask answers (ih _ rest)

/-! ## The code that runs -/

/-- What gives a Function its answers: anything at all, that remembers whatever it likes. -/
abbrev Provider (needs : Needs) (Memory : Type) :=
  (question : needs.Ask) → Memory → needs.Answer question × Memory

/-- What a run does with a provider, to its end. -/
def Run.with {Memory : Type} (provider : Provider needs Memory) :
    Run needs Reply → Memory → Reply × Memory
  | .done reply, memory => (reply, memory)
  | .ask question next, memory =>
    match provider question memory with
    | (answer, memory) => (next answer).with provider memory

/-- Code as a language gives it: it takes a provider, and it can only call that. `none` is a
panic. -/
abbrev Code (needs : Needs) (Reply : Type) :=
  (Memory : Type) → Provider needs Memory → Memory → Option (Reply × Memory)

/-- The code does exactly what the run says, whatever it is answered: it asks for the same
things in the same order, gives the same reply, and never panics. -/
def Code.Is (code : Code needs Reply) (run : Run needs Reply) : Prop :=
  ∀ Memory (provider : Provider needs Memory) memory,
    code Memory provider memory = some (run.with provider memory)

end Iii
