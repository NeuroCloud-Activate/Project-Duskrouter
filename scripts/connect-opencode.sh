#!/usr/bin/env bash
# Install/update the DuskRouter provider in an OpenCode JSONC config.
#
# Bash/Python twin of scripts/connect-opencode.ps1 (plan Task 27): same
# provider block, same container rule (existing `providers` wins, else
# existing singular `provider`, else create `providers` - never both),
# JSONC-safe text splice (comments/trailing commas/http:// in strings and
# a UTF-8 BOM survive outside the block), masked key in output only.
#
# Usage:
#   DUSKROUTER_API_KEY=sk-dkr-... ./connect-opencode.sh --config ~/.config/opencode/opencode.jsonc
#   ./connect-opencode.sh --config PATH --api-key sk-dkr-... --apply
#   ./connect-opencode.sh --config PATH --apply --what-if   # preview only
#   --base-url URL writes settings.baseURL (default http://127.0.0.1:4141/v1;
#   use http://<PC-LAN-IP>:4141/v1 from another LAN device)
#
# Without --apply this is a dry run. With --apply a backup
# <config>.bak-duskrouter-<yyyyMMdd-HHmmss> (America/New_York) is written
# first; a second run with the same key is a no-op. Key precedence:
# --api-key > $DUSKROUTER_API_KEY > silent prompt. context limit override:
# --context-limit N (default 256000).
set -euo pipefail

CONFIG="${OPENCODE_CONFIG:-$HOME/.config/opencode/opencode.jsonc}"
API_KEY_ARG=""
BASE_URL="http://127.0.0.1:4141/v1"
APPLY=0
WHATIF=0
CONTEXT_LIMIT=256000

while [ "$#" -gt 0 ]; do
  case "$1" in
    --config) CONFIG="$2"; shift 2 ;;
    --api-key) API_KEY_ARG="$2"; shift 2 ;;
    --base-url) BASE_URL="$2"; shift 2 ;;
    --context-limit) CONTEXT_LIMIT="$2"; shift 2 ;;
    --apply) APPLY=1; shift ;;
    --what-if|--dry-run) WHATIF=1; shift ;;
    -h|--help) grep '^#' "$0" | sed 's/^# //; s/^#//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

if [ -n "$API_KEY_ARG" ]; then
  API_KEY="$API_KEY_ARG"
elif [ -n "${DUSKROUTER_API_KEY:-}" ]; then
  API_KEY="$DUSKROUTER_API_KEY"
else
  printf 'DuskRouter client key (sk-dkr-...): ' >&2
  read -r -s API_KEY || true
  printf '\n' >&2
fi
if [ -z "${API_KEY:-}" ]; then
  echo "no DuskRouter API key supplied (--api-key, DUSKROUTER_API_KEY, or prompt); config untouched" >&2
  exit 1
fi
export DUSKROUTER_EFFECTIVE_KEY="$API_KEY"
export DUSKROUTER_CONFIG_PATH="$CONFIG"
export DUSKROUTER_BASE_URL="$BASE_URL"
export DUSKROUTER_APPLY="$APPLY"
export DUSKROUTER_WHATIF="$WHATIF"
export DUSKROUTER_CONTEXT_LIMIT="$CONTEXT_LIMIT"
unset API_KEY

command -v python3 >/dev/null 2>&1 || { echo "python3 is required" >&2; exit 1; }

python3 - <<'PYEOF'
import os, re, sys
from datetime import datetime
try:
    from zoneinfo import ZoneInfo
    NY = ZoneInfo("America/New_York")
except Exception:
    NY = None

config = os.environ["DUSKROUTER_CONFIG_PATH"]
key = os.environ["DUSKROUTER_EFFECTIVE_KEY"]
base_url = os.environ.get("DUSKROUTER_BASE_URL", "http://127.0.0.1:4141/v1")
apply = os.environ.get("DUSKROUTER_APPLY") == "1"
whatif = os.environ.get("DUSKROUTER_WHATIF") == "1"
ctx = int(os.environ.get("DUSKROUTER_CONTEXT_LIMIT", "256000"))

def mask(k):
    if not k:
        return "sk-dkr-..."
    return "sk-dkr-..." + k[-4:] if len(k) > 4 else "sk-dkr-..."

def skip_trivia(t, i):
    n = len(t)
    while i < n:
        c = t[i]
        if c in " \t\r\n":
            i += 1; continue
        if c == "/" and i + 1 < n and t[i+1] == "/":
            while i < n and t[i] != "\n": i += 1
            continue
        if c == "/" and i + 1 < n and t[i+1] == "*":
            i += 2
            while i + 1 < n and not (t[i] == "*" and t[i+1] == "/"): i += 1
            i += 2; continue
        break
    return i

def read_str(t, i):
    out = []
    i += 1
    while i < len(t):
        c = t[i]
        if c == "\\" and i + 1 < len(t):
            n = t[i+1]
            out.append({"n":"\n","r":"\r","t":"\t","b":"\b","f":"\f"}.get(n, n))
            i += 2; continue
        if c == '"':
            return "".join(out), i + 1
        out.append(c); i += 1
    return "".join(out), i

