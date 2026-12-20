--------------------------- MODULE Reconcile ---------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES owner, gate, changes, phase, target, backup, stage, other, error

Init ==
    /\ owner = TRUE /\ gate = "open" /\ changes = {}
    /\ phase = "Ambiguous" /\ target = "old" /\ backup = FALSE /\ stage = TRUE
    /\ other = FALSE /\ error = ""

Die ==
    /\ owner /\ owner' = FALSE
    /\ UNCHANGED <<gate, changes, phase, target, backup, stage, other, error>>

Launch ==
    /\ ~owner /\ owner' = TRUE
    /\ UNCHANGED <<gate, changes, phase, target, backup, stage, other, error>>

Change(item) ==
    /\ item \notin changes
    /\ changes' = changes \cup {item}
    /\ UNCHANGED <<owner, gate, phase, target, backup, stage, other, error>>

SetGate(value) ==
    /\ value # gate /\ gate' = value
    /\ UNCHANGED <<owner, changes, phase, target, backup, stage, other, error>>

Pending == phase \in {"Ambiguous", "RollingBack"}
Allowed == owner /\ gate = "open"
Current == "limit" \notin changes /\ "source" \notin changes

Edit(result) ==
    /\ Pending /\ target = "old" /\ target' = result
    /\ UNCHANGED <<owner, gate, changes, phase, backup, stage, other, error>>

Arrival ==
    /\ target = "missing" /\ target' = "arrival"
    /\ UNCHANGED <<owner, gate, changes, phase, backup, stage, other, error>>

MoveAside ==
    /\ target = "arrival" /\ target' = "missing"
    /\ UNCHANGED <<owner, gate, changes, phase, backup, stage, other, error>>

Backup ==
    /\ Allowed /\ Current /\ phase = "Ambiguous" /\ target = "old"
    /\ target' = "missing" /\ backup' = TRUE
    /\ UNCHANGED <<owner, gate, changes, phase, stage, other, error>>

Install ==
    /\ Allowed /\ phase = "Ambiguous" /\ target = "missing" /\ backup /\ stage
    /\ LET stale == ~Current
           refused == Fault = "WholeGeneration" /\ changes # {}
           publish == (~stale \/ Fault = "IgnoreRevision") /\ ~refused
       IN /\ target' = IF publish THEN "new" ELSE target
          /\ stage' = ~publish
          /\ error' = IF stale /\ publish THEN "stale"
                      ELSE IF ~stale /\ refused THEN "sibling" ELSE error
    /\ UNCHANGED <<owner, gate, changes, phase, backup, other>>

Record ==
    /\ Allowed /\ Current /\ phase = "Ambiguous" /\ target = "new"
    /\ phase' = "Recovered"
    /\ UNCHANGED <<owner, gate, changes, target, backup, stage, other, error>>

CommitOther ==
    /\ Allowed /\ "remote" \in changes /\ ~other
    /\ other' = ~(Fault = "WideLock" /\ Pending)
    /\ error' = IF other' THEN error ELSE "blocked"
    /\ UNCHANGED <<owner, gate, changes, phase, target, backup, stage>>

Remaining(p, t) ==
    IF p = "RolledBack" THEN 0
    ELSE (IF p = "Ambiguous" THEN 1 ELSE 0)
         + (IF t = "new" THEN 3 ELSE IF t = "missing" THEN 2 ELSE 1)

Rollback ==
    /\ Allowed /\ Pending
    /\ LET stranded == (Fault = "Stranded" /\ ~Current /\ backup)
                       \/ (Fault = "RequireOldInode" /\ target \in {"saved", "deleted"})
           blocked == target = "arrival" /\ Fault # "Clobber"
           begin == phase = "Ambiguous"
       IN /\ phase' = IF stranded \/ blocked THEN phase
                      ELSE IF begin \/ backup THEN "RollingBack" ELSE "RolledBack"
          /\ target' = IF stranded \/ blocked \/ begin \/ ~backup THEN target
                       ELSE IF target = "new" THEN "missing" ELSE "old"
          /\ backup' = (target' \in {"missing", "new", "arrival"})
          /\ stage' = (target' # "new")
          /\ error' = IF target = "arrival"
                      THEN (IF target' # target THEN "overwrite" ELSE error)
                      ELSE IF Remaining(phase', target') >= Remaining(phase, target)
                           THEN "stuck" ELSE error
    /\ UNCHANGED <<owner, gate, changes, other>>

Next ==
    \/ Die \/ Launch \/ Arrival \/ MoveAside
    \/ \E result \in {"edit", "saved", "deleted"} : Edit(result)
    \/ \E item \in {"limit", "local", "remote", "source"} : Change(item)
    \/ \E value \in {"open", "paused", "stopped", "wrongRoot"} : SetGate(value)
    \/ Backup \/ Install \/ Record \/ CommitOther \/ Rollback

Copies ==
    /\ (target \in {"old", "edit", "saved", "deleted"}) = ~backup
    /\ (target = "new") = ~stage
    /\ phase = "RolledBack" => (target \in {"old", "edit", "saved", "deleted"} /\ stage)
    /\ phase = "Recovered" => (target = "new" /\ backup)
NoClobber == error # "overwrite"
FreshPublication == error # "stale"
ScopedRecovery == error # "sibling"
IndependentCommit == error # "blocked"
RollbackProgress == error # "stuck"
========================================================================
