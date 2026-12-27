---------------------------- MODULE TwoWay ----------------------------
CONSTANT Fault
VARIABLES mode, state, here, there, seen, meant
vars == <<mode, state, here, there, seen, meant>>

(* One file. `seen`: both sides had it since two-way began. `meant`: the user deleted it here
   since then. *)
Init == /\ mode = "down" /\ state = "here" /\ here = TRUE /\ there = TRUE
        /\ seen = FALSE /\ meant = FALSE
Start == /\ mode' = "both" /\ meant' = FALSE
         /\ seen' = (Fault = "KeepSeen" /\ seen)
         /\ UNCHANGED <<state, here, there>>
Stop == mode = "both" /\ mode' = "down" /\ UNCHANGED <<state, here, there, seen, meant>>
Delete == here /\ here' = FALSE /\ meant' = (mode = "both") /\ UNCHANGED <<mode, state, there, seen>>
Return == ~here /\ here' = TRUE /\ meant' = FALSE /\ UNCHANGED <<mode, state, there, seen>>
See == /\ mode = "both" /\ here /\ there /\ seen' = TRUE /\ state' = "here"
       /\ UNCHANGED <<mode, here, there, meant>>
Mark == ~here /\ mode = "down" /\ state' = "deleted" /\ UNCHANGED <<mode, here, there, seen, meant>>
Ask == /\ mode = "both" /\ ~here /\ there /\ (seen \/ (Fault = "OldDeletion" /\ state = "deleted"))
       /\ there' = FALSE /\ UNCHANGED <<mode, state, here, seen, meant>>
Next == Start \/ Stop \/ Delete \/ Return \/ See \/ Mark \/ Ask
Spec == Init /\ [][Next]_vars

OnlyMeant == [][there /\ ~there' => meant]_vars
========================================================================
