----------------------------- MODULE Remote -----------------------------
EXTENDS Naturals

CONSTANT Fault
VARIABLES phase, armed, sends, applied, verified, limited, gate, now, early

Init ==
    /\ phase = "ready" /\ armed = FALSE /\ sends = 0
    /\ applied = FALSE /\ verified = FALSE
    /\ limited = FALSE /\ gate = FALSE /\ now = 0 /\ early = FALSE

Reserve ==
    /\ phase = "ready" /\ ~gate
    /\ phase' = "unknown" /\ armed' = TRUE
    /\ UNCHANGED <<sends, applied, verified, limited, gate, now, early>>

Send(accepted) ==
    /\ armed /\ ~gate
    /\ armed' = FALSE /\ sends' = sends + 1 /\ applied' = accepted
    /\ early' = (early \/ (limited /\ now < 600))
    /\ UNCHANGED <<phase, verified, limited, gate, now>>

Throttle ==
    /\ now = 0 /\ ~limited
    /\ limited' = TRUE /\ gate' = TRUE
    /\ UNCHANGED <<phase, armed, sends, applied, verified, now, early>>

Restart ==
    /\ armed' = FALSE
    /\ gate' = IF Fault = "VolatileDeadline" THEN FALSE ELSE gate
    /\ UNCHANGED <<phase, sends, applied, verified, limited, now, early>>

Tick ==
    /\ now < 600
    /\ now' = IF now = 0 THEN 599 ELSE 600
    /\ gate' = (gate /\ now' < 600)
    /\ UNCHANGED <<phase, armed, sends, applied, verified, limited, early>>

Inspect(matches) ==
    /\ phase = "unknown" /\ ~armed /\ ~gate
    /\ early' = (early \/ (limited /\ now < 600))
    /\ verified' = (matches /\ applied)
    /\ phase' = IF matches /\ applied THEN "recovered"
                ELSE IF Fault = "BlindRetry" THEN "ready" ELSE "unknown"
    /\ UNCHANGED <<armed, sends, applied, limited, gate, now>>

Next ==
    \/ Reserve \/ Throttle \/ Restart \/ Tick
    \/ \E result \in BOOLEAN : Send(result) \/ Inspect(result)

AtMostOnce == sends <= 1
HonorsReset == ~early
Evidence == phase = "recovered" => (verified /\ applied /\ sends = 1)
=========================================================================
