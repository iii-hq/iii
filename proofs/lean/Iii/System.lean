import Iii.Function

/-!
# Many runs at once

Any number of runs share one world. Each question is answered at once, and between two
questions of one run any other run can go on. A run can stop anywhere and never go on. A caller
that asks again after a lost reply is one more run with the same request. So a property of every
reachable system holds under every schedule, every crash and every retry.
-/

namespace Iii

variable {needs : Needs} {Reply State : Type}

/-- The world, and what each run has left to do. -/
structure System (needs : Needs) (Reply State : Type) where
  state : State
  runs : Nat → Run needs Reply

/-- One run gets one answer. -/
inductive System.Step (world : World needs State) :
    System needs Reply State → System needs Reply State → Prop where
  | mk {system : System needs Reply State} {i question next after answer} :
      system.runs i = .ask question next →
      world.answers question system.state after answer →
      System.Step world system
        ⟨after, fun j => if j = i then next answer else system.runs j⟩

/-- What can be reached from `start`. -/
inductive System.Reaches (world : World needs State) (start : System needs Reply State) :
    System needs Reply State → Prop where
  | start : System.Reaches world start start
  | step {system next} :
      System.Reaches world start system → System.Step world system next →
      System.Reaches world start next

theorem System.Reaches.trans {world : World needs State} {a b c : System needs Reply State}
    (first : System.Reaches world a b) (more : System.Reaches world b c) :
    System.Reaches world a c := by
  induction more with
  | start => exact first
  | step _ step ih => exact .step ih step

/-- What holds at the start, and stays true over each answer, always holds. -/
theorem System.Reaches.invariant {world : World needs State}
    {start system : System needs Reply State} {holds : System needs Reply State → Prop}
    (reached : System.Reaches world start system) (first : holds start)
    (stays : ∀ a b, holds a → System.Step world a b → holds b) : holds system := by
  induction reached with
  | start => exact first
  | step _ step ih => exact stays _ _ ih step

end Iii