def matching_close(t, i):
    depth = 0
    while i < len(t):
        c = t[i]
        if c == '"':
            _, i = read_str(t, i); continue
        if c == "/" and i + 1 < len(t) and t[i+1] in "/*":
            i = skip_trivia(t, i); continue
        if c in "{[":
            depth += 1
        elif c in "}]":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return -1

def entries(t, open_idx):
    res = []
    i = open_idx + 1
    depth = 0
    while i < len(t):
        c = t[i]
        if c == '"':
            start = i
            val, i = read_str(t, i)
            if depth == 0:
                j = skip_trivia(t, i)
                if j < len(t) and t[j] == ":":
                    vs = skip_trivia(t, j + 1)
                    ve = vs
                    if vs < len(t):
                        vc = t[vs]
                        if vc in "{[":
                            ve = matching_close(t, vs)
                        elif vc == '"':
                            _, ve_e = read_str(t, vs); ve = ve_e - 1
                        else:
                            k = vs
                            while k < len(t) and t[k] not in ",}]" and t[k] != "\n": k += 1
                            ve = k - 1
                            while ve >= vs and t[ve] in " \t\r": ve -= 1
                    res.append((val, start, vs, ve))
            continue
        if c == "/" and i + 1 < len(t) and t[i+1] in "/*":
            i = skip_trivia(t, i); continue
        if c in "{[":
            depth += 1; i += 1; continue
        if c in "}]":
            if depth == 0: break
            depth -= 1; i += 1; continue
        i += 1
    return res

def find(t, open_idx, name):
    if open_idx < 0: return None
    for e in entries(t, open_idx):
        if e[0] == name:
            return e
    return None

def balanced(t):
    d = 0; i = 0
    while i < len(t):
        c = t[i]
        if c == '"':
            _, i = read_str(t, i); continue
        if c == "/" and i + 1 < len(t) and t[i+1] in "/*":
            i = skip_trivia(t, i); continue
        if c in "{[": d += 1
        elif c in "}]":
            d -= 1
            if d < 0: return False
        i += 1
    return d == 0

raw = open(config, "rb").read()
has_bom = raw.startswith(b"\xef\xbb\xbf")
text = raw.decode("utf-8-sig" if has_bom else "utf-8")
nl = "\r\n" if "\r\n" in text else "\n"

root = skip_trivia(text, 0)
if root >= len(text) or text[root] != "{" or not balanced(text):
    sys.exit(f"config does not look like a JSON object; aborting without changes: {config}")

ind = "    "
block_lines = [
    '"duskrouter": {',
    ind + '"name": "DuskRouter",',
    ind + '"package": "@opencode/ai/providers/openai-compatible",',
    ind + '"settings": {',
    ind + '  "baseURL": "' + base_url + '",',
    ind + '  "apiKey": "' + key + '",',
    ind + '  "timeout": 600000',
    ind + "},",
    ind + '"compatibility": { "supportsPromptCacheKey": true },',
    ind + '"models": {',
    ind + '  "Auto": {',
    ind + '    "modelID": "Auto",',
    ind + '    "name": "DuskRouter Auto",',
    ind + '    "limit": { "context": %d, "output": 32768 },' % ctx,
    ind + '    "capabilities": {',
    ind + '      "tools": true,',
    ind + '      "input": ["text", "image", "document"],',
    ind + '      "output": ["text"],',
    ind + '      "reasoning": { "supported": false }',
    ind + "    }",
    ind + "  }",
    ind + "}",
    "}",
]
block = nl.join(block_lines)

providers_e = find(text, root, "providers")
provider_e = find(text, root, "provider")
container_name, container_e = (("providers", providers_e) if providers_e
                               else ("provider", provider_e) if provider_e else (None, None))

existing_note = None
if container_e and text[container_e[2]] == "{":
    dr = find(text, container_e[2], "duskrouter")
    if dr and text[dr[2]] == "{":
        st = find(text, dr[2], "settings")
        if st and text[st[2]] == "{":
            ak = find(text, st[2], "apiKey")
            if ak and text[ak[2]] == '"':
                existing_note = "Existing duskrouter apiKey in file: " + mask(read_str(text, ak[2])[0])
        existing_block = text[dr[1]:dr[3] + 1]
        if existing_block in ('"duskrouter": ' + block, block):
            print("DuskRouter provider already up to date; no changes made.")
            sys.exit(0)

def insert_first(container_open, entry_text, trailing_comma_if_nonempty):
    after = skip_trivia(text, container_open + 1)
    is_empty = after < len(text) and text[after] == "}"
    ins = container_open + 1
    if is_empty:
        return text[:ins] + nl + "    " + entry_text + nl + text[ins:]
    return text[:ins] + nl + "    " + entry_text + trailing_comma_if_nonempty + text[ins:]

if container_e:
    cvs = container_e[2]
    if cvs >= len(text) or text[cvs] != "{":
        sys.exit(f"top-level '{container_name}' is not an object; aborting without changes: {config}")
    dr = find(text, cvs, "duskrouter")
    if dr:
        new_text = text[:dr[1]] + block + text[dr[3] + 1:]
    else:
        new_text = insert_first(cvs, block, ",")
