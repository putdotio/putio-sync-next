#!/bin/sh
# usage: EVERYSTATE=ABSOLUTE_PATH records.sh [short|long]
# long: only the faults that need three events. The correct design is not checked to that length.
set -eu
cd "$(dirname "$0")"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

# check MODEL FAULT EVENTS EXPECTED_EXITS [ONLY_MOVES]
check() {
  sed "s/\"None\"/\"$2\"/; s/Events = 2/Events = $3/; s/OnlyMoves = FALSE/OnlyMoves = ${5:-FALSE}/" "$1.cfg" > "$scratch/$1.cfg"
  code=0
  "$EVERYSTATE" -workers auto -config "$scratch/$1.cfg" "$1.tla" > "$scratch/log" 2>&1 || code=$?
  case " $4 " in
    *" $code "*) echo "ok $1 $2, $3 events: exit $code, $(grep '^[0-9].*distinct states' "$scratch/log")" ;;
    *) cat "$scratch/log"; echo "FAILED $1 $2, $3 events: exit $code, expected $4"; exit 1 ;;
  esac
}

if [ "${1:-short}" = long ]; then
  for fault in FolderEdited OldRecord NewOnly AnyFile; do check Records "$fault" 3 "12 13"; done
  echo "The correct design with three events of any kind is not checked here. See README.md."
  exit
fi

check TwoWay None 0 0
for fault in OldDeletion KeepSeen; do check TwoWay "$fault" 0 "12 13"; done
check Records None 2 0
check Records None 3 0 TRUE
check Records TwoMoves 3 "12 13" TRUE
for fault in MoveFirst ByPath InodeOnly RowAfter AnyHeir NewFolder OneList WrongAnswer FolderHeir \
  FolderRace AnyClaim GlobalId EarlyGone NoReturn EditGone UnclearGone NoDrive Excluded EarlyNew \
  Shared TakeFolder OldPath WorkFirst NotAgain; do
  check Records "$fault" 2 "12 13"
done
