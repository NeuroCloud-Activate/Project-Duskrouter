#!/usr/bin/env python3
"""Block private keys / API keys and personal identity info from this public repo.

Project: NeuroCloud-Activate/Project-Duskrouter (public).

Modes:
  python scripts/check-no-secrets.py            # scan all tracked files on disk
  python scripts/check-no-secrets.py --staged   # scan staged content (pre-commit)
  python scripts/check-no-secrets.py --self-test  # detection unit self-checks

Stdlib only. Exit 1 on any finding (file:line + category printed), 0 when clean.
Dummy/test fixture values explicitly marked test-only are allowed (see ALLOWLIST).
The scanner's own file is skipped: its pattern definitions contain the literals.
"""
import re
import subprocess
import sys
from pathlib import Path

# --- Categories ---------------------------------------------------------------

# Real-looking DuskRouter keys: sk-dkr-<at least 16 base64/hex-ish chars>.
# Real keys are 256-bit random hex (64 chars) or admin- prefixed. Short
# fixtures (sk-dkr-audio, sk-dkr-b1) and test-marked values never reach 16
# chars, and test-marked values are allowlisted below regardless.
_TOKEN_RE = re.compile(r"sk-dkr-(?:admin-)?[A-Za-z0-9_-]{16,}")

# Words that mark a value as an obvious dummy/test fixture.
_DUMMY_MARKERS = (
    "test", "dummy", "example", "secret", "paramkey", "envkey", "probe",
    "supersecret", "bad", "wrong", "audio", "view-only", "nochat",
)

