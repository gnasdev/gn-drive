------------------------------ MODULE Handover ------------------------------
(* The window takes the engine over from the installed background service and
   owes it a start again, however the window ends.
   Code: apps/gn-drive-gpui/src/engine/core.rs stop_service, resume_service,
   shutdown; launchd.rs stop, start, load_on_exit (ExitGuard).

   "loaded" is whether launchd has the job, and so whether schedules run when
   the window is not there. The instance lock is "holder". *)

CONSTANTS Guard,        \* a helper loads the job if the window dies
          GuardFirst    \* and is started before the job is stopped

VARIABLES loaded, holder, window, debt, armed

vars == <<loaded, holder, window, debt, armed>>

Init == /\ loaded = TRUE
        /\ holder \in {"none", "service"}
        /\ window = "closed"
        /\ debt = FALSE
        /\ armed = FALSE

\* launchd starts a loaded job whenever it can take the lock.
ServiceStart == /\ loaded /\ holder = "none"
                /\ holder' = "service"
                /\ UNCHANGED <<loaded, window, debt, armed>>

ServiceCrash == /\ holder = "service"
                /\ holder' = "none"
                /\ UNCHANGED <<loaded, window, debt, armed>>

Open == /\ window = "closed" /\ ~armed
        /\ IF holder = "none"
           THEN holder' = "window" /\ window' = "running"
           ELSE UNCHANGED holder /\ window' = "busy"
        /\ debt' = FALSE
        /\ UNCHANGED <<loaded, armed>>

\* The person presses "Stop the service".
Arm == /\ window = "busy"
       /\ window' = "arming"
       /\ armed' = (Guard /\ GuardFirst)
       /\ UNCHANGED <<loaded, holder, debt>>

Bootout == /\ window = "arming"
           /\ loaded' = FALSE
           /\ holder' = IF holder = "service" THEN "none" ELSE holder
           /\ window' = "stopping"
           /\ UNCHANGED <<debt, armed>>

Owe == /\ window = "stopping"
       /\ armed' = (armed \/ Guard)
       /\ debt' = TRUE
       /\ window' = "taking"
       /\ UNCHANGED <<loaded, holder>>

Take == /\ window = "taking" /\ holder = "none"
        /\ holder' = "window" /\ window' = "running"
        /\ UNCHANGED <<loaded, debt, armed>>

\* Quit. The debt is paid after the lock is free; the helper is told so. Quit
\* before the debt is noted leaves it to the helper.
Quit == /\ window \in {"busy", "arming", "stopping", "taking", "running"}
        /\ holder' = IF holder = "window" THEN "none" ELSE holder
        /\ window' = "closed"
        /\ IF debt
           THEN loaded' = TRUE /\ armed' = FALSE
           ELSE UNCHANGED <<loaded, armed>>
        /\ debt' = FALSE

\* A crash or kill -9 at any point.
Die == /\ window # "closed"
       /\ holder' = IF holder = "window" THEN "none" ELSE holder
       /\ window' = "closed"
       /\ debt' = FALSE
       /\ UNCHANGED <<loaded, armed>>

\* The helper sees its pipe close and loads the job.
Fire == /\ window = "closed" /\ armed
        /\ loaded' = TRUE
        /\ armed' = FALSE
        /\ UNCHANGED <<holder, window, debt>>

Next == ServiceStart \/ ServiceCrash \/ Open \/ Arm \/ Bootout \/ Owe \/ Take
        \/ Quit \/ Die \/ Fire

Spec == Init /\ [][Next]_vars /\ WF_vars(Fire) /\ WF_vars(ServiceStart)

\* Whenever the window is gone, the job is loaded or about to be.
NeverLeftOff == window = "closed" => loaded \/ armed

SchedulesComeBack == (window = "closed") ~> (loaded \/ window # "closed")
=============================================================================