else:
    container_text = '"providers": {' + nl + "    " + block + nl + "  }"
    after = skip_trivia(text, root + 1)
    is_empty = after < len(text) and text[after] == "}"
    ins = root + 1
    if is_empty:
        new_text = text[:ins] + nl + "  " + container_text + nl + text[ins:]
    else:
        new_text = text[:ins] + nl + "  " + container_text + "," + text[ins:]

if not balanced(new_text):
    sys.exit("internal error: spliced config is unbalanced; aborting without writing")

print("--- DuskRouter provider block (preview; key masked) ---")
print(block.replace(key, mask(key)))
print("--- end preview ---")
if existing_note:
    print(existing_note)

if whatif or not apply:
    note = "(-WhatIf)" if whatif else "(no --apply)"
    print(f"Dry run {note}: key {mask(key)} would be written to container "
          f"'{container_name or 'providers'}' in {config}. Nothing was written.")
    sys.exit(0)

now = datetime.now(NY) if NY else datetime.now()
stamp = now.strftime("%Y%m%d-%H%M%S")
backup = f"{config}.bak-duskrouter-{stamp}"
if os.path.exists(backup):
    backup = backup + "-" + str(int(datetime.now().timestamp()))
with open(backup, "wb") as fh:
    fh.write(raw)
print(f"Backup created: {backup}")

out = new_text.encode("utf-8-sig" if has_bom else "utf-8")
with open(config, "wb") as fh:
    fh.write(out)
# Section 35 pull 3: post-write read-back of the written file with the
# same JSONC-safe scanner; verify duskrouter block (baseURL,
# supportsPromptCacheKey at provider root, Auto model, context limit).
# On mismatch/parse failure restore backup and exit non-zero.
def read_duskrouter_block(t):
    n = len(t)
    root = skip_trivia(t, 0)
    if root >= n or t[root] != "{":
        return None, "root-not-object"
    if not balanced(t):
        return None, "unbalanced"
    pe = find(t, root, "providers") or find(t, root, "provider")
    if pe is None or pe[2] >= n or t[pe[2]] != "{":
        return None, "container-missing"
    dr = find(t, pe[2], "duskrouter")
    if dr is None or dr[2] >= n or t[dr[2]] != "{":
        return None, "duskrouter-missing"
    return dr[2], None

def str_value(t, open_idx, key):
    e = find(t, open_idx, key)
    if e is None or e[2] >= len(t) or t[e[2]] != '"':
        return None
    return read_str(t, e[2])[0]

problems = []
try:
    rb_raw = open(config, "rb").read()
    rb_text = rb_raw.decode("utf-8-sig" if rb_raw.startswith(b"\xef\xbb\xbf") else "utf-8")
except Exception as ex:
    problems.append(f"read-back failed: {ex}")
    rb_text = None

if rb_text is not None:
    dr_open, err = read_duskrouter_block(rb_text)
    if err:
        problems.append(err)
    else:
        st = find(rb_text, dr_open, "settings")
        if st is None or st[2] >= len(rb_text) or rb_text[st[2]] != "{":
            problems.append("settings-missing")
        else:
            if str_value(rb_text, st[2], "baseURL") != base_url:
                problems.append("baseURL-mismatch")
            akv = str_value(rb_text, st[2], "apiKey")
            if akv is None or mask(akv) != mask(key):
                problems.append("apiKey-mismatch(masked)")
        cp = find(rb_text, dr_open, "compatibility")
        if cp is None or cp[2] >= len(rb_text) or rb_text[cp[2]] != "{":
            problems.append("compatibility-missing-at-provider-root")
        else:
            spk = find(rb_text, cp[2], "supportsPromptCacheKey")
            if spk is None or rb_text[spk[2]:spk[2] + 4] != "true":
                problems.append("supportsPromptCacheKey-not-true")
        md = find(rb_text, dr_open, "models")
        if md is None or md[2] >= len(rb_text) or rb_text[md[2]] != "{":
            problems.append("models-missing")
        else:
            au = find(rb_text, md[2], "Auto")
            if au is None or au[2] >= len(rb_text) or rb_text[au[2]] != "{":
                problems.append("Auto-model-missing")
            else:
                li = find(rb_text, au[2], "limit")
                if li is None or li[2] >= len(rb_text) or rb_text[li[2]] != "{":
                    problems.append("Auto.limit-missing")
                else:
                    ce = find(rb_text, li[2], "context")
                    if ce is None or rb_text[ce[2]:ce[3] + 1].strip() != str(ctx):
                        problems.append("limit.context-mismatch")

if problems:
    with open(backup, "rb") as fh:
        orig = fh.read()
    with open(config, "wb") as fh:
        fh.write(orig)
    sys.exit(f"Post-write read-back verification FAILED ({'; '.join(problems)}). Backup restored from {backup}; config left as it was.")

print("Read-back verification OK (duskrouter block structurally matches requested).")
print(f"DuskRouter provider written to container '{container_name or 'providers'}' in {config} (key {mask(key)}).")
PYEOF
