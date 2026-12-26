------------------------------- MODULE Holds -------------------------------
(* Runs of any process that share folders: which may go on at the same time.
   Code: rclone/places.rs hold, try_hold.

   Folders form a tree; a run reads some and writes some, chosen freely. It
   looks at the list of running syncs and adds itself while it holds the list
   lock. A killed run leaves its entry behind, unlocked. *)
EXTENDS FiniteSets, Naturals

CONSTANTS Procs,
          Gate,       \* looking and adding are one step (the list lock)
          DropDead    \* an entry whose process is gone does not count

Folders == {"top", "sub", "other"}
Nested(a, b) == a = b \/ {a, b} = {"top", "sub"}

Uses == {u \in [reads : SUBSET Folders, writes : SUBSET Folders] :
            Cardinality(u.reads) <= 1 /\ Cardinality(u.writes) <= 1}

Meet(a, b) == \E x \in a, y \in b : Nested(x, y)
Conflict(u, v) == \/ Meet(u.writes, v.writes)
                  \/ Meet(u.writes, v.reads)
                  \/ Meet(u.reads, v.writes)

VARIABLES use, pc, list

vars == <<use, pc, list>>

Init == /\ use \in [Procs -> Uses]
        /\ pc = [p \in Procs |-> "wait"]
        /\ list = {}

Free(p) == \A q \in list \ {p} :
              \/ DropDead /\ pc[q] = "dead"
              \/ ~Conflict(use[p], use[q])

Look(p) == /\ pc[p] = "wait" /\ Free(p)
           /\ IF Gate
              THEN /\ pc' = [pc EXCEPT ![p] = "held"]
                   /\ list' = list \cup {p}
              ELSE /\ pc' = [pc EXCEPT ![p] = "seen"]
                   /\ UNCHANGED list
           /\ UNCHANGED use

Add(p) == /\ pc[p] = "seen"
          /\ pc' = [pc EXCEPT ![p] = "held"]
          /\ list' = list \cup {p}
          /\ UNCHANGED use

End(p) == /\ pc[p] = "held"
          /\ pc' = [pc EXCEPT ![p] = "done"]
          /\ list' = list \ {p}
          /\ UNCHANGED use

\* Killed at any point; what it wrote to the list stays.
Kill(p) == /\ pc[p] \in {"wait", "seen", "held"}
           /\ pc' = [pc EXCEPT ![p] = "dead"]
           /\ UNCHANGED <<use, list>>

Over == /\ \A p \in Procs : pc[p] \in {"done", "dead"}
        /\ UNCHANGED vars

Next == (\E p \in Procs : Look(p) \/ Add(p) \/ End(p) \/ Kill(p)) \/ Over

Fair == \A p \in Procs : WF_vars(Look(p)) /\ WF_vars(Add(p)) /\ WF_vars(End(p))

Spec == Init /\ [][Next]_vars /\ Fair

Apart == \A p, q \in Procs :
            p # q /\ pc[p] = "held" /\ pc[q] = "held" => ~Conflict(use[p], use[q])

\* A run holds nothing while it waits, so every one gets its turn (each runs
\* once here; a never-ending stream of others could still overtake one).
Turn == \A p \in Procs : (pc[p] = "wait") ~> (pc[p] # "wait")
=============================================================================
