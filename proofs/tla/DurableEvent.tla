---------------------------- MODULE DurableEvent ----------------------------
(***************************************************************************)
(* A function that a durable observer observes: `orders::create` runs, and *)
(* `billing::charge` must hear of it.                                      *)
(*                                                                         *)
(* The function does its effect, the engine hands the event to the queue,  *)
(* and the caller gets the answer. The queue then calls the target until   *)
(* the target has answered.                                                *)
(*                                                                         *)
(* Each constant that is TRUE or FALSE is one safeguard of the design.     *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS
    Faults,               \* how many things go wrong at most
    CallerCallsAgain,     \* the caller calls again after an error, as a durable call does
    StoredBeforeAnswer,   \* the caller gets the answer once the event is in the queue
    ObserverOnDisk,       \* the engine knows its durable observers after a restart
    EventHasKey,          \* a call that is made again makes its event with the same key
    QueueKnowsKeys,       \* the queue ignores an event whose key it has
    CallHasKey            \* an effect ignores a key it has seen

VARIABLES
    caller,               \* "calls", "waits", "answered" or "gave up"
    run,                  \* the call: "none", "effect", "event" or "answer"
    created,              \* how often the function's effect happened
    known,                \* the engine knows the observer
    unsent,               \* events that the engine still has to hand to the queue
    waiting,              \* events in the queue, on its disk, that the target has to get
    stored,               \* whether the queue has, or had, the event
    delivery,             \* the target runs
    charged,              \* how often the target's effect happened
    faults

vars == <<caller, run, created, known, unsent, waiting, stored, delivery, charged, faults>>

\* The observer is active before the first call.
Init ==
    /\ caller = "calls"
    /\ run = "none"
    /\ created = 0
    /\ known = TRUE
    /\ unsent = 0
    /\ waiting = 0
    /\ stored = FALSE
    /\ delivery = "none"
    /\ charged = 0
    /\ faults = 0

Call ==
    /\ caller = "calls"
    /\ run = "none"
    /\ caller' = "waits"
    /\ run' = "effect"
    /\ UNCHANGED <<created, known, unsent, waiting, stored, delivery, charged, faults>>

Effect ==
    /\ run = "effect"
    /\ created' = IF CallHasKey THEN 1 ELSE created + 1
    /\ run' = "event"
    /\ UNCHANGED <<caller, known, unsent, waiting, stored, delivery, charged, faults>>

Store ==
    /\ stored' = TRUE
    /\ waiting' = IF QueueKnowsKeys /\ EventHasKey /\ stored THEN waiting ELSE waiting + 1

\* The function has returned. The engine looks for observers.
Event ==
    /\ run = "event"
    /\ run' = "answer"
    /\ IF known /\ StoredBeforeAnswer
          THEN Store /\ UNCHANGED unsent
          ELSE /\ unsent' = IF known THEN unsent + 1 ELSE unsent
               /\ UNCHANGED <<waiting, stored>>
    /\ UNCHANGED <<caller, created, known, delivery, charged, faults>>

Answer ==
    /\ run = "answer"
    /\ run' = "none"
    /\ caller' = IF caller = "waits" THEN "answered" ELSE caller
    /\ UNCHANGED <<created, known, unsent, waiting, stored, delivery, charged, faults>>

\* An event that was not stored before the answer goes to the queue later.
Send ==
    /\ unsent > 0
    /\ unsent' = unsent - 1
    /\ Store
    /\ UNCHANGED <<caller, run, created, known, delivery, charged, faults>>

\* The observer's worker is back and observes again.
ObserveAgain ==
    /\ ~known
    /\ known' = TRUE
    /\ UNCHANGED <<caller, run, created, unsent, waiting, stored, delivery, charged, faults>>

Deliver ==
    /\ waiting > 0
    /\ delivery = "none"
    /\ delivery' = "runs"
    /\ UNCHANGED <<caller, run, created, known, unsent, waiting, stored, charged, faults>>

\* What the target does carries the key of the event.
Charge ==
    /\ delivery = "runs"
    /\ charged' = IF CallHasKey /\ EventHasKey THEN 1 ELSE charged + 1
    /\ delivery' = "returns"
    /\ UNCHANGED <<caller, run, created, known, unsent, waiting, stored, faults>>

Delivered ==
    /\ delivery = "returns"
    /\ delivery' = "none"
    /\ waiting' = waiting - 1
    /\ UNCHANGED <<caller, run, created, known, unsent, stored, charged, faults>>

(***************************************************************************)
(* What can go wrong.                                                      *)
(***************************************************************************)

Fault == faults < Faults /\ faults' = faults + 1

\* The caller hears an error: that the call did not happen, nobody can say.
NoAnswer ==
    /\ run' = "none"
    /\ caller' = IF caller # "waits" THEN caller
                 ELSE IF CallerCallsAgain THEN "calls" ELSE "gave up"

\* The worker of the function dies, or the queue does not take the event.
CallFails ==
    /\ Fault
    /\ run # "none"
    /\ NoAnswer
    /\ UNCHANGED <<created, known, unsent, waiting, stored, delivery, charged>>

EngineDies ==
    /\ Fault
    /\ NoAnswer
    /\ unsent' = 0
    /\ known' = ObserverOnDisk
    /\ delivery' = "none"
    /\ UNCHANGED <<created, waiting, stored, charged>>

TargetDies ==
    /\ Fault
    /\ delivery # "none"
    /\ delivery' = "none"
    /\ UNCHANGED <<caller, run, created, known, unsent, waiting, stored, charged>>

Work ==
    \/ Call \/ Effect \/ Event \/ Answer \/ Send
    \/ ObserveAgain \/ Deliver \/ Charge \/ Delivered

Breaks == CallFails \/ EngineDies \/ TargetDies

Rest == ~ENABLED Work /\ UNCHANGED vars

Next == Work \/ Breaks \/ Rest

Spec == Init /\ [][Next]_vars /\ WF_vars(Work)

(***************************************************************************)
(* What must hold.                                                         *)
(***************************************************************************)

\* A caller that was answered can forget the event: it is in the queue.
AnsweredIsStored == caller = "answered" => stored

\* Nothing happens twice.
Once == created <= 1 /\ charged <= 1

\* What happened is heard of, in the end.
Heard == (created > 0) ~> (charged > 0)
=============================================================================
