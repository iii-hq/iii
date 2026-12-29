----------------------------- MODULE DurableRun -----------------------------
(***************************************************************************)
(* Work in N steps, each one a durable call. A run of step k does its      *)
(* effect, saves the record "k is done" in State, queues step k + 1, and   *)
(* returns, which tells the queue that its job is done.                    *)
(*                                                                         *)
(* Every process can die at any moment, and a run that took too long goes  *)
(* on while the queue starts another one of the same job.                  *)
(*                                                                         *)
(* Each constant that is TRUE or FALSE is one safeguard of the design.     *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    N,                  \* steps
    Faults,             \* how many things go wrong at most
    Tries,              \* deliveries of one job before it is dead-lettered
    EffectHasKey,       \* what an effect reaches ignores a key it has seen
    SavedBeforeAnswer,  \* State answers a durable run once the write is on disk
    SaveRule,           \* which saves State takes, see Taken
    NextHasKey,         \* the queue ignores a job whose key it has
    OldRunRefused       \* the engine refuses the calls of a run it has replaced

VARIABLES
    memory, disk,       \* the record in State: how many steps are done
    seen, seenOnDisk,   \* the keys of the saves that State took, in order
    jobs,               \* the queue, on disk: [id, step, try, state]
    runs,               \* the handlers that are running: [id, step, try, at]
    saves,              \* saves on their way to State
    effects,            \* how often the effect of each step happened
    faults              \* what has gone wrong so far

record == <<memory, disk, seen, seenOnDisk>>

vars == <<record, jobs, runs, saves, effects, faults>>

Steps == 1..N

Init ==
    /\ memory = 0
    /\ disk = 0
    /\ seen = <<>>
    /\ seenOnDisk = <<>>
    /\ jobs = {[id |-> 1, step |-> 1, try |-> 0, state |-> "waiting"]}
    /\ runs = {}
    /\ saves = {}
    /\ effects = [k \in Steps |-> 0]
    /\ faults = 0

(***************************************************************************)
(* The queue.                                                              *)
(***************************************************************************)

\* The run that the queue waits for: not one that was replaced.
Current(r) == \E j \in jobs : j.id = r.id /\ j.try = r.try /\ j.state = "running"

Refused(r) == OldRunRefused /\ ~Current(r)

\* The job goes back to the queue, or to the dead letters after its last try.
GivenBack(j) == [j EXCEPT !.state = IF j.try < Tries THEN "waiting" ELSE "dead"]

GiveBack(r) ==
    jobs' = {IF j.id = r.id /\ j.try = r.try /\ j.state = "running"
                THEN GivenBack(j) ELSE j : j \in jobs}

Take(j) ==
    /\ j.state = "waiting"
    /\ jobs' = (jobs \ {j}) \cup {[j EXCEPT !.try = @ + 1, !.state = "running"]}
    /\ runs' = runs \cup {[id |-> j.id, step |-> j.step, try |-> j.try + 1, at |-> "effect"]}
    /\ UNCHANGED <<record, saves, effects, faults>>

(***************************************************************************)
(* A run.                                                                  *)
(***************************************************************************)

MoveTo(r, at) == runs' = (runs \ {r}) \cup {[r EXCEPT !.at = at]}

\* The engine refused a call of the run, so the run ends. Its job has a newer one.
Stop(r) ==
    /\ r.at \in {"effect", "save", "next"}
    /\ Refused(r)
    /\ runs' = runs \ {r}
    /\ UNCHANGED <<record, jobs, saves, effects, faults>>

Effect(r) ==
    /\ r.at = "effect"
    /\ ~Refused(r)
    /\ effects' = [effects EXCEPT ![r.step] = IF EffectHasKey THEN 1 ELSE @ + 1]
    /\ MoveTo(r, "save")
    /\ UNCHANGED <<record, jobs, saves, faults>>

SendSave(r) ==
    /\ r.at = "save"
    /\ ~Refused(r)
    /\ saves' = saves \cup {[id |-> r.id, try |-> r.try, step |-> r.step]}
    /\ MoveTo(r, "waits")
    /\ UNCHANGED <<record, jobs, effects, faults>>

\* The saves that State takes. The key of a save is its step: each run of one
\* job sends the same.
\*   "any"       every save, as state::set does
\*   "compare"   one made from the record as it is, as state::compare-and-set does
\*   "keys"      one whose key State has not seen
\*   "last key"  one whose key is not the last that this record took
Taken(m) ==
    CASE SaveRule = "any" -> TRUE
      [] SaveRule = "compare" -> memory = m.step - 1
      [] SaveRule = "keys" -> \A i \in 1..Len(seen) : seen[i] # m.step
      [] SaveRule = "last key" -> seen = <<>> \/ seen[Len(seen)] # m.step

