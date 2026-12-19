#!/usr/bin/env bash
# Ensures test sleeps are explicit and justified inline with `// sleep-ok: <class>` or
# `# sleep-ok: <class>` (poll, deadline, workload, parked, race), and that `poll` sleeps
# sit inside a bounded deadline loop.
set -euo pipefail

pattern='(waitForTimeout|thread::sleep|time::sleep|sleep_until|time\.sleep|asyncio\.sleep|setTimeout|\busleep|\bnanosleep|time\.Sleep|\bsleep)\(|Atomics\.wait\(([^,()]*,){3}|\bsleep [0-9]'
deadline='deadline|DEADLINE|expired|elapsed\(\)|timeout|TIMEOUT|attempts|tries'
marker='(//|#)[[:space:]]*sleep-ok:[[:space:]]*(poll|deadline|workload|parked|race)([^[:alnum:]_]|$)'

failed=0
while IFS= read -r hit; do
  file=${hit%%:*}
  rest=${hit#*:}
  line=${rest%%:*}
  text=${rest#*:}
  text="${text#"${text%%[![:space:]]*}"}"
  text="${text%"${text##*[![:space:]]}"}"

  [[ "$text" =~ ^(//|#|/\*|\*|--) || "$text" == *'asyncio.sleep(0)'* || "$text" =~ setTimeout\([a-z]+,\ 0\)\; || "$text" == 'test.setTimeout('* ]] && continue

  prev=""
  if (( line > 1 )); then
    prev="$(sed -n "$((line - 1))p" "$file")"
  fi

  class=""
  if [[ "$text" =~ $marker ]]; then
    class="${BASH_REMATCH[2]}"
  elif [[ "$prev" =~ $marker ]]; then
    class="${BASH_REMATCH[2]}"
  fi

  if [[ -z "$class" ]]; then
    echo "error: $file:$line sleeps without an inline \`sleep-ok: poll|deadline|workload|parked|race\` comment: $text" >&2
    failed=1
    continue
  fi

  if [[ "$class" == poll ]] && ! sed -n "$(( line > 15 ? line - 15 : 1 )),${line}p" "$file" | grep -qE "$deadline"; then
    echo "error: $file:$line polls without a deadline in the 15 lines above it: $text" >&2
    failed=1
  fi
done < <(
  existing() {
    while IFS= read -r -d '' f; do
      [[ -f "$f" ]] && printf '%s\0' "$f"
    done
  }

  git ls-files -z --cached --others --exclude-standard -- tests editors web/test web/e2e ':!:tests/fixtures/build/' \
    | existing \
    | xargs -0 grep -nHE "$pattern" || true

  git ls-files -z --cached --others --exclude-standard -- 'src/**.rs' 'crates/**.rs' 'sdk/**.rs' \
    | existing \
    | xargs -0 awk '
      FNR == 1 { whole = FILENAME ~ /(^|\/)tests(\/|\.rs$)|_tests\.rs$/; armed = 0; depth = 0 }
      /^[[:space:]]*#\[cfg\(test\)\][[:space:]]*$/ { armed = 1; next }
      armed && /^[[:space:]]*(pub(\([a-z]+\))? )?mod [a-z_0-9]+ \{/ { armed = 0; depth = 1; next }
      { armed = 0 }
      depth > 0 {
        line = $0
        depth += gsub(/\{/, "", line) - gsub(/\}/, "", line)
        print FILENAME ":" FNR ":" $0
        next
      }
      whole { print FILENAME ":" FNR ":" $0 }
    ' | grep -E "^[^:]+:[0-9]+:.*($pattern)" || true
)

exit "$failed"
