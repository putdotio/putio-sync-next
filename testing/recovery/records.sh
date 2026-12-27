#!/bin/sh
# usage: EVERYSTATE=ABSOLUTE_PATH records.sh [short|long]
# long: only the faults that need three events. The correct design is not checked to that length.
set -eu
mode=${1-short}
if [ "$#" -gt 1 ] || { [ "$mode" != short ] && [ "$mode" != long ]; }; then
  echo "usage: records.sh [short|long]" >&2
  exit 2
fi
cd "$(dirname "$0")"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# check MODEL FAULT EVENTS EXPECTED_EXITS [SCOPE] [CHECK]
check() {
  sed "s/\"None\"/\"$2\"/; s/Events = 2/Events = $3/; s/Scope = \"All\"/Scope = \"${5:-All}\"/" "$1.cfg" > "$scratch/$1.cfg"
  if [ -n "${6:-}" ]; then
    sed '/^INVARIANTS/,$d' "$scratch/$1.cfg" > "$scratch/fault.cfg"
    echo "$6" >> "$scratch/fault.cfg"
    mv "$scratch/fault.cfg" "$scratch/$1.cfg"
  fi
  code=0
  "$EVERYSTATE" -workers auto -config "$scratch/$1.cfg" "$1.tla" > "$scratch/log" 2>&1 || code=$?
  case " $4 " in
    *" $code "*) echo "ok $1 $2 ${5:-All}, $3 events: exit $code, $(grep '^[0-9].*distinct states' "$scratch/log")" ;;
    *) cat "$scratch/log"; echo "FAILED $1 $2 ${5:-All}, $3 events: exit $code, expected $4"; exit 1 ;;
  esac
}

if [ "$mode" = long ]; then
  check Records FolderEdited 3 13 All "PROPERTY MarkRight"
  check Records OldRecord 3 12 All "INVARIANT Explained"
  check Records NewOnly 3 13 All "PROPERTY MarkRight"
  check Records AnyFile 3 13 All "PROPERTY Arrived"
  echo "The correct design with three events of any kind is not checked here. See README.md."
  exit
fi

for scope in Occupied OccupiedBlind Trade TradeBlind Local LocalBlind Orders OrdersBlind; do
  check Records None 3 0 "$scope"
done
check Records NeedEmpty 3 13 Occupied "PROPERTY Recorded"
check Records PreferName 3 12 OccupiedBlind "INVARIANT Refilled"
check Records PreferName 3 12 OrdersBlind "INVARIANT Originals"
for scope in Trade TradeBlind; do check Records BlockTrade 3 12 "$scope" "INVARIANT Traded"; done
check Records TakeFolder 3 12 Local "INVARIANT LocalOwner"
check Records TakeBlind 3 12 LocalBlind "INVARIANT LocalOwner"
check Records StuckReturn 3 12 Independent "INVARIANT BackHome"
check TwoWay None 0 0
for fault in OldDeletion KeepSeen; do check TwoWay "$fault" 0 "12 13"; done
check Records None 2 0
check Records Recreate 2 13 All "PROPERTY Stay"
for scope in Identity Blind Pending Volatile Independent Return; do check Records None 3 0 "$scope"; done
check Records NoGeneration 3 12 Identity "INVARIANT NoStranger"
for fault in WrongSource WrongTarget; do check Records "$fault" 3 13 Pending "PROPERTY MoveEvidence"; done
check Records KeepHandle 3 13 Volatile "PROPERTY MoveEvidence"
check Records None 3 0 Moves
check Records TwoMoves 3 12 Moves
check Records None 3 0 Nested
check Records ParentLoop 3 12 Nested
for fault in FolderInode IgnoreReturn; do check Records "$fault" 2 12; done
for fault in ReplaceYours MoveEdit AsideEdit; do check Records "$fault" 2 13; done
for fault in MoveFirst ByPath InodeOnly RowAfter AnyHeir NewFolder OneList WrongAnswer FolderHeir \
  FolderRace AnyClaim GlobalId EarlyGone NoReturn EditGone UnclearGone NoDrive Excluded EarlyNew \
  Shared TakeFolder OldPath WorkFirst NotAgain; do
  check Records "$fault" 2 "12 13"
done
