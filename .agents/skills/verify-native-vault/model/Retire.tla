----------------------------- MODULE Retire -----------------------------
CONSTANT Fault
VARIABLES phase, slot, checked, bad
Init == /\ phase = "waiting" /\ slot = "original" /\ checked = FALSE /\ bad = FALSE
Reply ==
    /\ phase = "waiting"
    /\ phase' \in {"file", "unknown", "transfer"}
    /\ UNCHANGED <<slot, checked, bad>>
Replace ==
    /\ ~checked /\ slot = "original"
    /\ slot' = "different"
    /\ UNCHANGED <<phase, checked, bad>>
Check ==
    /\ ~checked /\ (phase = "file" \/ Fault = "Early")
    /\ (slot = "original" \/ Fault = "Wrong")
    /\ checked' = TRUE
    /\ UNCHANGED <<phase, slot, bad>>
Remove ==
    /\ checked
    /\ slot' = "absent" /\ checked' = FALSE
    /\ bad' = (slot = "different" \/ phase # "file")
    /\ UNCHANGED phase
Mark ==
    /\ phase = "file" /\ (slot = "absent" \/ Fault = "Skip")
    /\ phase' = "finished"
    /\ UNCHANGED <<slot, checked, bad>>
Crash ==
    /\ checked' = FALSE
    /\ UNCHANGED <<phase, slot, bad>>
Next == Reply \/ Replace \/ Check \/ Remove \/ Mark \/ Crash
Authorized == ~bad
Removed == phase # "finished" \/ slot = "absent"
=========================================================================
