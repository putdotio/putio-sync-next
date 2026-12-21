------------------------------ MODULE Tus ------------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES phase, source, identity, vault, lower, upper, stopped, permit,
          posts, remote, receipt, error

Length == 4
Chunk == 2
EndAt(start) == IF start + Chunk < Length THEN start + Chunk ELSE Length

Init ==
    /\ phase = "ready" /\ source = "original" /\ identity = "none"
    /\ vault = "missing" /\ lower = 0 /\ upper = 0
    /\ stopped = FALSE /\ permit = "none"
    /\ posts = 0 /\ remote = 0 /\ receipt = FALSE /\ error = ""

Reserve ==
    /\ phase = "ready" /\ ~stopped /\ permit = "none"
    /\ phase' = IF Fault = "LateReserve" THEN "ready" ELSE "reserved"
    /\ identity' = source /\ permit' = "post"
    /\ UNCHANGED <<source, vault, lower, upper, stopped, posts, remote, receipt, error>>

Post(reply) ==
    /\ permit = "post" /\ ~stopped /\ source = identity /\ posts < 2
    /\ posts' = posts + 1
    /\ permit' = IF reply THEN "location" ELSE "none"
    /\ UNCHANGED <<phase, source, identity, vault, lower, upper, stopped, remote, receipt, error>>

Save ==
    /\ permit = "location" /\ vault' = "session" /\ permit' = "bind"
    /\ UNCHANGED <<phase, source, identity, lower, upper, stopped, posts, remote, receipt, error>>

Bind ==
    /\ permit = "bind" /\ vault = "session"
    /\ phase' = "bound" /\ permit' = "none"
    /\ UNCHANGED <<source, identity, vault, lower, upper, stopped, posts, remote, receipt, error>>

Restart ==
    /\ permit' = IF Fault = "Repost" /\ phase = "reserved" /\ vault = "missing"
                 THEN "post"
                 ELSE IF Fault = "ReusePermit" /\ phase = "bound" /\ upper > lower
                      THEN "patch" ELSE "none"
    /\ upper' = IF Fault = "VolatileBounds" THEN lower ELSE upper
    /\ UNCHANGED <<phase, source, identity, vault, lower, stopped, posts, remote, receipt, error>>

Stop ==
    /\ ~stopped /\ stopped' = TRUE
    /\ permit' = IF permit \in {"location", "bind"} THEN permit ELSE "none"
    /\ UNCHANGED <<phase, source, identity, vault, lower, upper, posts, remote, receipt, error>>

Start ==
    /\ stopped /\ stopped' = FALSE
    /\ UNCHANGED <<phase, source, identity, vault, lower, upper, permit, posts, remote, receipt, error>>

Edit ==
    /\ source = "original" /\ source' = "edited"
    /\ UNCHANGED <<phase, identity, vault, lower, upper, stopped, permit, posts, remote, receipt, error>>

ChangeVault(value) ==
    /\ vault = "session" /\ vault' = value
    /\ UNCHANGED <<phase, source, identity, lower, upper, stopped, permit, posts, remote, receipt, error>>

Allowed ==
    /\ ~stopped \/ Fault = "IgnoreStop"
    /\ source = identity \/ Fault = "StaleSource"
    /\ vault = "session" \/ (vault = "missing" /\ Fault = "MissingLocation")
                          \/ (vault = "other" /\ Fault = "WrongLocation")

Head(offset) ==
    /\ permit = "none" /\ Allowed
    /\ phase = "bound" \/ (phase = "reserved" /\ Fault = "Unbound")
    /\ offset = remote \/ offset < lower \/ offset > upper
    /\ LET accept == (offset >= lower \/ Fault = "Regress")
                     /\ (offset <= upper \/ Fault = "Jump")
           send == accept /\ offset < Length
       IN /\ phase' = IF ~accept THEN "review"
                      ELSE IF send THEN phase
                      ELSE IF Fault = "FullReceipt" THEN "confirmed" ELSE "unknown"
          /\ permit' = IF send THEN "patch" ELSE "none"
          /\ lower' = IF accept THEN offset ELSE lower
          /\ upper' = IF send /\ Fault # "LateIntent" THEN EndAt(offset)
                      ELSE IF accept THEN offset ELSE upper
    /\ UNCHANGED <<source, identity, vault, stopped, posts, remote, receipt, error>>

Patch(progress, reply) ==
    /\ permit = "patch" /\ Allowed
    /\ LET end == EndAt(lower)
           reached == lower + progress
           matches == vault = "session" /\ lower = remote
       IN /\ reached <= end /\ (reply => reached = end)
          /\ matches \/ (progress = 0 /\ ~reply)
          /\ remote' = IF matches THEN reached ELSE remote
          /\ receipt' = (reply /\ reached = Length)
          /\ phase' = IF receipt' THEN "confirmed" ELSE phase
          /\ lower' = IF reply THEN reached ELSE lower
          /\ upper' = IF reply THEN reached ELSE upper
          /\ error' = IF stopped THEN "stopped"
                      ELSE IF phase # "bound" THEN "unbound"
                      ELSE IF vault # "session" THEN vault
                      ELSE IF source # identity THEN "edited"
                      ELSE IF lower # remote THEN "offset"
                      ELSE IF upper # end THEN "intent" ELSE error
    /\ permit' = "none"
    /\ UNCHANGED <<source, identity, vault, stopped, posts>>

Next ==
    \/ Reserve \/ Save \/ Bind \/ Restart \/ Stop \/ Start \/ Edit
    \/ \E reply \in BOOLEAN : Post(reply)
    \/ \E value \in {"missing", "other"} : ChangeVault(value)
    \/ \E offset \in 0..Length : Head(offset)
    \/ \E progress \in 0..Chunk : \E reply \in BOOLEAN : Patch(progress, reply)

Reserved == posts = 0 \/ phase # "ready"
OnePost == posts <= 1
BoundSession == error # "unbound"
PrivateLocation == error \notin {"missing", "other"}
CurrentSource == error # "edited"
HonorsStop == error # "stopped"
ExactOffset == error # "offset"
DurableIntent == error # "intent"
ReceiptEvidence == (phase = "confirmed") = receipt
Bounds == lower <= remote /\ remote <= upper /\ upper <= Length /\ upper <= lower + Chunk
========================================================================
