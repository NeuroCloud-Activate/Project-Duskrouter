#!/usr/bin/env bash
set -euo pipefail
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
{
  printf '%s\n' '{'
  printf '%s\n' '  // cmt http://example.invalid/not-a-url'
  printf '%s\n' '  "providers": {'
  printf '%s\n' '    "other": { "name": "O" },'
  printf '%s\n' '  },'
  printf '%s\n' '  "model": "o/m"'
  printf '%s\n' '}'
} > "$T/c.jsonc"
cp "$T/c.jsonc" "$T/orig.jsonc"
export DUSKROUTER_API_KEY=sk-dkr-SHTEST4242
echo '--- dry run (expect masked, no write) ---'
bash /mnt/c/Users/<user>/Project-Duskrouter/scripts/connect-opencode.sh --config "$T/c.jsonc"
diff "$T/c.jsonc" "$T/orig.jsonc" && echo 'DRY_NO_WRITE_OK'
echo '--- apply ---'
bash /mnt/c/Users/<user>/Project-Duskrouter/scripts/connect-opencode.sh --config "$T/c.jsonc" --apply | tee "$T/apply.out"
grep -q 'Read-back verification OK' "$T/apply.out" && echo 'READBACK_OK_LINE'
! grep -q 'SHTEST4242' "$T/apply.out" || { echo 'KEY_LEAK_IN_OUTPUT'; exit 1; }
echo 'NO_KEY_LEAK_OK'
grep -q 'sk-dkr-SHTEST4242' "$T/c.jsonc" && echo 'APPLY_KEY_OK'
ls "$T" | grep -q 'bak-duskrouter-' && echo 'BACKUP_OK'
echo '--- second apply (expect no-op) ---'
bash /mnt/c/Users/<user>/Project-Duskrouter/scripts/connect-opencode.sh --config "$T/c.jsonc" --apply
echo '--- what-if (expect no write out) ---'
bash /mnt/c/Users/<user>/Project-Duskrouter/scripts/connect-opencode.sh --config "$T/c.jsonc" --apply --what-if || true
python3 - "$T/c.jsonc" <<'PYEOF'
import json, re, sys
t = open(sys.argv[1]).read()
# Naive strip would also eat http:// inside strings; strip comments only
# outside strings with a tiny scanner, then trailing commas.
out = []
i = 0
in_str = False
while i < len(t):
    c = t[i]
    if in_str:
        out.append(c)
        if c == '\\':
            if i + 1 < len(t):
                out.append(t[i+1]); i += 2; continue
        elif c == '"':
            in_str = False
        i += 1; continue
    if c == '"':
        in_str = True; out.append(c); i += 1; continue
    if c == '/' and i + 1 < len(t) and t[i+1] == '/':
        while i < len(t) and t[i] != '\n': i += 1
        continue
    out.append(c); i += 1
t = ''.join(out)
t = re.sub(r',(\s*[}\]])', r'\1', t)
d = json.loads(t)
assert 'duskrouter' in d['providers'], d
assert d['providers']['duskrouter']['settings']['baseURL'] == 'http://127.0.0.1:4141/v1'
assert d['providers']['duskrouter']['compatibility']['supportsPromptCacheKey'] is True
print('STRIPPED_JSON_OK')
PYEOF
echo SH_SMOKE_OK
