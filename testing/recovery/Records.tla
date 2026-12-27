---------------------------- MODULE Records ----------------------------
EXTENDS Naturals, FiniteSets

CONSTANTS Fault, Events, Scope
VARIABLES cloud, list, miss, was, disk, drive, recs, req, kept, mem, left, gone, mine, count, once
vars == <<cloud, list, miss, was, disk, drive, recs, req, kept, mem, left, gone, mine, count, once>>

(* put.io IDs, inodes and record numbers. 0 is the paired folder on each side.
   File 3 and folder 6 are new on put.io. A removed pair still has records for both IDs. *)
Files == 1..3
Dirs == 4..6
Ids == Files \cup Dirs
Inodes == 1..7
Nums == 1..6
Names == {"a", "b"}
Private == 9

NoItem == [k |-> "-", p |-> 0, n |-> "", v |-> 0]
NoFile == [gen |-> 0, k |-> "-", d |-> 0, n |-> "", b |-> 0, own |-> 0]
NoRec == [gen |-> 0, k |-> "-", p |-> 0, n |-> "", id |-> 0, s |-> "", x |-> 0, v |-> 0, yours |-> FALSE]
NoReq == [gen |-> 0, handle |-> FALSE, k |-> "-", id |-> 0, p |-> 0, n |-> "", v |-> 0, x |-> 0, old |-> 0, pub |-> FALSE]
Item(k, p, n, v) == [k |-> k, p |-> p, n |-> n, v |-> v]
Entry(k, d, n, b, own) == [gen |-> IF k = "d" THEN 1 ELSE 0, k |-> k, d |-> d, n |-> n, b |-> b, own |-> own]
Rec(k, p, n, id, s, x, v) ==
    [gen |-> IF k = "d" THEN 1 ELSE 0, k |-> k, p |-> p, n |-> n, id |-> id, s |-> s, x |-> x, v |-> v, yours |-> FALSE]
Min(S) == CHOOSE x \in S : \A y \in S : x <= y

(* The file that an ID stands for, also after an overwrite. *)
Root(i) == IF i \in Files THEN was[i] ELSE i

