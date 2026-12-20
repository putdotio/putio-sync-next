--------------------------- MODULE Recovery ---------------------------
EXTENDS Naturals, FiniteSets

CONSTANT Fault
VARIABLES owners, stopped, client, claim, cancelled, stage, target, backup,
          writes, receipt, baseline, names, replies

Launch(owner) ==
    /\ owner \notin owners
    /\ owners = {} \/ Fault = "NoLock"
    /\ owners' = owners \cup {owner}
    /\ UNCHANGED <<stopped, client, claim, cancelled, stage, target, backup,
                   writes, receipt, baseline, names, replies>>

Die(owner) ==
    /\ owner \in owners
    /\ owners' = owners \ {owner}
    /\ client' = 0
    /\ receipt' = IF Fault = "VolatileReceipt" /\ client # 0 THEN 0 ELSE receipt
    /\ UNCHANGED <<stopped, claim, cancelled, stage, target, backup, writes,
                   baseline, names, replies>>

Idle == owners # {} /\ client = 0

SetStop(value) ==
    /\ Idle
    /\ stopped # value
    /\ stopped' = value
    /\ UNCHANGED <<owners, client, claim, cancelled, stage, target, backup,
                   writes, receipt, baseline, names, replies>>

Confirm(request, caller) ==
    /\ Idle /\ ~stopped
    /\ request \notin cancelled
    /\ claim \in {0, request} /\ receipt = 0
    /\ client' = caller /\ claim' = request
    /\ UNCHANGED <<owners, stopped, cancelled, stage, target, backup,
                   writes, receipt, baseline, names, replies>>

Cancel(request) ==
    /\ Idle /\ request \notin cancelled
    /\ request # claim \/ Fault = "LateCancel"
    /\ cancelled' = cancelled \cup {request}
    /\ stage' = stage \ {request}
    /\ UNCHANGED <<owners, stopped, client, claim, target, backup, writes,
                   receipt, baseline, names, replies>>

Backup ==
    /\ client # 0 /\ target = "old"
    /\ target' = "missing" /\ backup' = TRUE
    /\ UNCHANGED <<owners, stopped, client, claim, cancelled, stage,
                   writes, receipt, baseline, names, replies>>

Install ==
    /\ client # 0 /\ target = "missing" /\ backup
    /\ claim \in stage
    /\ target' = "new" /\ stage' = stage \ {claim}
    /\ writes' = writes + 1
    /\ UNCHANGED <<owners, stopped, client, claim, cancelled, backup,
                   receipt, baseline, names, replies>>

Record ==
    /\ client # 0 /\ target = "new" /\ receipt = 0
    /\ receipt' = claim /\ baseline' = claim /\ names' = claim
    /\ UNCHANGED <<owners, stopped, client, claim, cancelled, stage,
                   target, backup, writes, replies>>

Reply ==
    /\ client # 0 /\ receipt # 0
    /\ replies' = replies \cup {client} /\ client' = 0
    /\ UNCHANGED <<owners, stopped, claim, cancelled, stage, target, backup,
                   writes, receipt, baseline, names>>

Retry(caller) ==
    /\ Idle /\ receipt # 0
    /\ replies' = replies \cup {caller}
    /\ UNCHANGED <<owners, stopped, client, claim, cancelled, stage,
                   target, backup, writes, receipt, baseline, names>>

Init ==
    /\ owners = {} /\ stopped = FALSE /\ client = 0
    /\ claim = 0 /\ cancelled = {} /\ stage = {1, 2}
    /\ target = "old" /\ backup = FALSE /\ writes = 0
    /\ receipt = 0 /\ baseline = 0 /\ names = 0 /\ replies = {}

Next ==
    \/ \E owner \in {1, 2} : Launch(owner) \/ Die(owner)
    \/ \E value \in BOOLEAN : SetStop(value)
    \/ \E request, caller \in {1, 2} : Confirm(request, caller)
    \/ \E request \in {1, 2} : Cancel(request)
    \/ Backup \/ Install \/ Record \/ Reply
    \/ \E caller \in {1, 2} : Retry(caller)

OneOwner == Cardinality(owners) <= 1
StoppedIsIdle == (stopped \/ owners = {}) => client = 0
CancellationWins == claim \notin cancelled
Recoverable ==
    /\ target = "old" \/ backup
    /\ claim # 0 => (claim \in stage \/ target = "new")
    /\ writes <= 1
Checkpoint ==
    /\ receipt = baseline /\ receipt = names
    /\ receipt # 0 => (receipt = claim /\ target = "new" /\ writes = 1)
    /\ replies # {} => receipt # 0
=======================================================================
