------------------------------ MODULE PairRuns ------------------------------
(* Runs that write between the same two places share one "unfinished" record
   (crates/gn-drive-core/src/rclone/client.rs: sync, guarded; recovery.rs:
   Marker; places.rs: hold). While a file cut short may be on the target, the record
   must be there: it is what makes a later push send the file again and keeps
   a pull from replacing the complete copy with the cut one. *)
EXTENDS Naturals

CONSTANTS
    Serialize,    \* one run at a time per pair (places::hold)
    AtomicRecord, \* the record is written by rename
    ReadEmpty     \* an empty record counts as a record

Runs == {"a", "b"}

VARIABLES
    pc,      \* step of each run
    open,    \* the run found a record and could not repair
    record,  \* "none", "set", or "empty" (a kill while rewriting it)
    cut,     \* a file cut short is on the target
    lock,    \* holder of the pair lock
    kills    \* bound on kills

vars == <<pc, open, record, cut, lock, kills>>

Init ==
    /\ pc = [r \in Runs |-> "idle"]
    /\ open = [r \in Runs |-> FALSE]
    /\ record = "none"
    /\ cut = FALSE
    /\ lock = "free"
    /\ kills = 0

Go(r, from, to) == pc[r] = from /\ pc' = [pc EXCEPT ![r] = to]
Unlock(r) == lock' = IF lock = r THEN "free" ELSE lock

Start(r) ==
    /\ Go(r, "idle", "read")
    /\ Serialize => lock = "free"
    /\ lock' = IF Serialize THEN r ELSE lock
    /\ UNCHANGED <<open, record, cut, kills>>

(* marker.window(), then the repair: a cut file is sent again. Offline, or a
   file that cannot be sent, leaves the repair open. *)
Read(r) ==
    LET found == record = "set" \/ (record = "empty" /\ ReadEmpty)
    IN /\ Go(r, "read", "write")
       /\ \/ /\ open' = [open EXCEPT ![r] = FALSE]
             /\ cut' = IF found THEN FALSE ELSE cut
          \/ /\ found
             /\ open' = [open EXCEPT ![r] = TRUE]
             /\ UNCHANGED cut
       /\ UNCHANGED <<record, lock, kills>>

(* record(): a plain write empties the file first. *)
Write(r) ==
    /\ \/ /\ AtomicRecord
          /\ Go(r, "write", "copy")
          /\ record' = "set"
       \/ /\ ~AtomicRecord
          /\ Go(r, "write", "writing")
          /\ record' = "empty"
    /\ UNCHANGED <<open, cut, lock, kills>>

Written(r) ==
    /\ Go(r, "writing", "copy")
    /\ record' = "set"
    /\ UNCHANGED <<open, cut, lock, kills>>

(* rclone ran to the end without an error. A push skips a newer cut file, so
   it repairs nothing by itself: an open repair keeps the record. *)
Finish(r) ==
    /\ Go(r, "copy", "done")
    /\ record' = IF open[r] THEN "set" ELSE "none"
    /\ Unlock(r)
    /\ UNCHANGED <<open, cut, kills>>

(* Stop, lost network or a killed process, at any step. During the copy it may
   leave a file cut short. The system releases the lock. *)
Kill(r) ==
    /\ pc[r] \in {"read", "write", "writing", "copy"}
    /\ kills < 2
    /\ pc' = [pc EXCEPT ![r] = "done"]
    /\ cut' = IF pc[r] = "copy" THEN TRUE ELSE cut
    /\ Unlock(r)
    /\ kills' = kills + 1
    /\ UNCHANGED <<open, record>>

(* The next run of the same kind, as a schedule would start it. *)
Again(r) ==
    /\ Go(r, "done", "idle")
    /\ UNCHANGED <<open, record, cut, lock, kills>>

Next ==
    \E r \in Runs :
        Start(r) \/ Read(r) \/ Write(r) \/ Written(r) \/ Finish(r)
            \/ Kill(r) \/ Again(r)

Spec == Init /\ [][Next]_vars

(* A cut file is always on record. *)
CutIsOnRecord == cut => record # "none"

=============================================================================