_PATTERNS = [
    ("private-key", re.compile(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----")),
    ("github-token", re.compile(r"gh[pousr]_[A-Za-z0-9]{8,}")),
    ("github-pat", re.compile(r"github_pat_[A-Za-z0-9_]{8,}")),
    ("aws-access-key", re.compile(r"AKIA[0-9A-Z]{16}")),
    ("anthropic-key", re.compile(r"sk-ant-[A-Za-z0-9_-]{8,}")),
    ("google-api-key", re.compile(r"AIza[0-9A-Za-z_-]{35}")),
    ("slack-token", re.compile(r"xox[baprs]-[A-Za-z0-9-]{8,}")),
    ("duskrouter-key", _TOKEN_RE),
    # Personal identity (owner-specific literals; keep in sync with AGENTS.md).
    ("personal-email", re.compile(r"mattseegobin@gmail\.com", re.IGNORECASE)),
    ("personal-email-generic", re.compile(r"[A-Za-z0-9._%+-]+@(gmail|outlook|hotmail|yahoo|icloud|proton)\.com")),
    ("personal-username", re.compile(r"MattS")),
    ("personal-hostname", re.compile(r"Matt-Mini", re.IGNORECASE)),
    ("home-lan-ip", re.compile(r"\b192\.168\.2\.[0-9]+\b")),
    ("home-mac-prefix", re.compile(r"74:56:3c:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}")),
    ("home-public-ip", re.compile(r"\b174\.112\.244\.78\b")),
]

# Files whose content is the detector itself; scanning them would self-flag.
_SKIP_FILES = {"scripts/check-no-secrets.py", ".githooks/pre-commit"}

# No gated exemptions: the shipping default judge endpoint is the neutral
# loopback default (http://127.0.0.1:8013/v1/systemone), so no production
# default carries a personal identifier and every pattern above is
# enforced on every line, including the default-config lines.

# Path fragments that are throwaway build/test output, never source.
_SKIP_PARTS = {"target", "node_modules", "data-host", ".git", "__pycache__"}

# Explicit allowlist for obvious dummy fixtures (substring match on the
# matched value, case-insensitive). Keeps existing tests green without
# weakening real-key detection.
_ALLOW_SUBSTRINGS = (
    "akiaiosfodnn7example",  # AWS docs example key in redact.rs tests
    "test-valid-key", "test-restricted", "view-only-key", "sk-dkr-bad",
    "sk-dkr-wrong", "sk-ant-test", "sk-ant-live", "sk-dkr-test",
    "sk-dkr-audio", "sk-dkr-emb", "sk-dkr-nochat", "sk-dkr-modality",
    "sk-dkr-live", "sk-dkr-b1", "sk-dkr-payg", "sk-dkr-share",
)


def _allowed(value: str) -> bool:
    low = value.lower()
    if any(m in low for m in _DUMMY_MARKERS):
        return True
    return any(m in low for m in _ALLOW_SUBSTRINGS)


def _norm(path: str) -> str:
    return path.replace("\\", "/")


def scan_text(text: str, path: str):
    """Yield (lineno, category, snippet) findings for one file's text."""
    findings = []
    for lineno, line in enumerate(text.splitlines(), 1):
        for category, pat in _PATTERNS:
            for m in pat.finditer(line):
                value = m.group(0)
                # Generic email / dummy-marked duskrouter keys are fixtures.
                if category == "personal-email-generic" and _allowed(value):
                    continue
                if category == "duskrouter-key" and _allowed(value):
                    continue
                # Documented dummy fixtures for non-duskrouter credential shapes.
                if _allowed(value) and category in (
                    "aws-access-key", "github-token", "github-pat",
                    "anthropic-key", "google-api-key", "slack-token",
                ):
                    continue
                # Redactor-test fixtures: the sanitizer's own tests feed dummy
                # key-shaped strings (MIIabc bodies, abcdefghijkl tokens) to
                # sanitize_text(). A real key block body is high-entropy
                # base64; a single-line BEGIN header with a tiny literal body
                # on the same line is a test fixture, not a committed key.
                # Allow only when the same line carries the fixture marks:
                # sanitize_text( input with \n escapes or a stub body.
                if (
                    "sanitize_text(" in line
                    and ("\\n" in line or "-----BEGIN" in line and "MII" in line)
                ):
                    continue
                if "[REDACTED]" in line and (
                    "sanitize_text" in line or "redact" in line.lower()
                ):
                    continue
                if category == "personal-email-generic" and value.lower() == "mattseegobin@gmail.com":
                    continue  # already covered by personal-email category
                snippet = line.strip()
                if len(snippet) > 160:
                    snippet = snippet[:157] + "..."
                findings.append((lineno, category, snippet))
                break  # one finding per category per line is enough signal
    return findings


def _git(*args: str, cwd: str | None = None) -> tuple[str, int]:
    out = subprocess.run(
        ["git", *args], capture_output=True, text=True, encoding="utf-8",
        errors="replace", timeout=120, cwd=cwd,
    )
    return (out.stdout if out.returncode == 0 else ""), out.returncode


def repo_root() -> Path:
    # Prefer the git top-level for the current repo; fall back to this
    # script's repo root (parent of scripts/). Never scan a foreign repo.
    script_root = Path(__file__).resolve().parent.parent
    out, rc = _git("rev-parse", "--show-toplevel", cwd=str(script_root))
    if rc == 0 and out.strip():
        return Path(out.strip())
    return script_root


def _is_binary(data: bytes) -> bool:
    return b"\x00" in data[:8192]


def _should_skip(rel: str) -> bool:
    if rel in _SKIP_FILES:
        return True
    parts = set(Path(rel).parts)
    if parts & _SKIP_PARTS:
        return True
    return rel.rsplit(".", 1)[-1].lower() in {
        "png", "jpg", "jpeg", "gif", "ico", "pyc", "exe", "dll", "so", "bin", "woff", "woff2",
    }


def collect_staged(root: Path) -> list[tuple[str, str]]:
    names, _ = _git("diff", "--cached", "--name-only", "--diff-filter=ACMR", cwd=str(root))
    items = []
    for rel in names.splitlines():
        rel = rel.strip()
        if not rel or _should_skip(rel):
            continue
        content, _ = _git("show", f":{rel}", cwd=str(root))
        items.append((rel, content))
    return items


def collect_tracked(root: Path) -> list[tuple[str, str]]:
    names, _ = _git("ls-files", cwd=str(root))
    items = []
    for rel in names.splitlines():
        rel = rel.strip()
        if not rel or _should_skip(rel):
            continue
        p = root / rel
        try:
            data = p.read_bytes()
        except OSError:
            continue
        if _is_binary(data):
            continue
        items.append((rel, data.decode("utf-8", errors="replace")))
    return items


def run_scan(items: list[tuple[str, str]]) -> int:
    total = 0
    for rel, text in items:
        for lineno, category, snippet in scan_text(text, rel):
            total += 1
            print(f"{rel}:{lineno}: [{category}] {snippet}")
    if total:
        print(f"\ncheck-no-secrets: {total} finding(s) in {len(items)} file(s) scanned. "
              "Remove private keys, API keys/tokens, credentials, or personal identity info "
              "before committing (see AGENTS.md).", file=sys.stderr)
        return 1
    print(f"check-no-secrets: clean ({len(items)} file(s) scanned)")
    return 0


def self_test() -> int:
    cases = [
        # (label, text, expect_finding_category_or_None)
        ("fake private key", "-----BEGIN RSA PRIVATE KEY-----\nMIIfakebody", "private-key"),
        ("fake github token", "token = ghp_0123456789abcdef", "github-token"),
        ("fake aws key", "AKIAIOSFODNN7REALKEY12", "aws-access-key"),
        ("fake duskrouter key", "sk-dkr-" + "a1" * 32, "duskrouter-key"),
        ("fake PII email", "contact mattseegobin@gmail.com now", "personal-email"),
        ("fake PII username", r"home = C:\Users\MattS\docs", "personal-username"),
        ("fake PII hostname", "host MATT-MINI ready", "personal-hostname"),
        ("fake PII hostname mixed-case", "host Matt-Mini ready", "personal-hostname"),
        ("fake PII LAN IP", "judge at http://192.168.2.11:8013", "home-lan-ip"),
        ("fake PII LAN IP generic subnet", "judge at http://192.168.2.77:8013", "home-lan-ip"),
        ("fake PII MAC prefix", "peer 74:56:3c:49:b6:d5 ready", "home-mac-prefix"),
        ("dummy test key accepted", "sk-dkr-test-valid-key-0123456789", None),
        ("aws docs example accepted", "AKIAIOSFODNN7EXAMPLE", None),
        ("short fixture accepted", 'CLIENT_KEY = "sk-dkr-audio"', None),
        ("clean text accepted", "ordinary prose, no secrets here", None),
    ]
    failures = 0
    for label, text, expect in cases:
        got = scan_text(text, "<self-test>")
        cats = [c for _, c, _ in got]
        ok = (expect in cats) if expect else (not cats)
        print(f"{'PASS' if ok else 'FAIL'}  {label}: expected={expect or 'clean'} got={cats or 'clean'}")
        if not ok:
            failures += 1
    if failures:
        print(f"self-test: {failures} failure(s)", file=sys.stderr)
        return 1
    print(f"self-test: all {len(cases)} cases passed")
    return 0


def main(argv: list[str]) -> int:
    if "--self-test" in argv:
        return self_test()
    root = repo_root()
    if "--staged" in argv:
        return run_scan(collect_staged(root))
    return run_scan(collect_tracked(root))


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
