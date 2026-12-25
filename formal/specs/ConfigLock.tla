----------------------------- MODULE ConfigLock -----------------------------
(* The master password: rclone.conf and the database are plaintext while
   unlocked and .enc while locked (crates/gn-drive-core/src/auth.rs:
   decrypt_config_files, encrypt_config_files, recover_from_crash). The app can
   be killed at any step; the newest content of each file must stay in a file
   that the next start keeps. *)
EXTENDS Naturals

CONSTANTS
    DropEncOnUnlock, \* unlock removes the .enc before the app writes
    EncryptFirst,    \* lock writes every .enc before a plaintext file goes
    Edits            \* bound on writes while unlocked

Files == {"conf", "db"}
None == 100 \* no such file

VARIABLES
    app,    \* "locked", "unlocking", "unlocked", "locking", "down"
    plain,  \* version in the plaintext file
    enc,    \* version in the .enc file
    want    \* the newest version the user wrote

vars == <<app, plain, enc, want>>

Init ==
    /\ app = "locked"
    /\ plain = [f \in Files |-> None]
    /\ enc = [f \in Files |-> 0]
    /\ want = [f \in Files |-> 0]

(* Each rename puts one decrypted file in place. *)
StartUnlock == app = "locked" /\ app' = "unlocking" /\ UNCHANGED <<plain, enc, want>>

Place(f) ==
    /\ app = "unlocking"
    /\ enc[f] # None /\ plain[f] # enc[f]
    /\ plain' = [plain EXCEPT ![f] = enc[f]]
    /\ UNCHANGED <<app, enc, want>>

Placed == \A f \in Files : enc[f] # None => plain[f] = enc[f]

(* Only after every file is in place. *)
Drop(f) ==
    /\ app = "unlocking" /\ Placed
    /\ DropEncOnUnlock /\ enc[f] # None
    /\ enc' = [enc EXCEPT ![f] = None]
    /\ UNCHANGED <<app, plain, want>>

Unlocked ==
    /\ app = "unlocking" /\ Placed
    /\ DropEncOnUnlock => \A f \in Files : enc[f] = None
    /\ app' = "unlocked"
    /\ UNCHANGED <<plain, enc, want>>

Edit(f) ==
    /\ app = "unlocked" /\ want[f] < Edits
    /\ want' = [want EXCEPT ![f] = @ + 1]
    /\ plain' = [plain EXCEPT ![f] = want[f] + 1]
    /\ UNCHANGED <<app, enc>>

StartLock == app = "unlocked" /\ app' = "locking" /\ UNCHANGED <<plain, enc, want>>

Encrypt(f) ==
    /\ app = "locking"
    /\ plain[f] # None /\ enc[f] # plain[f]
    /\ enc' = [enc EXCEPT ![f] = plain[f]]
    /\ UNCHANGED <<app, plain, want>>

Remove(f) ==
    /\ app = "locking" /\ plain[f] # None
    /\ EncryptFirst => \A g \in Files : plain[g] # None => enc[g] = plain[g]
    /\ plain' = [plain EXCEPT ![f] = None]
    /\ UNCHANGED <<app, enc, want>>

Locked ==
    /\ app = "locking"
    /\ \A f \in Files : plain[f] = None /\ enc[f] # None
    /\ app' = "locked"
    /\ UNCHANGED <<plain, enc, want>>

Kill == app # "down" /\ app' = "down" /\ UNCHANGED <<plain, enc, want>>

(* recover_from_crash with a password set: where both exist, the .enc stays. *)
Start ==
    /\ app = "down"
    /\ app' = "locked"
    /\ plain' = [f \in Files |->
                    IF plain[f] # None /\ enc[f] # None THEN None ELSE plain[f]]
    /\ UNCHANGED <<enc, want>>

Next ==
    \/ StartUnlock \/ Unlocked \/ StartLock \/ Locked \/ Kill \/ Start
    \/ \E f \in Files : Place(f) \/ Drop(f) \/ Edit(f) \/ Encrypt(f) \/ Remove(f)

Spec == Init /\ [][Next]_vars

(* The newest content is in a file, and in one the next start does not throw
   away or unlock does not write over. *)
NothingLost ==
    \A f \in Files :
        IF enc[f] # None /\ plain[f] # None
        THEN enc[f] = want[f]
        ELSE want[f] \in {plain[f], enc[f]}

=============================================================================
