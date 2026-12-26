---------------------------- MODULE RuntimeView ----------------------------
(* What runtime.snapshot reports about one flow that is run several times.
   The engine knows the status at once; the errors reach a projection as
   events that the runtime hub takes from a mailbox on its own thread.
   Code: flow_engine.rs run/begin, runtime_hub.rs snapshot, apply_pending.

   Runs are numbered. "err" is the number of the run whose error is shown,
   0 for none. *)
EXTENDS Naturals, Sequences

CONSTANTS Runs,
          Drain,        \* a snapshot applies every waiting event first
          StatusFirst,  \* and reads the engine's status before that
          TakeLocked,   \* the hub takes an event only while it applies it
          PublishFirst  \* the engine says what happened, then changes status

VARIABLES run, step, status, mailbox, taken, err, snap, seen

vars == <<run, step, status, mailbox, taken, err, snap, seen>>

Status == [state : {"idle", "running", "done"}, run : 0..Runs]

Init == /\ run = 0
        /\ step = "rest"
        /\ status = [state |-> "idle", run |-> 0]
        /\ mailbox = <<>>
        /\ taken = <<>>
        /\ err = 0
        /\ snap = [at |-> "idle"]
        /\ seen = [state |-> "idle", run |-> 0, err |-> 0]

\* begin(): the run is registered and "running" is published.
Start == /\ step = "rest" /\ run < Runs
         /\ run' = run + 1
         /\ status' = [state |-> "running", run |-> run + 1]
         /\ mailbox' = Append(mailbox, [kind |-> "running", run |-> run + 1])
         /\ step' = "work"
         /\ UNCHANGED <<taken, err, snap, seen>>

Done == [state |-> "done", run |-> run]

\* The step of the flow fails or not, which is published (or not yet).
Finish(fails) ==
    /\ step = "work"
    /\ IF PublishFirst
       THEN /\ mailbox' = IF fails
                           THEN Append(mailbox, [kind |-> "failed", run |-> run])
                           ELSE mailbox
            /\ step' = "said"
            /\ UNCHANGED status
       ELSE /\ status' = Done
            /\ step' = IF fails THEN "late" ELSE "rest"
            /\ UNCHANGED mailbox
    /\ UNCHANGED <<run, taken, err, snap, seen>>

SetStatus == /\ step = "said"
             /\ status' = Done /\ step' = "rest"
             /\ UNCHANGED <<run, mailbox, taken, err, snap, seen>>

PublishLate == /\ step = "late"
               /\ mailbox' = Append(mailbox, [kind |-> "failed", run |-> run])
               /\ step' = "rest"
               /\ UNCHANGED <<run, status, taken, err, snap, seen>>

\* A new run clears the error of the last one, a failure sets it.
Apply(e, old) == IF e.kind = "running" THEN 0 ELSE e.run

RECURSIVE All(_, _)
All(q, old) == IF q = <<>> THEN old ELSE All(Tail(q), Apply(Head(q), old))

\* The hub's thread.
Take == /\ ~TakeLocked /\ taken = <<>> /\ mailbox # <<>>
        /\ taken' = <<Head(mailbox)>>
        /\ mailbox' = Tail(mailbox)
        /\ UNCHANGED <<run, step, status, err, snap, seen>>

HubApply ==
    /\ IF TakeLocked
       THEN /\ mailbox # <<>>
            /\ err' = Apply(Head(mailbox), err)
            /\ mailbox' = Tail(mailbox)
            /\ UNCHANGED taken
       ELSE /\ taken # <<>>
            /\ err' = Apply(Head(taken), err)
            /\ taken' = <<>>
            /\ UNCHANGED mailbox
    /\ UNCHANGED <<run, step, status, snap, seen>>

\* A snapshot is two reads with anything in between.
Projection == IF Drain THEN All(mailbox, err) ELSE err

ReadProjection ==
    /\ err' = Projection
    /\ mailbox' = IF Drain THEN <<>> ELSE mailbox

SnapBegin ==
    /\ snap.at = "idle"
    /\ IF StatusFirst
       THEN /\ snap' = [at |-> "half", status |-> status]
            /\ UNCHANGED <<err, mailbox>>
       ELSE /\ ReadProjection
            /\ snap' = [at |-> "half", err |-> Projection]
    /\ UNCHANGED <<run, step, status, taken, seen>>

SnapEnd ==
    /\ snap.at = "half"
    /\ IF StatusFirst
       THEN /\ ReadProjection
            /\ seen' = [state |-> snap.status.state, run |-> snap.status.run,
                        err |-> Projection]
       ELSE /\ seen' = [state |-> status.state, run |-> status.run,
                        err |-> snap.err]
            /\ UNCHANGED <<err, mailbox>>
    /\ snap' = [at |-> "idle"]
    /\ UNCHANGED <<run, step, status, taken>>

Next == Start \/ Finish(TRUE) \/ Finish(FALSE) \/ SetStatus \/ PublishLate
        \/ Take \/ HubApply \/ SnapBegin \/ SnapEnd
        \/ (run = Runs /\ step = "rest" /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

\* A run that has ended is never shown with an error of an earlier one, and one
\* that failed is shown with its own error or with that of a later run.
NeverOlder == seen.state = "done" /\ seen.err # 0 => seen.err >= seen.run

\* What did fail is not reported as having ended without an error.
NeverMissing ==
    [][SnapEnd /\ seen'.state = "done" /\ seen'.err = 0 /\ seen'.run = run
       => ~(\E i \in 1..Len(mailbox) : mailbox[i].kind = "failed"
                                        /\ mailbox[i].run = seen'.run)
          /\ ~(taken # <<>> /\ taken[1].kind = "failed" /\ taken[1].run = seen'.run)
          /\ step # "late"]_vars
=============================================================================
