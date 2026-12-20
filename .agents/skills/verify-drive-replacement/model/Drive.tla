---- MODULE Drive ----
EXTENDS Naturals
CONSTANT CheckUUID
VARIABLES mounted, opened, phase, inspection
vars == <<mounted, opened, phase, inspection>>
Volumes == {"original", "replacement", "absent"}

Init ==
  /\ mounted = "original"
  /\ opened = "absent"
  /\ phase = "open"
  /\ inspection = 1

Swap ==
  /\ mounted' \in IF mounted = "absent" THEN {"original", "replacement"} ELSE {"absent"}
  /\ UNCHANGED <<opened, phase, inspection>>

Open ==
  /\ phase = "open"
  /\ opened' = mounted
  /\ phase' = IF mounted = "absent" THEN "rejected" ELSE "identity"
  /\ UNCHANGED <<mounted, inspection>>

CheckIdentity ==
  /\ phase = "identity"
  /\ phase' = IF CheckUUID /\ opened # "original" THEN "rejected" ELSE "marker"
  /\ UNCHANGED <<mounted, opened, inspection>>

CheckMarker ==
  /\ phase = "marker"
  /\ phase' = "accepted"
  /\ UNCHANGED <<mounted, opened, inspection>>

InspectAgain ==
  /\ phase = "accepted" /\ inspection < 3
  /\ inspection' = inspection + 1
  /\ phase' = "open" /\ opened' = "absent"
  /\ UNCHANGED mounted

Restart ==
  /\ phase # "open"
  /\ phase' = "open" /\ opened' = "absent" /\ inspection' = 1
  /\ UNCHANGED mounted

Next == Swap \/ Open \/ CheckIdentity \/ CheckMarker \/ InspectAgain \/ Restart
Spec == Init /\ [][Next]_vars
TypeOK ==
  /\ mounted \in Volumes /\ opened \in Volumes /\ inspection \in 1..3
  /\ phase \in {"open", "identity", "marker", "accepted", "rejected"}
OriginalOnly == phase = "accepted" => opened = "original"
====
