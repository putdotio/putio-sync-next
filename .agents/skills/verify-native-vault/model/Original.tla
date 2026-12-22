---------------------------- MODULE Original ----------------------------
CONSTANT Fault
VARIABLES phase, slot, proof, authorized
Init == /\ phase = "unknown" /\ slot = "matching"
        /\ proof = "none" /\ authorized = FALSE
Read ==
    /\ phase = "unknown"
    /\ proof' \in {"differentId", "wrongBytes", "matching", "metadata"}
    /\ UNCHANGED <<phase, slot, authorized>>
Save ==
    /\ phase = "unknown"
    /\ (proof = "matching" \/ proof = Fault)
    /\ phase' = "cleanup"
    /\ authorized' = (proof = "matching")
    /\ proof' = "none"
    /\ UNCHANGED slot
Replace ==
    /\ slot = "matching" /\ slot' = "other"
    /\ UNCHANGED <<phase, proof, authorized>>
Remove ==
    /\ (phase = "cleanup" \/ (Fault = "volatile" /\ proof = "matching"))
    /\ slot = "matching"
    /\ slot' = "absent"
    /\ UNCHANGED <<phase, proof, authorized>>
Mark ==
    /\ phase = "cleanup" /\ (slot = "absent" \/ Fault = "skipRemoval")
    /\ phase' = "retired"
    /\ UNCHANGED <<slot, proof, authorized>>
Restart ==
    /\ proof' = "none"
    /\ UNCHANGED <<phase, slot, authorized>>
Next == Read \/ Save \/ Replace \/ Remove \/ Mark \/ Restart
Durable == slot = "absent" => authorized
Verified == phase # "unknown" => authorized
Retired == phase = "retired" => slot = "absent"
=========================================================================
