---------------------------- MODULE Removal ----------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES owner, gate, remote, moved, phase, local, writes, error, requests

Init ==
    /\ owner = TRUE /\ gate = TRUE /\ remote = "old" /\ moved = FALSE
    /\ phase = "pending" /\ local = "old" /\ writes = 0 /\ error = "" /\ requests = 0

Restart ==
    /\ owner' = ~owner
    /\ phase' = IF owner /\ Fault = "Volatile" /\ phase = "removed" THEN "pending" ELSE phase
    /\ error' = IF phase = "removed" /\ phase' # phase THEN "lost" ELSE error
    /\ UNCHANGED <<gate, remote, moved, local, writes, requests>>

Toggle ==
    /\ gate' = ~gate
    /\ UNCHANGED <<owner, remote, moved, phase, local, writes, error, requests>>

Move ==
    /\ moved' = ~moved
    /\ UNCHANGED <<owner, gate, remote, phase, local, writes, error, requests>>

Replace ==
    /\ remote = "old" /\ remote' = "new"
    /\ UNCHANGED <<owner, gate, moved, phase, local, writes, error, requests>>

Disappear ==
    /\ local = "old" /\ local' = "missing"
    /\ UNCHANGED <<owner, gate, remote, moved, phase, writes, error, requests>>

Record ==
    /\ owner /\ gate /\ phase = "pending" /\ local = "old" /\ remote = "old"
    /\ phase' = "complete"
    /\ UNCHANGED <<owner, gate, remote, moved, local, writes, error, requests>>

Eligible == gate /\ phase = "complete" /\ local = "missing" /\ remote = "old" /\ ~moved

Scan ==
    /\ owner
    /\ UNCHANGED <<owner, gate, remote, moved, local, writes>>
    /\ LET mark == Eligible \/ (Fault = "Absence" /\ phase # "removed" /\ local = "missing")
           fetch == gate /\ phase = "removed" /\ local = "missing" /\
                    ((remote = "new" /\ Fault # "Size") \/ (moved /\ Fault = "Path"))
           duplicate == Fault = "Duplicate" /\ phase = "prepared" /\ gate
       IN /\ phase' = IF mark THEN "removed" ELSE IF fetch THEN "prepared" ELSE phase
          /\ requests' = IF fetch \/ duplicate THEN requests + 1 ELSE requests
          /\ error' = IF mark /\ ~Eligible THEN "false"
                      ELSE IF fetch /\ remote = "old" THEN "repeat"
                      ELSE IF gate /\ phase = "removed" /\ remote = "new" /\ ~fetch THEN "missed"
                      ELSE error

Publish ==
    /\ owner /\ gate /\ phase = "prepared" /\ local = "missing"
    /\ phase' = "installed" /\ local' = remote /\ writes' = writes + 1
    /\ UNCHANGED <<owner, gate, remote, moved, error, requests>>

Finish ==
    /\ owner /\ gate /\ phase = "installed" /\ local = remote
    /\ phase' = "committed"
    /\ UNCHANGED <<owner, gate, remote, moved, local, writes, error, requests>>

Next == Restart \/ Toggle \/ Move \/ Replace \/ Disappear \/ Record \/ Scan \/ Publish \/ Finish

Durable == error # "lost"
Confirmed == error # "false"
Suppressed == error # "repeat"
Changed == error # "missed"
Once == writes <= requests /\ requests <= 1
========================================================================
