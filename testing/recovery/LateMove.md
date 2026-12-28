# Stop during a local rename

Run with the [verified checker](README.md) from the checkout root:

```sh
EVERYSTATE=/absolute/path/to/everystate sh testing/recovery/late-move.sh
```

The script expects 21 counterexamples: 19 checks across 17 faulty designs
and two checks of stronger promises. Each must name the expected rule and exit 12 or 13.
Then both full checks must exit 0 with empty queues. With everystate 0.4.13
each visited 2,064 distinct states at depth 17.

## What the owner must know

`Reserve` saves the attempt and both names before the owner can submit. In a
journal that means a unique attempt ID, the pair and directory identities,
both relative names and the expected file receipt. `armed` means the owner
can still prove the rename hasn't been submitted. Serialize `Submit` with
`Stop` at the handoff. Stop cancels an armed attempt, drains the transfer
and persists the stop. After submission, `Finish` can run while stopped,
while the daemon is down or after Start. A new owner must restore the claim
before scheduling work. A crash between reserve and handoff loses `armed`.

The status view shows the outstanding claim, including while stopped.
`Verify` consumes a terminal answer for this attempt and checks both names.
It can release a verified failure at the original location or record the
expected file at its destination. A pending move excludes another reservation
and downloads into either name. An edit or unexpected occupant keeps the
claim visible. No automatic reverse rename is modeled.

## Why a move can stay unresolved

- `Reserve → Submit → Crash → Restart`: the original may still be present
  while the server waits. Even finding the right file at its destination
  can mean the user moved it independently. Neither observation proves
  that the server has finished. `OldOnly` and `NewOnly` release too early.
- Let the request then fail without changing either name. Without a way to
  recover the lost answer, the daemon still sees the same paths. The
  `AlwaysRecoverable` counterexample shows why automatic retry can remain
  blocked indefinitely. The same uncertainty applies if the daemon died
  before handoff. Keep the claim until there is independent evidence.
- `WithFence` assumes a filesystem can confirm that a submitted attempt
  has finished after restart. This enables verification of a failed attempt
  with unchanged paths. It gives no deadline and says nothing about an
  attempt never submitted. The default model assumes no such facility.
- `Reserve → Submit → User → Finish`: no-replace protects an occupied
  destination. It can still move a source edited after submission. The
  `EditStaysPut` counterexample rules out promising its original location.
  Verification refuses to record that edit as the expected file.

## Bounds

One owner, two sequential attempt IDs, one source and destination, one
competing download and one healthy sibling transfer. Stop, Start, crash and
restart can repeat. Under weak fairness for the sibling, continuous uptime
with syncing enabled eventually lets it finish even if the rename never
returns. There is no fairness assumption on the server or verification.

The model treats Stop, submission, inspection with journal commit, and the
filesystem rename as separate atomic steps. It abstracts file identity and
content as labels. It omits timing, thread scheduling, directory aliases,
binding changes, chains of moves, torn writes and concurrent changes during
inspection. It checks a design; it does not replay daemon traces.