RECURSIVE Over(_)
Over(i) == IF i = 0 THEN {} ELSE IF cloud[i].k = "-" THEN {} ELSE {i} \cup Over(cloud[i].p)
RECURSIVE Below(_)
Below(x) == {x} \cup UNION {Below(y) : y \in {y \in Inodes : disk[y].k # "-" /\ disk[y].d = x}}
Shut == IF drive = "part" THEN Below(1) \ {1} ELSE {}

(* What one comparison sees: the last complete list, which can be old, and the drive. *)
C == list
D == [x \in Inodes |-> IF drive = "gone" \/ x \in Shut THEN NoFile ELSE disk[x]]

Listed(i) == C[i].k # "-"
Absent == {i \in Ids : ~Listed(i)}
Gone(i) == ~Listed(i) /\ (i \in miss \/ Fault = "OneList")
Live(r) == recs[r].k # "-"
Here(r) == Live(r) /\ recs[r].s = "here"
Deleted(r) == Live(r) /\ recs[r].s = "deleted"
Free(r) == Live(r) /\ req[r].k = "-"
Of(i) == {r \in Nums : Live(r) /\ recs[r].id = i}
Id(r) == IF r = 0 THEN 0 ELSE recs[r].id
Ino(r) == IF r = 0 THEN 0 ELSE recs[r].x
At(d, n) == {x \in Inodes : D[x].k # "-" /\ D[x].d = d /\ D[x].n = n}
Unused == {x \in Inodes : disk[x].k = "-"}
Next1 == Min({r \in Nums : ~Live(r)})

ParentOf(i) == IF C[i].p = 0 THEN {0} ELSE Of(C[i].p)

RECURSIVE Above(_)
Above(i) == IF i = 0 THEN {} ELSE IF ~Listed(i) THEN {} ELSE {i} \cup Above(C[i].p)

FolderMove(r) == req[r].k = "move" /\ recs[r].k = "d"
RECURSIVE Under(_, _)
Under(p, r) == IF p = 0 THEN FALSE ELSE p = r \/ Under(recs[p].p, r)
RECURSIVE BelowMove(_)
BelowMove(p) == IF p = 0 THEN FALSE ELSE FolderMove(p) \/ BelowMove(recs[p].p)
Persistent == Scope \notin {"Blind", "Volatile", "Independent", "OccupiedBlind", "TradeBlind", "LocalBlind", "OrdersBlind"}
RECURSIVE Open(_)
Open(r) == IF r = 0 THEN TRUE
           ELSE /\ Here(r) /\ (~FolderMove(r) \/ Fault = "TwoMoves") /\ recs[r].k = "d" /\ Open(recs[r].p)
                /\ \E x \in At(Ino(recs[r].p), recs[r].n) : x = recs[r].x /\ D[x].k = "d"
Spot(p, n) == IF Open(p) THEN At(Ino(p), n) ELSE {}

(* What the drive says about a record. *)
Proven(r, x) ==
    \/ Fault = "InodeOnly"
    \/ Fault = "FolderInode" /\ recs[r].k = "d"
    \/ recs[r].k = "f" /\ D[x].b = recs[r].v
    \/ recs[r].k = "d" /\ (Fault = "NoGeneration" \/ (Persistent /\ recs[r].gen = D[x].gen))
       /\ \E q \in Nums : Here(q) /\ recs[q].k = "f" /\ recs[q].p = r /\ recs[q].x # 0
           /\ D[recs[q].x].k = "f" /\ D[recs[q].x].d = x /\ D[recs[q].x].b = recs[q].v
Match(r) == {recs[r].v} \cup (IF Listed(recs[r].id) THEN {C[recs[r].id].v} ELSE {})
RECURSIVE Find(_)
(* The place of a record is its name in its folder, also when the user moved that folder. *)
Seat(p) == IF Fault = "OldPath" THEN Open(p)
           ELSE IF p = 0 THEN TRUE ELSE Here(p) /\ recs[p].k = "d" /\ Find(p) \in {"home", "moved"}
Near(p, n) == IF Seat(p) THEN At(Ino(p), n) ELSE {}
Place(r) == Near(recs[r].p, recs[r].n)
(* An inode without a generation can reserve a folder without identifying it. *)
Owners(x, r) == {q \in Nums \ {r} : Here(q) /\ recs[q].k = "d" /\ recs[q].x = x}
KnownOther(x, r) == D[x].k = "d" /\ \E q \in Owners(x, r) :
    (Persistent /\ recs[q].gen = D[x].gen) \/ x \in Spot(recs[q].p, recs[q].n)
Other(x, r) == Fault # "TakeFolder" /\
    (KnownOther(x, r) \/ (~Persistent /\ Fault # "TakeBlind" /\ Owners(x, r) # {}))
UncertainTarget(r) == LET i == recs[r].id IN Listed(i) /\ \E p \in ParentOf(i) :
    \E y \in Spot(p, C[i].n) : Fault = "BlockTrade" \/ ~KnownOther(y, r)
Twin(r) == {x \in Place(r) :
              D[x].k = recs[r].k /\ (IF recs[r].k = "d" THEN ~Other(x, r) ELSE D[x].b \in Match(r))}
Held(x, r) == \E q \in Nums \ {r} : req[q].x = x
Away(r, x) == IF Proven(r, x) THEN "moved" ELSE IF Fault = "UnclearGone" THEN "missing" ELSE "unclear"
FindFolder(r, spot, away) ==
    IF away /\ Fault = "FolderEdited" /\ spot # {} THEN "edited"
    ELSE IF away /\ Fault # "PreferName" THEN Away(r, recs[r].x)
    ELSE IF Twin(r) # {} THEN "again"
    ELSE IF \E y \in spot : D[y].k = "d" /\ ~KnownOther(y, r) THEN "unclear"
    ELSE IF Fault # "EditGone" /\ \E y \in spot : D[y].k # "d" THEN "edited"
    ELSE IF UncertainTarget(r) THEN "unclear"
    ELSE "missing"
Find(r) ==
    LET spot == Place(r)
        x == recs[r].x
        away == x # 0 /\ x \notin spot /\ D[x].k = recs[r].k /\ D[x].d # Private
                /\ ~Held(x, r)
    IN IF FolderMove(r) THEN "unclear"
       ELSE IF (IF recs[r].p = 0 THEN FALSE ELSE Here(recs[r].p) /\ Find(recs[r].p) = "unclear") THEN "unclear"
       ELSE IF x \in spot /\ D[x].k = recs[r].k THEN
           IF Fault = "StuckReturn" /\ count = 3 /\ r = 1 THEN "unclear" ELSE "home"
       ELSE IF recs[r].k = "d" THEN FindFolder(r, spot, away)
       ELSE IF Twin(r) # {} THEN "again"
       ELSE IF spot # {} /\ Fault # "EditGone" THEN "edited"
       ELSE IF away THEN Away(r, x)
       ELSE "missing"
Clean(r) == Find(r) = "home" /\ (recs[r].k = "d" \/ D[recs[r].x].b = recs[r].v)
Movable(r) == Clean(r) \/ (Fault = "MoveEdit" /\ Find(r) = "home")
RECURSIVE Sure(_)
Sure(p) == IF p = 0 THEN TRUE
           ELSE /\ ~(Here(p) /\ Find(p) \in {"unclear", "again"}) /\ Sure(recs[p].p)
                /\ (drive = "part" => recs[p].x # 1 \/ Fault = "Excluded")

(* A start ends the open publications first. One whose folder is unclear waits. *)
Ready == /\ mem = 0 /\ (drive = "ok" \/ (drive = "gone" /\ Fault = "NoDrive"))
         /\ Fault = "WorkFirst" \/ \A r \in Nums : req[r].pub => ~Sure(req[r].p)

(* Which record takes a new ID. *)
Placed(r, i) == recs[r].n = C[i].n /\ Id(recs[r].p) = C[i].p
Heirs(r) == {i \in Ids : C[i].k = recs[r].k /\ C[i].p = Id(recs[r].p) /\ C[i].n = recs[r].n /\ Of(i) = {}}
(* Another known item has the place of a deleted file that put.io no longer lists. *)
Passed(r) == /\ Deleted(r) /\ recs[r].k = "f" /\ Gone(recs[r].id) /\ Fault # "OldRecord"
             /\ Heirs(r) = {} /\ \E i \in Ids : Listed(i) /\ Of(i) # {} /\ Placed(r, i)
New(i) == Listed(i) /\ Of(i) = {} /\ ~(Fault = "GlobalId" /\ i \in {3, 6})
Follows(r) == /\ Live(r) /\ recs[r].s # "coming" /\ ~Listed(recs[r].id)
              /\ Gone(recs[r].id) \/ Fault # "EarlyNew"
              /\ ~(recs[r].k = "d" /\ Deleted(r) /\ Fault # "FolderHeir")
Claims(i) == {r \in Nums : Follows(r) /\ i \in Heirs(r)}
First(i) == LET here == {r \in Claims(i) : Here(r)} IN IF here # {} THEN here ELSE Claims(i)
Waits(i) == Claims(i) # {}
Covered(i) == \E a \in Above(i) \cap Dirs :
    \/ \E r \in Of(a) : Deleted(r)
    \/ Fault = "ByPath" /\ \E r \in Nums : Deleted(r) /\ recs[r].k = "d"
                              /\ Id(recs[r].p) = C[a].p /\ recs[r].n = C[a].n
Taken(p, n, r) == \E q \in Nums \ {r} :
    \/ Live(q) /\ ~Deleted(q) /\ recs[q].p = p /\ recs[q].n = n
    \/ req[q].k # "-" /\ req[q].p = p /\ req[q].n = n

SafeParent(r, p) == Fault = "ParentLoop" \/ ~Under(p, r)
(* A local file belongs to one record: the one that took it last. *)
Save(r, new) ==
    /\ new.p = recs[r].p \/ SafeParent(r, new.p)
    /\ recs' = [q \in Nums |->
        IF q = r THEN new
        ELSE IF new.x # 0 /\ recs[q].x = new.x /\ Fault # "Shared"
             THEN [recs[q] EXCEPT !.x = 0] ELSE recs[q]]
Ask(r, new) == req' = [req EXCEPT ![r] = new]
World0 == UNCHANGED <<cloud, was, drive, left, mine, count, once>>
Same(S) == World0 /\ UNCHANGED <<list, miss, gone>> /\ UNCHANGED S

List == /\ mem = 0 /\ (list # cloud \/ miss # Absent) /\ miss' = Absent /\ list' = cloud
        /\ World0 /\ UNCHANGED <<gone, disk, recs, req, kept, mem>>
(* put.io answers for one ID that the last list missed. Only "does not exist" ends it. *)
Answer(i) ==
    /\ mem = 0 /\ i \in Absent \ miss /\ Of(i) # {} /\ (cloud[i].k = "-" \/ Fault = "WrongAnswer")
    /\ miss' = miss \cup {i}
    /\ World0 /\ UNCHANGED <<list, gone, disk, recs, req, kept, mem>>

Trace(S) == {<<disk[x].own, disk[x].b>> : x \in {x \in S : disk[x].own # 0}}

(* Comparisons that change only records. *)
TakeId(r) ==
    /\ Ready /\ Free(r) /\ Follows(r)
    /\ (recs[r].k = "d" /\ Here(r) /\ Fault # "FolderRace" => Find(r) # "missing")
    /\ \E i \in Heirs(r) :
        /\ \A q \in Claims(i) : Gone(recs[q].id)
        /\ Heirs(r) = {i} \/ Fault = "AnyHeir"
        /\ First(i) = {r} \/ (Fault = "AnyClaim" /\ r \in Claims(i))
        /\ Save(r, [recs[r] EXCEPT !.id = i])
        /\ was' = (IF i \in Files THEN IF was[i] = i THEN [was EXCEPT ![i] = was[recs[r].id]] ELSE was ELSE was)
        /\ disk' = [x \in Inodes |-> IF i \in Dirs /\ x = recs[r].x /\ disk[x].own = recs[r].id
                                     THEN [disk[x] EXCEPT !.own = i] ELSE disk[x]]
    /\ UNCHANGED <<cloud, list, miss, drive, left, gone, mine, count, once, req, kept, mem>>

Mark(r) ==
    /\ Ready \/ (mem = 0 /\ drive = "part")
    /\ Free(r) /\ Here(r) /\ Find(r) = "missing" /\ Sure(recs[r].p)
    /\ Save(r, [recs[r] EXCEPT !.s = "deleted"])
    (* What the user moves into an excluded folder has left Sync. *)
    /\ LET out == IF recs[r].x \in Shut THEN Below(recs[r].x) ELSE {} IN
        /\ left' = left \cup Trace(out)
        /\ disk' = [x \in Inodes |-> IF x \in out THEN [disk[x] EXCEPT !.own = 0] ELSE disk[x]]
    /\ UNCHANGED <<cloud, list, miss, was, drive, gone, mine, count, once, req, kept, mem>>

Again(r) ==
    /\ Ready /\ Free(r) /\ recs[r].s # "coming" /\ Twin(r) # {}
    /\ ~Taken(recs[r].p, recs[r].n, r) /\ ~Passed(r)
    /\ Deleted(r) \/ Find(r) = "again"
       \/ (IF recs[r].k = "f" /\ recs[r].x # 0 THEN D[recs[r].x].b # recs[r].v ELSE FALSE)
    /\ ~(Fault = "IgnoreReturn" /\ Deleted(r) /\ recs[r].k = "d" /\ recs[r].n = "b")
    /\ ~(Fault = "NewFolder" /\ recs[r].k = "d") /\ ~(Fault = "NotAgain" /\ recs[r].k = "f")
    /\ \E x \in Twin(r) :
        /\ Save(r, [recs[r] EXCEPT !.s = "here", !.x = x, !.gen = D[x].gen, !.v = D[x].b,
                                   !.yours = @ \/ D[x].b # recs[r].v])
        (* What is left of an older item is no longer this one, nor are its unknown files. *)
        /\ LET old == {y \in Inodes : y # x /\ disk[y].own = Root(recs[r].id)}
               lost == old \cup {y \in Inodes : disk[y].d \in old
                                   /\ ~\E q \in Nums : Here(q) /\ recs[q].x = y} IN
            /\ disk' = [y \in Inodes |-> IF y = x THEN [disk[y] EXCEPT !.own = Root(recs[r].id)]
                                         ELSE IF y \in lost THEN [disk[y] EXCEPT !.own = 0] ELSE disk[y]]
            /\ left' = left \cup Trace(lost) \cup
                 {<<0, y>> : y \in {y \in UNION {Below(z) : z \in old} : disk[y].k = "f"}}
    /\ UNCHANGED <<cloud, list, miss, was, drive, gone, mine, count, once, req, kept, mem>>

Follow(r) ==
    /\ Ready /\ Free(r) /\ Listed(recs[r].id) /\ ~Placed(r, recs[r].id)
    /\ \E p \in ParentOf(recs[r].id) :
        LET n == C[recs[r].id].n IN
        /\ \/ Deleted(r)
           \/ Here(r) /\ ~Taken(p, n, r) /\ recs[r].x \in Spot(p, n) /\ Proven(r, recs[r].x)
        /\ Save(r, [recs[r] EXCEPT !.p = p, !.n = n])
    /\ Same(<<disk, req, kept, mem>>)

EndFile(r) ==
    /\ Ready /\ Free(r) /\ Passed(r)
    /\ Save(r, NoRec) /\ Same(<<disk, req, kept, mem>>)

EndFolder(r) ==
    /\ Ready /\ Free(r) /\ Deleted(r) /\ recs[r].k = "d" /\ Gone(recs[r].id)
    /\ LET below == {q \in Nums : Live(q) /\ recs[q].p = r} IN
        /\ \A q \in below : Deleted(q) /\ recs[q].k = "f" /\ req[q].k = "-" /\ Gone(recs[q].id)
        /\ recs' = [q \in Nums |-> IF q = r \/ q \in below THEN NoRec ELSE recs[q]]
    /\ Same(<<disk, req, kept, mem>>)

Adopt(i) ==
    /\ Ready /\ New(i) /\ ~Waits(i) /\ ~Covered(i)
    /\ \E p \in ParentOf(i) : \E x \in Spot(p, C[i].n) :
        /\ D[x].k = C[i].k /\ (IF C[i].k = "d" THEN ~Other(x, 0) ELSE D[x].b = C[i].v)
        /\ ~Taken(p, C[i].n, 0) /\ ~Held(x, 0)
        /\ Save(Next1, [Rec(C[i].k, p, C[i].n, i, "here", x, C[i].v) EXCEPT !.gen = D[x].gen, !.yours = C[i].k = "f"])
        /\ disk' = [disk EXCEPT ![x].own = Root(i)]
    /\ Same(<<req, kept, mem>>)

(* Downloads. A private file that was never in place holds only bytes of put.io. *)
Fits(i, r, p) ==
    LET n == C[i].n IN
    /\ Listed(i) /\ ~Covered(i) /\ Open(p) /\ ~Taken(p, n, r)
    /\ IF r = 0 THEN New(i) /\ ~Waits(i) /\ Spot(p, n) = {}
       ELSE CASE recs[r].s = "coming" -> Spot(p, n) = {}
              [] recs[r].s = "deleted" -> C[i].v # recs[r].v /\ Spot(p, n) = {}
              [] OTHER -> C[i].v # recs[r].v /\ (~recs[r].yours \/ Fault = "ReplaceYours") /\ Placed(r, i) /\ Clean(r)

Get(i, r) ==
    /\ Ready /\ Of(i) = {r} \ {0} /\ (IF r = 0 THEN TRUE ELSE Free(r))
    /\ \E p \in ParentOf(i) :
        /\ Fits(i, r, p)
        /\ LET q == IF r = 0 THEN Next1 ELSE r
               old == IF r = 0 THEN 0 ELSE IF Here(r) THEN recs[r].x ELSE 0
           IN /\ Ask(q, [NoReq EXCEPT !.k = "get", !.id = i, !.p = p, !.n = C[i].n, !.v = C[i].v, !.old = old])
              /\ IF r = 0 THEN Save(q, Rec("f", p, C[i].n, i, "coming", 0, 0)) ELSE UNCHANGED recs
    /\ Same(<<disk, kept, mem>>)

Fetch(r) ==
    /\ Ready /\ req[r].k = "get" /\ req[r].x = 0 /\ cloud[req[r].id].k # "-" /\ Unused # {}
    /\ IF Fault = "EarlyGone"
       THEN /\ Save(r, [recs[r] EXCEPT !.s = "deleted", !.v = req[r].v]) /\ Ask(r, NoReq) /\ UNCHANGED disk
       ELSE /\ LET x == Min(Unused) IN
                /\ disk' = [disk EXCEPT ![x] = Entry("f", Private, "", req[r].v, Root(req[r].id))]
                /\ req' = [req EXCEPT ![r].x = x]
            /\ UNCHANGED recs
    /\ Same(<<kept, mem>>)

Current(r) == LET q == req[r] IN
    /\ q.p \in ParentOf(q.id) /\ C[q.id].n = q.n /\ C[q.id].v = q.v /\ recs[r].id = q.id
    /\ Fits(q.id, r, q.p)
Undo(r) == Ask(r, NoReq) /\ (IF recs[r].s = "coming" THEN Save(r, NoRec) ELSE UNCHANGED recs)

Drop(r) ==
    /\ Ready /\ req[r].k = "get" /\ ~req[r].pub /\ ~Current(r)
    /\ disk' = [x \in Inodes |-> IF x = req[r].x THEN NoFile ELSE disk[x]]
    /\ Undo(r) /\ Same(<<kept, mem>>)

Claim(r) ==
    /\ Ready /\ req[r].k = "get" /\ ~req[r].pub /\ req[r].x # 0 /\ Current(r)
    /\ req' = [req EXCEPT ![r].pub = TRUE]
    /\ kept' = IF req[r].old = 0 \/ Fault = "RowAfter" THEN kept ELSE [kept EXCEPT ![req[r].old] = 1]
    /\ Same(<<disk, recs, mem>>)

(* `mem` is what the running process knows: r = it set the old version aside, 10 + r = it put the
   new one in place. A crash clears it. *)
Publish(r) ==
    /\ drive = "ok" /\ req[r].k = "get" /\ req[r].pub /\ mem \in {0, r, 10 + r}
    /\ LET q == req[r]
           spot == Near(q.p, q.n)
           new == D[q.x].k # "-" /\ D[q.x].d = Private /\ (Fault = "WorkFirst" \/ D[q.x].own = Root(q.id))
           aside == IF q.old = 0 THEN FALSE ELSE D[q.old].k # "-" /\ D[q.old].d = Private
           swap == ~aside /\ q.old # 0 /\ spot = {q.old} /\ (D[q.old].b = recs[r].v \/ Fault = "AsideEdit")
           known == mem = 10 + r \/ ~Seat(q.p) \/ ~aside \/ Fault = "NoReturn"
           away == D[q.x].k = "f" /\ q.x \notin spot
                   /\ D[q.x].d # Private /\ ~Held(q.x, r)
           arrived == IF mem = 10 + r \/ Fault = "AnyFile" THEN spot # {} \/ away
                      ELSE away \/ (spot = {q.x} /\ D[q.x].b = q.v)
           still == Fault # "NewOnly" /\ q.old # 0 /\ spot = {} /\ ~away /\ D[q.old].k = "f" /\ D[q.old].d # Private
           done == [recs[r] EXCEPT !.p = q.p, !.n = q.n, !.x = q.x, !.v = q.v, !.yours = FALSE]
       IN CASE ~Sure(q.p) -> /\ mem # 0 /\ mem' = 0 /\ UNCHANGED <<disk, recs, req, kept, gone>>
            [] Sure(q.p) /\ new /\ Seat(q.p) /\ spot = {} /\ (~aside \/ mem = r) ->
                 /\ disk' = [disk EXCEPT ![q.x].d = Ino(q.p), ![q.x].n = q.n]
                 /\ mem' = 10 + r /\ UNCHANGED <<recs, req, kept, gone>>
            [] Sure(q.p) /\ new /\ swap ->
                 /\ disk' = [disk EXCEPT ![q.old].d = Private, ![q.old].n = ""]
                 /\ mem' = IF Fault = "RowAfter" THEN 20 + q.old ELSE r
                 /\ UNCHANGED <<recs, req, kept, gone>>
            [] Sure(q.p) /\ aside /\ Seat(q.p) /\ spot = {} /\ (new \/ ~known) ->
                 /\ disk' = [disk EXCEPT ![q.old].d = Ino(q.p), ![q.old].n = q.n]
                 /\ gone' = gone \ {<<Root(q.id), q.v>>}
                 /\ mem' = 0 /\ UNCHANGED <<recs, req, kept>>
            [] Sure(q.p) /\ new /\ aside /\ Seat(q.p) /\ spot # {} ->
                 /\ kept' = [kept EXCEPT ![q.x] = 1]
                 /\ Undo(r) /\ mem' = 0 /\ UNCHANGED <<disk, gone>>
            [] Sure(q.p) /\ new /\ ((~aside /\ ~swap /\ ~(Seat(q.p) /\ spot = {})) \/ (aside /\ ~Seat(q.p))) ->
                 /\ disk' = [disk EXCEPT ![q.x] = NoFile]
                 /\ Undo(r) /\ mem' = 0 /\ UNCHANGED <<kept, gone>>
            [] Sure(q.p) /\ ~new /\ (spot = {q.old} \/ still) ->
                 /\ Undo(r) /\ mem' = 0 /\ UNCHANGED <<disk, kept, gone>>
            [] Sure(q.p) /\ ~new /\ spot # {q.old} /\ ~still /\ (arrived \/ (spot = {} /\ ~away)) ->
                 /\ arrived \/ known
                 /\ Save(r, [done EXCEPT !.s = IF arrived THEN "here" ELSE "deleted"])
                 /\ Ask(r, NoReq) /\ mem' = 0 /\ UNCHANGED <<disk, kept, gone>>
            [] Sure(q.p) /\ ~new /\ ~arrived /\ spot \notin {{}, {q.old}} ->
                 /\ Undo(r) /\ mem' = 0 /\ UNCHANGED <<disk, kept, gone>>
            [] OTHER -> FALSE
    /\ World0 /\ UNCHANGED <<list, miss>>

EndRow(x) ==
    /\ Ready /\ drive = "ok" /\ kept[x] # 0 /\ disk[x].d # Private /\ \A r \in Nums : req[r].old # x
    /\ kept' = [kept EXCEPT ![x] = 0]
    /\ Same(<<disk, recs, req, mem>>)

(* Folders and moves. *)
Wanted(i) == \E f \in Files : i \in Above(f) /\ \A r \in Of(f) : Deleted(r) => recs[r].v # C[f].v
Recreate(r) ==
    /\ Fault = "Recreate" /\ Ready /\ Free(r) /\ Deleted(r) /\ recs[r].k = "d"
    /\ LET i == recs[r].id IN
        /\ Listed(i) /\ ~Placed(r, i) /\ Wanted(i) /\ C[i].p = Id(recs[r].p)
        /\ Spot(recs[r].p, C[i].n) = {}
        /\ Save(r, [recs[r] EXCEPT !.s = "coming", !.n = C[i].n, !.x = 0])
        /\ Ask(r, [NoReq EXCEPT !.k = "make", !.p = recs[r].p, !.n = C[i].n])
    /\ Same(<<disk, kept, mem>>)
MakeFolder(i) ==
    /\ Ready /\ New(i) /\ i \in Dirs /\ ~Waits(i) /\ ~Covered(i) /\ Wanted(i)
    /\ \E p \in ParentOf(i) :
        /\ Open(p) /\ Spot(p, C[i].n) = {} /\ ~Taken(p, C[i].n, 0)
        /\ Save(Next1, Rec("d", p, C[i].n, i, "coming", 0, 0))
        /\ Ask(Next1, [NoReq EXCEPT !.k = "make", !.p = p, !.n = C[i].n])
    /\ Same(<<disk, kept, mem>>)
Make(r) ==
    /\ Ready /\ req[r].k = "make"
    /\ LET q == req[r]
           spot == {x \in Spot(q.p, q.n) : D[x].k = "d" /\ ~Other(x, r)} IN
       IF spot # {}
       THEN \E x \in spot : /\ Save(r, [recs[r] EXCEPT !.s = "here", !.x = x, !.gen = D[x].gen]) /\ Ask(r, NoReq)
                            /\ disk' = [disk EXCEPT ![x].own = recs[r].id]
       ELSE IF Open(q.p) /\ Spot(q.p, q.n) = {}
       THEN /\ Unused # {} /\ UNCHANGED <<recs, req>>
            /\ disk' = [disk EXCEPT ![Min(Unused)] = [Entry("d", Ino(q.p), q.n, 0, recs[r].id) EXCEPT !.gen = count + 1]]
       ELSE Undo(r) /\ UNCHANGED disk
    /\ Same(<<kept, mem>>)

(* One folder moves at a time. A second open move could record two folders inside each other. *)
Move(r) ==
    /\ Ready /\ Free(r) /\ Here(r) /\ Listed(recs[r].id) /\ ~Placed(r, recs[r].id) /\ Movable(r)
    /\ (recs[r].k = "d" /\ Fault # "TwoMoves" => \A q \in Nums : ~FolderMove(q))
    /\ \E p \in ParentOf(recs[r].id) :
        LET n == C[recs[r].id].n IN
        /\ Open(p) /\ ~Covered(recs[r].id) /\ Spot(p, n) = {} /\ ~Taken(p, n, r)
        /\ SafeParent(r, p) /\ Ino(p) \notin Below(recs[r].x)
        /\ IF Fault = "MoveFirst"
           THEN /\ disk' = [disk EXCEPT ![recs[r].x].d = Ino(p), ![recs[r].x].n = n]
                /\ mem' = 30 + r /\ UNCHANGED req
           ELSE /\ Ask(r, [NoReq EXCEPT !.k = "move", !.p = p, !.n = n,
                           !.gen = D[recs[r].x].gen, !.handle = ~Persistent /\ recs[r].k = "d"])
                /\ UNCHANGED <<disk, mem>>
    /\ Same(<<recs, kept>>)

(* An open handle or a reliable generation must identify the directory at the observed path. *)
Recovery(r) ==
    LET q == req[r]
        x == recs[r].x
        src == Place(r)
        dst == Near(q.p, q.n)
        same == D[x].k = "d" /\ D[x].gen = q.gen /\ (Persistent \/ q.handle \/ Fault = "KeepHandle")
    IN IF ~Sure(recs[r].p) \/ ~Sure(q.p) THEN "parent unclear"
       ELSE IF src = {} /\ dst = {} THEN "absent"
       ELSE IF dst = {x} /\ (src = {} \/ Fault # "NeedEmpty") /\ (same \/ Fault = "WrongTarget") THEN "record"
       ELSE IF src = {x} /\ dst = {} /\ (same \/ Fault = "WrongSource") /\ Seat(q.p)
               /\ Ino(q.p) \notin Below(x) THEN "retry"
       ELSE "rescan"
Carry(r) ==
    /\ Ready /\ drive = "ok" /\ req[r].k = "move" /\ (FolderMove(r) \/ Sure(req[r].p))
    /\ LET q == req[r]
           x == recs[r].x
           moved == IF FolderMove(r) THEN Recovery(r) = "record" ELSE Near(q.p, q.n) = {x} /\ D[x].k = recs[r].k
           can == IF FolderMove(r) THEN Recovery(r) = "retry"
                  ELSE Seat(q.p) /\ Near(q.p, q.n) = {} /\ Movable(r) /\ Ino(q.p) \notin Below(x)
       IN IF can
          THEN /\ disk' = [disk EXCEPT ![x].d = Ino(q.p), ![x].n = q.n]
               /\ UNCHANGED <<recs, req>>
          ELSE /\ IF moved THEN Save(r, [recs[r] EXCEPT !.p = q.p, !.n = q.n, !.gen = q.gen]) ELSE UNCHANGED recs
               /\ Ask(r, NoReq) /\ UNCHANGED disk
    /\ Same(<<kept, mem>>)

(* Only the faults keep work in memory that no request names. *)
Finish ==
    /\ mem > 20 /\ mem' = 0
    /\ IF mem > 30
       THEN LET r == mem - 30 IN
            /\ Save(r, [recs[r] EXCEPT !.n = C[recs[r].id].n,
                          !.p = IF C[recs[r].id].p = 0 THEN 0 ELSE Min(Of(C[recs[r].id].p) \cup {9})])
            /\ UNCHANGED kept
       ELSE /\ kept' = [kept EXCEPT ![mem - 20] = 1] /\ UNCHANGED recs
    /\ Same(<<disk, req>>)

Sync ==
    \/ \E r \in Nums : ~BelowMove(recs[r].p) /\ ~BelowMove(req[r].p)
                       /\ (TakeId(r) \/ Recreate(r) \/ Mark(r) \/ Again(r) \/ Follow(r) \/ EndFolder(r) \/ EndFile(r)
                       \/ Fetch(r) \/ Drop(r) \/ Claim(r) \/ Publish(r) \/ Make(r) \/ Move(r) \/ Carry(r))
    \/ \E i \in Ids : Answer(i) \/ Adopt(i) \/ MakeFolder(i)
    \/ \E i \in Files : \E r \in Nums \cup {0} : Get(i, r)
    \/ \E x \in Inodes : EndRow(x)
    \/ Finish \/ List

(* The outside world. *)
Tick == count < Events /\ count' = count + 1
Quiet(S) == UNCHANGED <<recs, req, kept, gone>> /\ UNCHANGED S
Once(what) == what \notin once /\ once' = once \cup {what}
IsDir(p) == IF p = 0 THEN TRUE ELSE cloud[p].k = "d"
Put(i, p, n, h) ==
    /\ Tick /\ cloud[i].k # "-" /\ <<p, n>> # <<cloud[i].p, cloud[i].n>>
    /\ IsDir(p) /\ i \notin Over(p)
    /\ cloud' = [cloud EXCEPT ![i].p = p, ![i].n = n]
    /\ IF h THEN /\ i \in Dirs \/ (Scope = "All" /\ p # cloud[i].p)
                 /\ Once("short") /\ miss' = Absent
                 /\ list' = [j \in Ids |-> IF i \in Over(j) THEN NoItem ELSE cloud[j]]
       ELSE UNCHANGED <<list, miss, once>>
    /\ was' = IF i \in Files /\ Of(i) = {} THEN [was EXCEPT ![i] = i] ELSE was
    /\ Quiet(<<disk, drive, mem, left, mine>>)
Overwrite(i, v) ==
    /\ Tick /\ i \in {1, 2} /\ cloud[i].k = "f" /\ cloud[3].k = "-" /\ Of(3) = {} /\ Once("new")
    /\ cloud' = [cloud EXCEPT ![i] = NoItem, ![3] = [cloud[i] EXCEPT !.v = v]] 
    /\ was' = [was EXCEPT ![3] =
                  IF \A r \in Of(i) : recs[r].n = cloud[i].n /\ Id(recs[r].p) = cloud[i].p THEN was[i] ELSE 3]
    /\ Quiet(<<list, miss, disk, drive, mem, left, mine>>)
Discard(i) ==
    /\ Tick /\ cloud[i].k # "-"
    /\ cloud' = [j \in Ids |-> IF i \in Over(j) THEN NoItem ELSE cloud[j]]
    /\ Quiet(<<list, miss, was, disk, drive, mem, left, mine, once>>)
Upload(i, p, n) ==
    /\ Tick /\ cloud[i].k = "-" /\ Of(i) = {} /\ IsDir(p)
    /\ Once(IF i \in Files THEN "new" ELSE "folder")
    /\ cloud' = [cloud EXCEPT ![i] = IF i \in Files THEN Item("f", p, n, 1) ELSE Item("d", p, n, 0)]
    /\ Quiet(<<list, miss, was, disk, drive, mem, left, mine>>)

Fresh == {b \in 3..4 : \A x \in Inodes : disk[x].b # b}
Visible(x) == disk[x].k # "-" /\ disk[x].d # Private
Room(d, n) == /\ IF d = 0 THEN TRUE ELSE Visible(d) /\ disk[d].k = "d"
              /\ \A x \in Inodes : ~(Visible(x) /\ disk[x].d = d /\ disk[x].n = n)
FolderOf(p) == IF p = 0 THEN {0} ELSE {x \in Inodes : Visible(x) /\ disk[x].own = Root(recs[p].id)}
Named(x) == \E r \in Nums : Here(r) /\ disk[x].own = Root(recs[r].id) /\ disk[x].n = recs[r].n /\ disk[x].d \in FolderOf(recs[r].p)
World1 == UNCHANGED <<cloud, list, miss, was, drive, recs, req, kept, mem>>
Remove(x) ==
    /\ Tick /\ drive # "gone" /\ Visible(x)
    /\ disk' = [y \in Inodes |-> IF y \in Below(x) THEN NoFile ELSE disk[y]]
    /\ left' = left \cup Trace(Below(x)) /\ gone' = gone \cup Trace(Below(x))
    /\ mine' = mine \ {disk[y].b : y \in Below(x)}
    /\ World1 /\ UNCHANGED once
(* A file that loses both its place and its inode cannot be recognised. `<<0, y>>`: the user moved y. *)
Rename(x, d, n) ==
    /\ Tick /\ drive # "gone" /\ Visible(x) /\ Room(d, n) /\ d \notin Below(x)
    /\ LET known == \E r \in Nums : (Here(r) /\ recs[r].x = x /\ disk[x].own = Root(recs[r].id)) \/ req[r].x = x IN
        /\ disk' = [disk EXCEPT ![x].d = d, ![x].n = n, ![x].own = IF known THEN @ ELSE 0]
        /\ left' = left \cup {<<0, y>> : y \in Below(x)} \cup (IF known THEN {} ELSE Trace({x}))
    /\ World1 /\ UNCHANGED <<gone, mine, once>>
Create(k, d, n, b) ==
    /\ Tick /\ drive # "gone" /\ Room(d, n) /\ Unused # {}
    /\ disk' = [disk EXCEPT ![Min(Unused)] = [Entry(k, d, n, b, 0) EXCEPT !.gen = IF k = "d" THEN count + 2 ELSE 0]]
    /\ mine' = mine \cup ({b} \cap 3..4)
    /\ World1 /\ UNCHANGED <<left, gone, once>>
(* An editor writes a new file and renames it over the old one. *)
Replace(x) ==
    /\ Tick /\ drive # "gone" /\ Visible(x) /\ disk[x].k = "f" /\ Unused # {} /\ Fresh # {}
    /\ disk' = [disk EXCEPT ![x] = NoFile, ![Min(Unused)] =
                 [disk[x] EXCEPT !.b = Min(Fresh), !.own = IF Named(x) THEN @ ELSE 0]]
    /\ left' = IF Named(x) THEN left ELSE left \cup Trace({x})
    /\ mine' = (mine \ {disk[x].b}) \cup {Min(Fresh)}
    /\ World1 /\ UNCHANGED <<gone, once>>
(* An open program can save into a file that is in private storage by now. *)
SaveFile(x) ==
    /\ Tick /\ drive # "gone" /\ disk[x].k = "f" /\ Fresh # {}
    /\ \A r \in Nums : req[r].x = x => disk[x].d # Private
    /\ disk' = [disk EXCEPT ![x].b = Min(Fresh)]
    /\ mine' = (mine \ {disk[x].b}) \cup {Min(Fresh)}
    /\ World1 /\ UNCHANGED <<left, gone, once>>

(* The private file of an update is lost, for example with the last writes before a power cut. *)
Wipe(r) == /\ Tick /\ Once("wipe") /\ req[r].pub /\ req[r].old # 0 /\ disk[req[r].x].d = Private
           /\ disk' = [disk EXCEPT ![req[r].x] = NoFile]
           /\ UNCHANGED <<cloud, list, miss, was, drive, recs, req, kept, mem, left, gone, mine>>
Unplug(how) == Tick /\ Once("drive") /\ drive' = how
               /\ Quiet(<<cloud, list, miss, was, disk, mem, left, mine>>)
Plug == drive # "ok" /\ drive' = "ok"
        /\ Quiet(<<cloud, list, miss, was, disk, mem, left, mine, count, once>>)
Crash == /\ mem # 0 \/ \E r \in Nums : req[r].handle
         /\ mem' = 0 /\ req' = [r \in Nums |-> [req[r] EXCEPT !.handle = FALSE]]
         /\ UNCHANGED <<cloud, list, miss, was, disk, drive, left, mine, count, once, recs, kept, gone>>
(* A new database does not know where an ID came from. *)
Lose == /\ Tick /\ Once("lose") /\ gone' = {} /\ mem' = 0
        /\ recs' = [r \in Nums |-> NoRec] /\ req' = [r \in Nums |-> NoReq]
        /\ kept' = [x \in Inodes |-> IF disk[x].d = Private THEN 1 ELSE 0]
        /\ disk' = [x \in Inodes |-> [disk[x] EXCEPT !.own = 0]]
        /\ was' = [i \in Files |-> i]
        /\ UNCHANGED <<cloud, list, miss, drive, left, mine>>

Moves ==
    \/ \E i \in Ids, p \in Dirs \cup {0}, n \in Names, h \in BOOLEAN : Put(i, p, n, h)
    \/ Crash
World ==
    \/ \E i \in {3, 6}, p \in Dirs \cup {0}, n \in Names : Upload(i, p, n)
    \/ \E i \in Files, v \in 1..2 : Overwrite(i, v)
    \/ \E i \in Ids : Discard(i)
    \/ \E x \in Inodes : Remove(x) \/ SaveFile(x) \/ Replace(x)
    \/ \E x \in Inodes, d \in Inodes \cup {0}, n \in Names : Rename(x, d, n)
    \/ \E d \in Inodes \cup {0}, n \in Names :
          Create("d", d, n, 0) \/ Create("f", d, n, 1) \/ (Fresh # {} /\ Create("f", d, n, Min(Fresh)))
    \/ \E r \in Nums : Wipe(r)
    \/ Unplug("gone") \/ Unplug("part") \/ Plug \/ Lose

(* The starts: folder a with file a, and file b in folder a or b; folder a deleted here; two
   records of one place, one deleted and gone from put.io; a deleted file with its new ID and
   another new file at its place; a new folder at the place of a deleted one. *)
Identity == Scope \in {"Identity", "Blind"}
Pending == Scope \in {"Pending", "Volatile"}
Occupied == Scope \in {"Occupied", "OccupiedBlind"}
Trade == Scope \in {"Trade", "TradeBlind"}
Local == Scope \in {"Local", "LocalBlind"}
Orders == Scope \in {"Orders", "OrdersBlind"}
Focused == Identity \/ Pending \/ Occupied \/ Trade \/ Local \/ Orders \/ Scope \in {"Independent", "Return"}
Starts == IF Focused THEN {"two"} ELSE IF Scope = "Nested" THEN {"nested"} ELSE {"one", "two", "deleted", "claims", "heirs", "reborn"}
File(p, n) == Item("f", p, n, 1)
CloudAt(s) == [i \in Ids |->
    CASE i = 1 /\ s \in {"one", "two", "deleted"} -> File(4, "a")
      [] i = 2 /\ s # "reborn" -> CASE s = "two" -> File(5, "b") [] s \in {"claims", "heirs"} -> File(4, "a")
                                    [] OTHER -> File(4, "b")
      [] i = 3 /\ s = "heirs" -> File(4, "a")
      [] i = 3 /\ s = "reborn" -> File(6, "b")
      [] i = 4 /\ s # "reborn" -> Item("d", 0, "a", 0)
      [] i = 5 /\ s = "two" -> Item("d", 0, "b", 0)
      [] i = 6 /\ s = "reborn" -> Item("d", 0, "a", 0)
      [] OTHER -> NoItem]
DiskAt(s) == [x \in Inodes |->
    CASE s \in {"deleted", "reborn"} -> NoFile
      [] x = 1 -> Entry("d", 0, "a", 0, 4)
      [] x = 2 /\ s = "two" -> Entry("d", 0, "b", 0, 5)
      [] x = 3 /\ s \in {"one", "two"} -> Entry("f", 1, "a", 1, 1)
      [] x = 4 /\ s # "heirs" -> Entry("f", IF s = "two" THEN 2 ELSE 1, IF s = "claims" THEN "a" ELSE "b", 1, 2)
      [] OTHER -> NoFile]
RecsAt(s) == LET is == IF s \in {"deleted", "reborn"} THEN "deleted" ELSE "here" IN [r \in Nums |->
    CASE r = 1 -> Rec("d", 0, "a", 4, is, 1, 0)
      [] r = 2 /\ s = "two" -> Rec("d", 0, "b", 5, is, 2, 0)
      [] r = 3 -> Rec("f", 1, "a", 1, IF s \in {"claims", "heirs"} THEN "deleted" ELSE is, 3, 1)
      [] r = 4 /\ s # "heirs" -> Rec("f", IF s = "two" THEN 2 ELSE 1, IF s = "claims" THEN "a" ELSE "b", 2, is, 4, 1)
      [] OTHER -> NoRec]
LeftAt(s) == CASE s \in {"deleted", "reborn"} -> {<<4, 0>>, <<1, 1>>, <<2, 1>>}
               [] s \in {"claims", "heirs"} -> {<<1, 1>>} [] OTHER -> {}
Init ==
    /\ \E s \in Starts : /\ IF s = "nested"
                            THEN /\ cloud = [CloudAt("two") EXCEPT ![5].p = 4]
                                 /\ disk = [DiskAt("two") EXCEPT ![2].d = 1]
                                 /\ recs = [RecsAt("two") EXCEPT ![2].p = 1]
                            ELSE cloud = CloudAt(s) /\ disk = DiskAt(s) /\ recs = RecsAt(s)
                         /\ left = LeftAt(s) /\ gone = LeftAt(s)
                         /\ was = [i \in Files |-> IF i = 3 /\ s = "heirs" THEN 1 ELSE i]
                         /\ once = (CASE s = "heirs" -> {"new"} [] s = "reborn" -> {"new", "folder"} [] OTHER -> {})
    /\ list = cloud /\ miss = {i \in Ids : cloud[i].k = "-"} /\ drive = "ok" /\ mem = 0
    /\ req = [r \in Nums |-> NoReq] /\ kept = [x \in Inodes |-> 0]
    /\ mine = {} /\ count = 0
(* The scan sees either a real move or both reused inodes. *)
Scan == CASE count = 0 -> Rename(1, 2, "a") \/ Remove(1)
          [] disk[1].k = "-" -> Create("d", 2, "a", 0)
          [] count = 2 -> \E n \in Names : Create("f", 1, n, 1)
          [] OTHER -> Sync
(* Move a into b. Substitute at either end before recovery, or let the move finish. *)
Replay == CASE count = 0 -> Put(4, 5, "a", FALSE)
            [] list # cloud -> List
            [] OTHER -> Sync \/ Crash
                \/ (FolderMove(1) /\ count = 1 /\ (Remove(1) \/ Remove(3) \/ Rename(1, 2, "elsewhere")))
                \/ (FolderMove(1) /\ count = 2 /\ disk[1].k = "-" /\ \E d \in {0, 2} : Create("d", d, "a", 0))
(* A live rename, a crash before saving it, another folder's move, then a user return. *)
Independent == CASE count = 0 -> Put(4, 0, "c", FALSE)
                 [] list # cloud -> List
                 [] count = 1 /\ disk[1].n = "a" -> Move(1) \/ Carry(1)
                 [] count = 1 /\ req[1].handle -> Crash
                 [] count = 1 /\ Free(1) -> Put(5, 0, "d", FALSE)
                 [] count = 2 /\ recs[2].n = "d" -> Rename(1, 0, "a")
                 [] OTHER -> Sync
Return == CASE count = 0 -> Remove(1)
            [] count = 1 -> Remove(2)
            [] count = 2 /\ Here(2) -> Mark(2)
            [] count = 2 -> Create("d", 0, "b", 0)
            [] OTHER -> Sync
(* A new a appears after the rename and before the record. *)
Refill == CASE count = 0 -> Put(4, 0, "c", FALSE)
            [] list # cloud -> List
            [] count = 1 /\ disk[1].n = "a" -> Move(1) \/ Carry(1)
            [] count = 1 /\ req[1].handle -> Crash
            [] count = 1 -> Create("d", 0, "a", 0)
            [] count = 2 /\ Free(1) -> Put(5, 0, "d", FALSE)
            [] OTHER -> Sync
Swap == CASE count = 0 -> Remove(1)
          [] count = 1 -> Put(4, 0, "b", FALSE)
          [] count = 2 -> Put(5, 0, "a", FALSE)
          [] OTHER -> Sync
Substitute == CASE count = 0 -> Remove(1)
                [] count = 1 -> Rename(2, 0, "a")
                [] OTHER -> Sync
FolderEvents ==
    \/ Sync \/ Crash
    \/ \E n \in {"a", "b", "c"} :
        \/ Create("d", 0, n, 0)
        \/ \E x \in {1, 2} : Remove(x) \/ Rename(x, 0, n) \/ Put(x + 3, 0, n, FALSE)
Next == (Identity /\ Scan) \/ (Pending /\ Replay)
        \/ (Scope = "Independent" /\ Independent) \/ (Scope = "Return" /\ Return)
        \/ (Occupied /\ Refill) \/ (Trade /\ Swap) \/ (Local /\ Substitute) \/ (Orders /\ FolderEvents)
        \/ (~Focused /\ (Sync \/ Moves)) \/ (Scope = "All" /\ World)
        \/ (Scope = "Nested" /\ \E x \in Inodes : Remove(x))
Spec == Init /\ [][Next]_vars

(* The rules. *)
Settled == drive = "ok" /\ mem = 0 /\ list = cloud /\ miss = Absent /\ ~ENABLED Sync

Kept ==
    /\ \A b \in mine : \E x \in Inodes : disk[x].b = b
    /\ mem < 20 => \A x \in Inodes : disk[x].d = Private => kept[x] # 0 \/ \E r \in Nums : req[r].x = x
RECURSIVE Rises(_, _)
Rises(r, n) == IF r = 0 THEN TRUE ELSE n > 0 /\ Rises(recs[r].p, n - 1)
NoLoop == \A r \in Nums : Live(r) => Rises(r, 6)
Serial == Cardinality({r \in Nums : FolderMove(r)}) <= 1
(* When a/b becomes b/a and the user removes a, both marks follow their IDs. *)
ParentReady == Scope = "Nested" /\ Settled /\ cloud[4].p = 5 /\ cloud[5].p = 0
    /\ disk[1].k = "-" /\ disk[2].k = "-" =>
    /\ Deleted(1) /\ Deleted(2) /\ recs[1].p = 2 /\ recs[2].p = 0
    /\ \A r \in Nums : req[r].k = "-"
Stay == [][\A r \in Nums : Deleted(r) /\ recs[r].k = "d" => recs'[r].s # "coming"]_vars
Returned == Settled => \A r \in Nums : Deleted(r) /\ recs[r].k = "d" /\ Listed(recs[r].id)
    /\ Placed(r, recs[r].id) /\ ~Taken(recs[r].p, recs[r].n, r) => Twin(r) = {}
(* Moving a folder does not change its children's immediate parent on disk. *)
Protected == [][count' = count => \A r \in Nums : Here(r) /\ recs[r].k = "f" =>
    \A x \in Place(r) : x = recs[r].x /\ disk[x].k = "f" =>
        /\ disk[x].b # recs[r].v => disk'[x] = disk[x]
        /\ recs[r].yours => disk'[x].d # Private]_vars
OneRecord == \A r, q \in Nums : r # q /\ Live(r) /\ Live(q) =>
    /\ recs[r].id # recs[q].id
    /\ ~(~Deleted(r) /\ ~Deleted(q) /\ recs[r].p = recs[q].p /\ recs[r].n = recs[q].n)
Agrees == Settled => \A r \in Nums :
    /\ (req[r].k = "-" \/ ~Sure(req[r].p))
    /\ (Here(r) /\ Free(r) => Find(r) \in {"home", "moved", "edited", "unclear"} \/ ~Sure(recs[r].p))
NoStranger == \A r \in Nums : drive = "ok" /\ Free(r) /\ Here(r) /\ Find(r) = "moved" =>
    LET file == disk[recs[r].x] IN
    /\ file.own = Root(recs[r].id) \/ (file.own = 0 /\ (recs[r].k = "f" \/ "lose" \in once))
    /\ recs[r].k = "f" => file.b = recs[r].v
IdentityCheck == Identity /\ (count = 3 \/ (count = 1 /\ disk[1].k = "d")) =>
    /\ Here(1) /\ Here(3) /\ recs[1].p = 0 /\ recs[3].p = 1
    /\ IF count = 1 /\ Scope = "Identity" THEN Find(1) = "moved" /\ Find(3) = "home"
       ELSE Find(1) = "unclear" /\ ~Sure(1) /\ Place(3) = {} /\ disk[3].own = IF count = 3 THEN 0 ELSE 1
MoveEvidence == [][(Pending \/ Scope = "Independent") /\ FolderMove(1) /\ count' = count /\
    ((disk[1].k = "d" /\ disk[1].gen # req[1].gen) \/ (~Persistent /\ ~req[1].handle)) =>
    /\ req'[1] \in {NoReq, req[1], [req[1] EXCEPT !.handle = FALSE]}
    /\ disk' = disk /\ recs' = recs]_vars
MoveEnds == Pending /\ Settled /\ count > 0 =>
    /\ Free(1)
    /\ IF disk[1].k = "-" THEN Deleted(1)
       ELSE IF disk[1].n = "elsewhere" THEN recs[1].p = 0
       ELSE IF recs[1].p = 2 THEN disk[1].d = 2
       ELSE Find(1) = "unclear" /\ ~Sure(1)
KeepChildren == [][(Pending \/ Scope = "Independent") /\ Find(1) = "unclear" => recs'[3] = recs[3]]_vars
LocalWait == Scope = "Independent" /\ count = 2 =>
    /\ Free(1) /\ recs[1].n = "a" /\ Find(1) = "unclear" /\ Here(3)
    /\ Settled => recs[2].n = "d" /\ disk[2].n = "d"
ReturnHere == Scope = "Return" /\ count = 3 /\ Settled => Here(2) /\ recs[2].x = 1
BackHome == Scope = "Independent" /\ count = 3 /\ Settled =>
    /\ Free(1) /\ Here(1) /\ Find(1) = "home" /\ recs[1].n = "c" /\ disk[1].n = "c"
    /\ Here(3) /\ Find(3) = "home" /\ recs[3].p = 1 /\ recs[3].x = 3
Recorded == [][Occupied /\ Persistent /\ count = 2 /\ FolderMove(1) /\ ~FolderMove(1)' =>
    /\ recs'[1] = [recs[1] EXCEPT !.n = "c"] /\ recs'[3] = recs[3] /\ disk' = disk]_vars
Refilled == Occupied /\ count >= 2 =>
    /\ Here(1) /\ recs[1].x = 1 /\ Here(3) /\ recs[3].p = 1 /\ recs[3].x = 3
    /\ disk[1].n = "c" /\ disk[3].d = 1 /\ disk[5].n = "a"
    /\ ~Persistent => recs[1].n = "a" /\ Find(1) = "unclear" /\ ~Sure(1)
    /\ count = 3 /\ Settled => Free(1) /\ recs[2].n = "d" /\ disk[2].n = "d"
                  /\ (Persistent => recs[1].n = "c" /\ Find(3) = "home")
Traded == Trade /\ count = 3 /\ Settled =>
    /\ Deleted(1) /\ Deleted(3) /\ recs[1].n = "b"
    /\ Free(2) /\ Here(2) /\ recs[2].n = "a" /\ recs[2].x = 2 /\ disk[2].n = "a"
    /\ Here(4) /\ Find(4) = "home"
LocalOwner == Local /\ count = 2 =>
    /\ Here(2) /\ recs[2].x = 2 /\ Here(4) /\ recs[4].x = 4
    /\ IF Persistent THEN Find(2) = "moved" /\ (Settled => Deleted(1))
       ELSE Here(1) /\ Here(3) /\ Find(1) = "unclear" /\ Find(2) = "unclear"
(* In these histories the user can move or remove a whole folder, never just its child. *)
Originals == Orders => \A r \in {1, 2} : disk[r].k = "d" /\ disk[r].gen = 1 =>
    /\ Here(r) /\ recs[r].x = r /\ Here(r + 2) /\ recs[r + 2].x = r + 2
    /\ recs[r + 2].p = r /\ disk[r + 2].d = r
OnlyUserMoves == Settled => \A r \in Nums : Here(r) /\ Free(r) /\ Find(r) = "moved" =>
    <<0, recs[r].x>> \in left \/ disk[recs[r].x].own = 0
Remembered == \A r \in Nums : req[r].k = "get" /\ ~req[r].pub => <<Root(req[r].id), req[r].v>> \notin gone

(* A record becomes `deleted` only when nothing of it is left on the drive. *)
Nothing(r, new) == \A x \in Inodes \ Shut : Visible(x) =>
    /\ ~(x \in {recs[r].x, new.x} /\ disk[x].own = Root(new.id) /\ disk[x].k = new.k)
    /\ (disk[x].n = new.n /\ disk[x].d \in FolderOf(new.p) =>
         new.k = "d" /\ disk[x].k = "d" /\ disk[x].own \notin {0, new.id})
(* Its old version is in private storage, and a newer one still has to come. *)
Aside(r) == IF recs[r].x = 0 THEN FALSE ELSE disk[recs[r].x].d = Private /\ kept[recs[r].x] # 0
MarkRight == [][\A r \in Nums : recs'[r].s = "deleted" /\ recs[r].s # "deleted" =>
    /\ drive # "gone" /\ Nothing(r, recs'[r])
    /\ \/ \E e \in left : e[1] = Root(recs'[r].id)
       \/ IF recs'[r].p = 0 THEN FALSE ELSE Deleted(recs'[r].p) \/ Find(recs'[r].p) = "missing"
       \/ IF recs[r].x = 0 THEN recs[r].s = "here" ELSE disk[recs[r].x].own \notin {0, Root(recs[r].id)}
       \/ recs[r].x \in Shut
       \/ Aside(r) /\ recs'[r].v = recs[r].v
    /\ drive = "part" => IF recs[r].p = 0 THEN TRUE ELSE recs[recs[r].p].x # 1]_vars

(* A record gets a new version only when that file is there, or was put there by this process. *)
Arrived == [][\A r \in Nums : recs'[r].s = "here" /\ recs'[r].v # recs[r].v =>
    \/ mem = 10 + r
    \/ \E x \in Inodes : /\ Visible(x)
                         /\ disk[x].b = recs'[r].v
                            \/ (x = recs'[r].x /\ x \notin Near(recs'[r].p, recs'[r].n))]_vars

RECURSIVE Folder(_)
Folder(i) == IF i = 0 THEN {0} ELSE {x \in UNION {At(d, C[i].n) : d \in Folder(C[i].p)} : D[x].k = "d"}
Present(i) == \E d \in Folder(C[i].p) : \E x \in At(d, C[i].n) : D[x].k = "f" /\ D[x].b = C[i].v
Removed(i) == \E r \in Of(i) : Deleted(r) /\ recs[r].v = C[i].v /\ (i \in Dirs => \E e \in left : e[1] = i)
Tied(i) == \E r \in Claims(i) : Heirs(r) # {i} \/ Cardinality(First(i)) > 1
Stays(r) == Here(r) /\ (Find(r) \in {"moved", "unclear"} \/ ~Sure(recs[r].p)
    \/ (Find(r) = "edited" /\ ~(recs[r].k = "d" /\ \E x \in Place(r) : D[x].k = "d" /\ ~Other(x, r)))
    \/ (recs[r].k = "f" /\ (recs[r].yours \/ disk[recs[r].x].b # recs[r].v)))
(* A file at the place of its new version, whose own ID is gone, should have taken that ID. *)
Blocks(q, a) == Here(q) => Listed(recs[q].id) \/ (\E r \in Of(a) : Here(r))
                           \/ recs[q].k # C[a].k \/ ~Placed(q, a)
Reason(i) == \E a \in Above(i) :
    \/ Tied(a)
    \/ \E r \in Of(a) : \E p \in ParentOf(a) : Under(p, r)
    \/ \E r \in Of(a) : Stays(r)
    \/ \E p \in ParentOf(a) :
          LET mine0 == IF Of(a) = {} THEN 0 ELSE Min(Of(a)) IN
          \/ \E x \in Spot(p, C[a].n) :
                /\ \A r \in Of(a) : Here(r) => recs[r].x # x
                /\ \A q \in Nums : Here(q) /\ recs[q].x = x => Blocks(q, a)
                /\ ~(a \in Dirs /\ D[x].k = "d" /\ ~Other(x, 0) /\ \A r \in Of(a) : Deleted(r))
          \/ \E q \in Nums \ {mine0} : Here(q) /\ recs[q].p = p /\ recs[q].n = C[a].n /\ Blocks(q, a)
          \/ (\E r \in Of(a) : Here(r)) /\ (IF p = 0 THEN FALSE ELSE Ino(p) \in Below(recs[mine0].x))
Explained == Settled => \A i \in Files : Listed(i) =>
    \/ Present(i) /\ (\E r \in Of(i) : Here(r))
    \/ (\E a \in {i} \cup (Above(i) \cap Dirs) : Removed(a)) \/ Reason(i)
========================================================================