\* State handles one save, also one whose run is gone. Saves can overtake.
Save(m) ==
    LET sender == {r \in runs : r.id = m.id /\ r.try = m.try /\ r.at = "waits"}
        \* A record that is already as far is the answer that the run wanted.
        good == Taken(m) \/ memory >= m.step
    IN  /\ saves' = saves \ {m}
        /\ memory' = IF Taken(m) THEN m.step ELSE memory
        /\ seen' = IF Taken(m) /\ SaveRule \in {"keys", "last key"} THEN Append(seen, m.step) ELSE seen
        /\ disk' = IF SavedBeforeAnswer THEN memory' ELSE disk
        /\ seenOnDisk' = IF SavedBeforeAnswer THEN seen' ELSE seenOnDisk
        /\ IF good
              THEN /\ runs' = (runs \ sender) \cup {[r EXCEPT !.at = "next"] : r \in sender}
                   /\ UNCHANGED jobs
              ELSE /\ runs' = runs \ sender
                   /\ GiveBack([id |-> m.id, try |-> m.try])
        /\ UNCHANGED <<effects, faults>>

QueueNext(r) ==
    /\ r.at = "next"
    /\ ~Refused(r)
    /\ IF r.step = N \/ (NextHasKey /\ \E j \in jobs : j.step = r.step + 1)
          THEN UNCHANGED jobs
          ELSE jobs' = jobs \cup {[id |-> Cardinality(jobs) + 1, step |-> r.step + 1,
                                   try |-> 0, state |-> "waiting"]}
    /\ MoveTo(r, "returns")
    /\ UNCHANGED <<record, saves, effects, faults>>

\* The queue hears only the run that it waits for.
Return(r) ==
    /\ r.at = "returns"
    /\ runs' = runs \ {r}
    /\ jobs' = {IF j.id = r.id /\ j.try = r.try /\ j.state = "running"
                   THEN [j EXCEPT !.state = "done"] ELSE j : j \in jobs}
    /\ UNCHANGED <<record, saves, effects, faults>>

\* State writes its memory to disk by itself, every few seconds.
StateSaves ==
    /\ disk # memory
    /\ disk' = memory
    /\ seenOnDisk' = seen
    /\ UNCHANGED <<memory, seen, jobs, runs, saves, effects, faults>>

(***************************************************************************)
(* What can go wrong. A reply that is lost is a run that dies right after  *)
(* its call: the handler gets an error, and the queue tries again.         *)
(***************************************************************************)

Fault == faults < Faults /\ faults' = faults + 1

WorkerDies(r) ==
    /\ Fault
    /\ runs' = runs \ {r}
    /\ GiveBack(r)
    /\ UNCHANGED <<record, saves, effects>>

\* The queue stops waiting. The run does not know, and goes on.
TimesOut(r) ==
    /\ Fault
    /\ Current(r)
    /\ GiveBack(r)
    /\ UNCHANGED <<record, runs, saves, effects>>

\* The queue, or the engine: nobody waits for any run any more, and all go on.
QueueDies ==
    /\ Fault
    /\ \E j \in jobs : j.state = "running"
    /\ jobs' = {IF j.state = "running" THEN GivenBack(j) ELSE j : j \in jobs}
    /\ UNCHANGED <<record, runs, saves, effects>>

StateDies ==
    /\ Fault
    /\ memory # disk \/ saves # {}
    /\ memory' = disk
    /\ seen' = seenOnDisk
    /\ saves' = {}
    /\ runs' = {r \in runs : r.at # "waits"}
    /\ jobs' = {IF \E r \in runs : r.at = "waits" /\ j.id = r.id /\ j.try = r.try /\ j.state = "running"
                   THEN GivenBack(j) ELSE j : j \in jobs}
    /\ UNCHANGED <<disk, seenOnDisk, effects>>

Work ==
    \/ \E j \in jobs : Take(j)
    \/ \E r \in runs : Stop(r) \/ Effect(r) \/ SendSave(r) \/ QueueNext(r) \/ Return(r)
    \/ \E m \in saves : Save(m)
    \/ StateSaves

Breaks ==
    \/ \E r \in runs : WorkerDies(r) \/ TimesOut(r)
    \/ QueueDies
    \/ StateDies

Quiet == runs = {} /\ saves = {} /\ memory = disk /\ ~\E j \in jobs : j.state = "waiting"

\* All that is left to do is nothing: not a deadlock.
Rest == Quiet /\ UNCHANGED vars

Next == Work \/ Breaks \/ Rest

Spec == Init /\ [][Next]_vars /\ WF_vars(Work)

(***************************************************************************)
(* What must hold.                                                         *)
(***************************************************************************)

\* No effect happens twice.
EffectOnce == \A k \in Steps : effects[k] <= 1

\* What the queue calls done is on State's disk: no crash can undo it.
DoneIsKept == \A j \in jobs : j.state = "done" => disk >= j.step

\* The work never stops half way with nobody left to go on.
NeverStuck == Quiet => disk = N

\* The record on disk never goes back.
OnlyForward == [][disk' >= disk]_vars

\* The work is done in the end, whatever went wrong.
Finishes == <>[](disk = N /\ Quiet)
=============================================================================
