----------------------------- MODULE LateMove -----------------------------
EXTENDS Naturals
CONSTANT Fault

(* pending and stopped survive a crash. armed is the owner's single-use
   permission to submit. remote belongs to the filesystem, never the daemon.
   attempt numbers are unique; the same name pair can be tried twice. *)
VARIABLES up, stopped, pending, armed, attempt, remote, reply, old, new,
          recorded, transfer, failedFirst

owner == <<up, stopped, pending, armed, attempt>>
disk == <<old, new>>
vars == <<owner, remote, reply, disk, recorded, transfer, failedFirst>>
Lost == 3
original == old = "file" /\ new = "-"
arrived == old = "-" /\ new = "file"

Init ==
    /\ up = TRUE /\ stopped = FALSE /\ pending = FALSE /\ armed = FALSE /\ attempt = 0
    /\ remote = "idle" /\ reply = 0 /\ old = "file" /\ new = "-" /\ recorded = FALSE
    /\ transfer = "ready" /\ failedFirst = FALSE

Reserve ==
    /\ up /\ ~stopped /\ (~pending \/ Fault = "Overlap") /\ ~recorded
    /\ attempt < 2 /\ original
    /\ pending' = TRUE /\ armed' = TRUE /\ attempt' = attempt + 1
    /\ UNCHANGED <<up, stopped, remote, reply, disk, recorded, transfer, failedFirst>>

Submit ==
    /\ up /\ armed /\ original
    /\ remote' = "waiting" /\ armed' = FALSE
    /\ UNCHANGED <<up, stopped, pending, attempt, reply, disk, recorded, transfer, failedFirst>>

Cancel ==
    /\ up /\ armed /\ ~original
    /\ armed' = FALSE /\ pending' = FALSE
    /\ UNCHANGED <<up, stopped, attempt, remote, reply, disk, recorded, transfer, failedFirst>>

Stop ==
    /\ up /\ ~stopped /\ (Fault # "Wait" \/ ~pending)
    /\ stopped' = TRUE
    /\ armed' = (armed /\ Fault = "LateSubmit")
    /\ pending' = (pending /\ (~armed \/ armed') /\ Fault # "Forget")
    /\ transfer' = IF transfer = "active" /\ Fault # "Drain" THEN "ready" ELSE transfer
    /\ UNCHANGED <<up, attempt, remote, reply, disk, recorded, failedFirst>>

Start ==
    /\ up /\ stopped /\ stopped' = FALSE
    /\ pending' = (pending /\ Fault # "Reuse")
    /\ UNCHANGED <<up, armed, attempt, remote, reply, disk, recorded, transfer, failedFirst>>

Crash ==
    /\ up /\ up' = FALSE /\ armed' = FALSE
    /\ reply' = IF pending THEN Lost ELSE 0
    /\ transfer' = IF transfer = "active" THEN "ready" ELSE transfer
    /\ UNCHANGED <<stopped, pending, attempt, remote, disk, recorded, failedFirst>>

Restart ==
    /\ ~up /\ up' = TRUE
    /\ stopped' = (stopped /\ Fault # "VolatileStop")
    /\ pending' = (pending /\ Fault # "VolatileClaim")
    /\ UNCHANGED <<armed, attempt, remote, reply, disk, recorded, transfer, failedFirst>>

(* A path-based no-replace rename can move an edit made after submission.
   It may also fail without changing either path. *)
Finish ==
    /\ remote = "waiting"
    /\ \E ok \in BOOLEAN :
        LET moved == ok /\ old # "-" /\ (new = "-" \/ Fault = "Replace")
        IN /\ old' = IF moved THEN "-" ELSE old
           /\ new' = IF moved THEN old ELSE new
           /\ remote' = IF moved THEN "moved" ELSE "failed"
    /\ failedFirst' = (failedFirst \/ (attempt = 1 /\ remote' = "failed"))
    /\ UNCHANGED <<owner, reply, recorded, transfer>>

(* A terminal answer for this exact attempt. Only the optional stronger
   filesystem contract can provide such evidence across a crash. *)
