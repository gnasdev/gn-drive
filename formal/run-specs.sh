#!/usr/bin/env bash
# Model-check every configuration. A *.before-*.cfg turns one fix off and TLC
# must find the counterexample; a *.after.cfg must hold. Needs Java 11+.
set -euo pipefail
cd "$(dirname "$0")"

jar=.cache/tla2tools.jar
sum=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
if [ ! -f "$jar" ]; then
  mkdir -p .cache
  curl -fsSL -o "$jar" https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
fi
echo "$sum  $jar" | shasum -a 256 -c - >/dev/null

status=0
for cfg in specs/*.cfg; do
  # *.deep.cfg: larger bounds, only with GN_DRIVE_TLC_DEEP=1.
  case "$cfg" in *.deep.cfg) [ -n "${GN_DRIVE_TLC_DEEP:-}" ] || continue ;; esac
  name=$(basename "$cfg" .cfg)
  module=${name%%.*}
  log=".cache/$name.log"
  code=0
  (cd specs && java -XX:+UseParallelGC -cp "../$jar" tlc2.TLC -nowarning -metadir "../.cache/states/$name" \
    -config "$name.cfg" "$module.tla") >"$log" 2>&1 || code=$?
  states=$(grep -E "distinct states found" "$log" | tail -1 | sed -E 's/.* ([0-9]+) distinct.*/\1/' || true)
  case "$name" in
    # 12: invariant violated. 13: temporal property violated.
    *.before*) [ "$code" -eq 12 ] || [ "$code" -eq 13 ] && ok=1 || ok=0; label="fix off, counterexample expected" ;;
    *) [ "$code" -eq 0 ] && ok=1 || ok=0; label="must hold" ;;
  esac
  if [ "$ok" -eq 1 ]; then
    echo "ok    $name ($label, $states distinct states)"
  else
    echo "FAIL  $name ($label, TLC exit $code, see formal/$log)"
    status=1
  fi
done
rm -rf .cache/states specs/*_TTrace_*
exit $status
