---- MODULE Vault ----
EXTENDS Naturals
CONSTANT Fault
VARIABLES saved, active, phase, locked, target
vars == <<saved, active, phase, locked, target>>
Profiles == {"first", "second"}

Init ==
  /\ saved = Profiles /\ active = TRUE
  /\ phase = "request" /\ locked = FALSE
  /\ target \in Profiles

Reset ==
  /\ phase = "request"
  /\ active' = IF Fault = "skipReset" THEN active ELSE FALSE
  /\ phase' = "remove"
  /\ UNCHANGED <<saved, locked, target>>

Remove ==
  /\ phase = "remove"
  /\ saved' = IF locked \/ Fault = "skipRemoval" THEN saved
              ELSE IF Fault = "wrongProfile" THEN saved \ (Profiles \ {target})
              ELSE saved \ {target}
  /\ phase' = IF locked THEN "failed" ELSE "reply"
  /\ UNCHANGED <<active, locked, target>>

Reply ==
  /\ phase = "reply"
  /\ phase' = "acknowledged"
  /\ UNCHANGED <<saved, active, locked, target>>

Restart ==
  /\ phase \in {"remove", "reply", "failed", "acknowledged"}
  /\ active' = FALSE /\ phase' = "request"
  /\ UNCHANGED <<saved, locked, target>>

ChangeLock ==
  /\ locked' = ~locked
  /\ UNCHANGED <<saved, active, phase, target>>

Next == Reset \/ Remove \/ Reply \/ Restart \/ ChangeLock
Spec == Init /\ [][Next]_vars
TypeOK ==
  /\ Fault \in {"none", "skipRemoval", "wrongProfile", "skipReset"}
  /\ saved \subseteq Profiles /\ target \in Profiles
  /\ active \in BOOLEAN /\ locked \in BOOLEAN
  /\ phase \in {"request", "remove", "failed", "reply", "acknowledged"}
Isolation == (Profiles \ {target}) \subseteq saved
Stopped == phase # "request" => ~active
LogoutRemoved == phase = "acknowledged" => target \notin saved
====
