#!/bin/sh
# EVERYSTATE=/absolute/path/to/everystate sh testing/recovery/late-move.sh
set -eu
cd "$(dirname "$0")"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

check() {
  sed "s/\"None\"/\"$1\"/; /^INVARIANTS/,\$d" LateMove.cfg > "$scratch/control.cfg"
  echo "$2 $3" >> "$scratch/control.cfg"
  code=0
  "$EVERYSTATE" -workers 1 -config "$scratch/control.cfg" LateMove.tla > "$scratch/log" 2>&1 || code=$?
  if [ "$code" != "$4" ] || ! grep -Fq "$5" "$scratch/log"; then
    cat "$scratch/log"
    echo "FAILED $1, expected $3 (exit $4), got $code" >&2
    exit 1
  fi
  echo "$1: counterexample to $3 (exit $code)"
}

invariant() { check "$1" INVARIANT "$2" 12 "Invariant $2 is violated"; }
action() { check "$1" PROPERTY "$2" 13 "Action property $2 is violated"; }
invariant Wait CanStop
invariant Drain Drained
invariant Hide Visible
invariant Stale Current
for fault in Overlap FreeSource FreeTarget; do invariant "$fault" Exclusive; done
action LateSubmit NoNewMove
action VolatileStop Durable
for fault in Forget Reuse VolatileClaim OldOnly NewOnly Stale; do invariant "$fault" InFlight; done
action Forget Reserved
action Replace NoClobber
action SkipCheck Verified
check WideLock PROPERTY Progress 13 "Temporal property Progress was violated"

# Limits of a path-based rename, even when the owner follows the protocol.
invariant None AlwaysRecoverable
action None EditStaysPut

sed 's/"None"/"WithFence"/' LateMove.cfg > "$scratch/fence.cfg"
echo "INVARIANT AlwaysRecoverable" >> "$scratch/fence.cfg"
echo "With terminal evidence after restart"
"$EVERYSTATE" -workers 1 -config "$scratch/fence.cfg" LateMove.tla
echo "Without terminal evidence after restart"
"$EVERYSTATE" -workers 1 -config LateMove.cfg LateMove.tla