Evidence ==
    /\ up /\ pending /\ ~armed
    /\ (reply = 0 \/ (reply = Lost /\ Fault = "WithFence"))
    /\ remote \in {"moved", "failed"}
    /\ reply' = attempt
    /\ UNCHANGED <<owner, remote, disk, recorded, transfer, failedFirst>>

(* A delayed duplicate of attempt one's failure. *)
Stale ==
    /\ up /\ pending /\ failedFirst /\ attempt = 2 /\ reply = 0 /\ remote = "waiting"
    /\ reply' = IF Fault = "Stale" THEN 1 ELSE 0
    /\ UNCHANGED <<owner, remote, disk, recorded, transfer, failedFirst>>

Verify ==
    /\ up /\ pending /\ ~armed
    /\ (reply \in {1, 2} \/ (reply = Lost /\ Fault = "OldOnly" /\ original)
         \/ (reply = Lost /\ Fault = "NewOnly" /\ arrived))
    /\ (original \/ arrived \/ Fault = "SkipCheck")
    /\ recorded' = (arrived \/ (Fault = "SkipCheck" /\ remote = "moved"))
    /\ pending' = FALSE /\ reply' = 0
    /\ remote' = IF remote = "waiting" THEN remote ELSE "idle"
    /\ UNCHANGED <<up, stopped, armed, attempt, disk, transfer, failedFirst>>

User ==
    /\ \/ /\ old = "file" /\ old' = "edit" /\ new' = new
       \/ /\ new = "-" /\ new' = "other" /\ old' = old
       \/ /\ original /\ old' = "-" /\ new' = "file"
       \/ /\ old = "-" /\ old' = "other" /\ new' = new
       \/ /\ new = "file" /\ new' = "edit" /\ old' = old
    /\ UNCHANGED <<owner, remote, reply, recorded, transfer, failedFirst>>

(* A competing download can fill either empty path. *)
Fill ==
    /\ up /\ ~stopped
    /\ \/ /\ old = "-" /\ (~pending \/ Fault = "FreeSource")
          /\ old' = "download" /\ new' = new
       \/ /\ new = "-" /\ (~pending \/ Fault = "FreeTarget")
          /\ new' = "download" /\ old' = old
    /\ UNCHANGED <<owner, remote, reply, recorded, transfer, failedFirst>>

Sibling ==
    /\ up /\ ~stopped /\ transfer # "done" /\ (Fault # "WideLock" \/ ~pending)
    /\ transfer' = IF transfer = "ready" THEN "active" ELSE "done"
    /\ UNCHANGED <<owner, remote, reply, disk, recorded, failedFirst>>

Next == Reserve \/ Submit \/ Cancel \/ Stop \/ Start \/ Crash \/ Restart \/ Finish
        \/ Evidence \/ Stale \/ Verify \/ User \/ Sibling \/ Fill
Spec == Init /\ [][Next]_vars /\ WF_vars(Sibling)

Shown == up /\ pending /\ (~stopped \/ Fault # "Hide")
Visible == up /\ pending => Shown
CanStop == up /\ ~stopped => ENABLED Stop
Drained == stopped => transfer # "active"
Progress == (<>[](up /\ ~stopped)) => <>(transfer = "done")
Exclusive == pending => ~(ENABLED Reserve \/ ENABLED Fill)
InFlight == remote = "waiting" => pending
Current == reply \in {0, Lost, attempt}
CanVerify == up /\ pending /\ reply = attempt /\ (original \/ arrived) => ENABLED Verify
Durable == [][stopped /\ ~stopped' => Start]_vars
NoNewMove == [][stopped => ~(remote # "waiting" /\ remote' = "waiting")]_vars
Reserved == [][pending /\ ~pending' =>
    (armed /\ (stopped' \/ ~original)) \/ (reply = attempt /\ (original \/ arrived))]_vars
NoClobber == [][new = "other" => new' = "other"]_vars
Verified == [][~recorded /\ recorded' => arrived /\ reply = attempt]_vars

(* Deliberately stronger claims. Check their counterexamples separately. *)
AlwaysRecoverable == up /\ pending /\ remote = "failed" /\ original =>
    (ENABLED Evidence \/ ENABLED Verify)
EditStaysPut == [][old = "edit" => old' = "edit"]_vars
===========================================================================
