# Project-Duskrouter — agent rules

## No private keys, API keys, or personal identity info in the public repo

This repository is public (GitHub: `NeuroCloud-Activate/Project-Duskrouter`).
The following MUST NEVER be committed:

- Private keys (`-----BEGIN ... PRIVATE KEY-----` blocks) and key material.
- API keys / tokens — GitHub (`ghp_…`, `github_pat_…`), AWS (`AKIA…`),
  Anthropic (`sk-ant-…`), Google (`AIza…`), Slack (`xox…`), and real
  DuskRouter virtual/admin keys (`sk-dkr-<16+ real-looking chars>`;
  real keys are 256-bit random hex).
- Credentials and credential files (passwords, setup tokens, `.env` values,
  `secrets.json`).
- Personal identity info: personal name or username, personal email
  (the owner's Gmail address and generic gmail/outlook/hotmail/yahoo/icloud/
  proton addresses), home-directory paths (`C:\Users\<username>`, `/home/<username>`),
  personal hostname, home LAN IP addresses, and the home public IP.
  Use neutral placeholders instead: `<user>`, `<email>`, `<host>`,
  `192.168.1.10`, `192.168.1.20`, `<public-ip>`. (The owner-specific literals
  live only in `scripts/check-no-secrets.py`, which is excluded from its own
  scan; do not copy them here.)

### Enforced check (pre-commit)

A pre-commit check MUST pass before every commit:

```powershell
python scripts/check-no-secrets.py --staged   # scans staged content
```

Enable the hook once per clone:

```powershell
git config core.hooksPath .githooks
```

Scan all tracked files manually at any time:

```powershell
python scripts/check-no-secrets.py
```

The checker lives at `scripts/check-no-secrets.py` (stdlib only, Python 3.14
pinned at `C:\Python314\python.exe`; also works with `python` / `py -3`).
It reads staged content via `git show :<path>` in `--staged` mode and on-disk
tracked content (`git ls-files`) by default. It prints `file:line` and the
matched category, and exits non-zero on any finding — the `.githooks/pre-commit`
hook blocks the commit with a clear message.

Run its detection self-checks with:

```powershell
python scripts/check-no-secrets.py --self-test
```

### Allowed dummy/test fixtures

Obvious dummy values explicitly marked test-only are allowed and keep tests
green: e.g. `sk-dkr-test-…`, `sk-dkr-bad…`, `sk-dkr-wrong`, `sk-dkr-audio`,
`sk-ant-test`, and the AWS documentation example `AKIAIOSFODNN7EXAMPLE`.
A value containing `test`, `dummy`, `example`, `SECRET`, `PARAMKEY`,
`ENVKEY`, `probe`, or `supersecret` (case-insensitive) is treated as a dummy
fixture by the `sk-dkr-` rule. Never mark a real key with these words to
sneak it past the check.

### Sanitization map (one-time, already applied to tracked files)

| Personal value | Replacement |
|---|---|
| `C:\Users\<username>` / `C:/Users/<username>` | `C:\Users\<user>` / `C:/Users/<user>` |
| standalone username | `<user>` |
| personal Gmail address | `<email>` |
| personal hostname | `<host>` |
| home LAN IP (server host) | `192.168.1.10` |
| home LAN IP (this PC) | `192.168.1.20` |
| home LAN IP (schema/test host) | `192.168.1.30` |
| home LAN phone host | `192.168.1.50` |
| home LAN generic (personal /24) | `192.168.1.x` |
| home MAC address | `<mac-1>` / `<mac-2>` |
| home public IP | `<public-ip>` |

Apply replacements byte-for-byte across code, tests, and docs together so
expected-value assertions stay consistent. Do not change live runtime config
outside the repo.

The shipping default judge endpoint (`DuskRouterSettings::default().jev_url`
in `crates/server/src/config_store.rs`, mirrored in the root `config_store.rs`,
and `DEFAULT_JEV_URL` in `crates/server/src/jev.rs`) is the neutral loopback
default `http://127.0.0.1:8013/v1/systemone`. No production default carries a
personal identifier, and `scripts/check-no-secrets.py` has no exemptions:
every pattern is enforced on every line. Do not add exemptions.
