----------------------------- MODULE Remote -----------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES phase, armed, sends, applied, verified, limited, gate, now, early,
          sibling, inspected, stopped, lostStop

Init ==
    /\ phase = "ready" /\ armed = FALSE /\ sends = 0
    /\ applied = FALSE /\ verified = FALSE
    /\ limited = FALSE /\ gate = FALSE /\ now = 0 /\ early = FALSE
    /\ sibling = FALSE /\ inspected = FALSE /\ stopped = FALSE /\ lostStop = FALSE

Reserve ==
    /\ phase = "ready" /\ ~gate /\ ~stopped
    /\ phase' = "unknown" /\ armed' = TRUE
    /\ UNCHANGED <<sends, applied, verified, limited, gate, now, early>>
    /\ UNCHANGED <<sibling, inspected, stopped, lostStop>>

Send(accepted) ==
    /\ armed /\ ~gate /\ ~stopped
    /\ armed' = FALSE /\ sends' = sends + 1 /\ applied' = accepted
    /\ early' = (early \/ (limited /\ now < 600))
    /\ UNCHANGED <<phase, verified, limited, gate, now>>
    /\ UNCHANGED <<sibling, inspected, stopped, lostStop>>

Throttle ==
    /\ now = 0 /\ ~limited
    /\ limited' = TRUE /\ gate' = TRUE
    /\ UNCHANGED <<phase, armed, sends, applied, verified, now, early>>
    /\ UNCHANGED <<sibling, inspected, stopped, lostStop>>

Restart ==
    /\ armed' = FALSE
    /\ gate' = IF Fault = "VolatileDeadline" THEN FALSE ELSE gate
    /\ UNCHANGED <<phase, sends, applied, verified, limited, now, early>>
    /\ UNCHANGED <<sibling, inspected, stopped, lostStop>>

Tick ==
    /\ now < 600
    /\ now' = IF now = 0 THEN 599 ELSE 600
    /\ gate' = (gate /\ now' < 600)
    /\ UNCHANGED <<phase, armed, sends, applied, verified, limited, early>>
    /\ UNCHANGED <<sibling, inspected, stopped, lostStop>>

AddSibling ==
    /\ phase = "unknown" /\ ~sibling /\ sibling' = TRUE
    /\ inspected' = FALSE
    /\ UNCHANGED <<phase, armed, sends, applied, verified, limited, gate, now,
                   early, stopped, lostStop>>

Stop ==
    /\ ~stopped /\ stopped' = TRUE /\ armed' = FALSE
    /\ UNCHANGED <<phase, sends, applied, verified, limited, gate, now, early,
                   sibling, inspected, lostStop>>

Start ==
    /\ stopped /\ stopped' = (gate /\ Fault # "EarlyStart")
    /\ lostStop' = (lostStop \/ (gate /\ ~stopped'))
    /\ UNCHANGED <<phase, armed, sends, applied, verified, limited, gate, now,
                   early, sibling, inspected>>

Inspect(matches, localChanged) ==
    /\ phase = "unknown" /\ ~armed /\ ~gate /\ ~stopped
    /\ early' = (early \/ (limited /\ now < 600))
    /\ inspected' = TRUE
    /\ verified' = (matches /\ applied /\ ~(sibling /\ Fault = "NoInspection"))
    /\ phase' = IF sibling /\ Fault = "NoInspection" THEN "blocked"
                ELSE IF verified' /\ localChanged /\ Fault = "RequireLocal" THEN "unknown"
                ELSE IF verified' THEN "recovered"
                ELSE IF Fault = "BlindRetry" THEN "ready" ELSE "unknown"
    /\ UNCHANGED <<armed, sends, applied, limited, gate, now, sibling, stopped, lostStop>>

Next ==
    \/ Reserve \/ Throttle \/ Restart \/ Tick \/ AddSibling \/ Stop \/ Start
    \/ \E result \in BOOLEAN : Send(result)
    \/ \E result, changed \in BOOLEAN : Inspect(result, changed)

AtMostOnce == sends <= 1
HonorsReset == ~early
Evidence == phase = "recovered" => (verified /\ applied /\ sends = 1)
ReleasesClaim == verified => phase = "recovered"
CanInspect == inspected => phase \in {"unknown", "recovered"}
PreservesStop == ~lostStop
=========================================================================
