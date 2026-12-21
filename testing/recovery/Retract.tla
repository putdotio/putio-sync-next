---------------------------- MODULE Retract ----------------------------
CONSTANT SkipCheck
VARIABLES replace, phase, target, stage, backup, saved, edited

Init ==
    /\ replace \in BOOLEAN /\ backup = replace
    /\ phase = "RollingBack" /\ target = "installed" /\ stage = "empty"
    /\ saved = FALSE /\ edited = FALSE

Inspect ==
    /\ phase = "RollingBack" /\ target = "installed" /\ stage = "empty"
    /\ phase' = "Checked"
    /\ UNCHANGED <<replace, target, stage, backup, saved, edited>>

Save ==
    /\ target = "installed" /\ ~edited
    /\ target' = "editor" /\ edited' = TRUE
    /\ UNCHANGED <<replace, phase, stage, backup, saved>>

Move ==
    /\ phase = "Checked" /\ target # "empty" /\ stage = "empty"
    /\ stage' = target /\ target' = "empty" /\ phase' = "RollingBack"
    /\ UNCHANGED <<replace, backup, saved, edited>>

WriteOpenFile ==
    /\ phase = "RollingBack" /\ stage = "installed" /\ ~edited
    /\ stage' = "editor" /\ edited' = TRUE
    /\ UNCHANGED <<replace, phase, target, backup, saved>>

Restart ==
    /\ phase \in {"Checked", "Review"} /\ phase' = "RollingBack"
    /\ UNCHANGED <<replace, target, stage, backup, saved, edited>>

Resume ==
    /\ phase = "RollingBack" /\ target = "empty"
    /\ LET refuse == stage = "editor" /\ ~SkipCheck
       IN /\ phase' = IF refuse THEN "Review" ELSE "RolledBack"
          /\ target' = IF backup /\ ~refuse THEN "original" ELSE target
          /\ backup' = (backup /\ refuse)
    /\ UNCHANGED <<replace, stage, saved, edited>>

Recover ==
    /\ phase = "Review" /\ stage = "editor"
    /\ saved' = TRUE /\ stage' = "empty" /\ phase' = "RollingBack"
    /\ UNCHANGED <<replace, target, backup, edited>>

Idle ==
    /\ phase = "RolledBack" \/ (phase = "RollingBack" /\ target = "editor")
    /\ UNCHANGED <<replace, phase, target, stage, backup, saved, edited>>

Next == Inspect \/ Save \/ Move \/ WriteOpenFile \/ Restart \/ Resume \/ Recover \/ Idle

Visible == phase = "RolledBack" => (~edited \/ saved)
Preserved == edited => (target = "editor" \/ stage = "editor" \/ saved)
Original == replace => (backup \/ target = "original")
========================================================================
