#!/usr/bin/env python3
"""DuskRouter Docker cutover rehearsal: native wizard data -> container volume.

Non-destructive. Never binds host 4141, never touches the live native
process. Proves: fresh-container serves migrated data on a spare port,
survives restart on the same volume, and the documented JSON backup /
restore path round-trips. Fixes any cutover gaps found in compose.yaml
and docs/runbook.md (done by hand / via edit, recorded in the report).

Usage:
  python scripts/docker-cut-run.py              # full run (builds image)
  python scripts/docker-cut-run.py --skip-build # reuse duskrouter:latest
"""
import argparse, hashlib, json, os, shutil, sqlite3, subprocess, sys, time
import urllib.error, urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SRC = os.path.join(ROOT, "wizard-data-w1")
SPARE = "4241"
VOL = "dr-dockercut-data"
CONT = "duskrouter-cut"
CSVOL = "dr-dockercut-c1302a"
REPO = "duskrouter"
TAG = "cut-rehearsal"
IMAGE = f"{REPO}:{TAG}"

REHEARSE_DIR = os.path.join(ROOT, "rehearse")
os.makedirs(REHEARSE_DIR, exist_ok=True)

def run(cmd, cwd=ROOT, timeout=900, check=True):
    print("+ " + " ".join(str(c) for c in cmd), flush=True)
    p = subprocess.run([str(c) for c in cmd], cwd=cwd, capture_output=True,
                       text=True, timeout=timeout)
    if p.returncode != 0 and check:
        print(p.stdout[-4000:]); print(p.stderr[-4000:], file=sys.stderr)
        raise SystemExit(f"FAILED rc={p.returncode}: {' '.join(map(str,cmd))}")
    return p

def http(method, url, body=None, headers=None, timeout=10):
    data = None
    h = dict(headers or {})
    if body is not None:
        data = json.dumps(body).encode()
        h["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=h)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, r.read().decode("utf-8", "replace"), dict(r.headers)
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace"), dict(e.headers or {})
    except Exception as e:
        return None, f"{type(e).__name__}: {e}", {}

def wait_health(port, tries=60):
    for i in range(tries):
        code, body, _ = http("GET", f"http://127.0.0.1:{port}/healthz", timeout=3)
        if code == 200:
            return body
        time.sleep(2)
    raise SystemExit("health never came up")

def tar_volume(vol, dest):
    if os.path.exists(dest): os.remove(dest)
    run(["docker", "run", "--rm", "-v", f"{vol}:/data",
         "-v", f"{REHEARSE_DIR}:/backups", "alpine",
         "tar", "czf", f"/backups/{os.path.basename(dest)}", "-C", "/data", "."])

def db_counts(path):
    c = sqlite3.connect(f"file:{path}?mode=ro", uri=True)
    out = {}
    for (t,) in c.execute("SELECT name FROM sqlite_master WHERE type='table'"):
        try: out[t] = c.execute(f'SELECT COUNT(*) FROM "{t}"').fetchone()[0]
        except Exception as e: out[t] = f"err:{e}"
    c.close(); return out

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--skip-build", action="store_true")
    ap.add_argument("--keep", action="store_true", help="leave container running")
    args = ap.parse_args()
    t0 = time.time()
    log = []
    def note(k, v): log.append((k, v)); print(f"[ {k} ] {v}", flush=True)

    # ---- snapshot source (read-only; sqlite handles WAL replay on open) ----
    src_counts = db_counts(os.path.join(SRC, "duskrouter.sqlite"))
    src_cfg = json.load(open(os.path.join(SRC, "config.json")))
    src_sec = json.load(open(os.path.join(SRC, "secrets.json")))
    src_config_text = open(os.path.join(SRC, "config.json")).read()
    src_secrets_text = open(os.path.join(SRC, "secrets.json")).read()
    note("source.tables", json.dumps(src_counts))
    note("source.connections", sorted(src_cfg.get("duskrouter", {}).get("connections", {})))
    note("source.providerKeys", sorted((src_sec.get("providerKeys") or {}).keys()))

    # WAL-quiescence proof: size + mtime frozen for 5s => no native writer.
    wal = os.path.join(SRC, "duskrouter.sqlite-wal")
    s1 = (os.path.getsize(wal), os.path.getmtime(wal))
    time.sleep(5)
    s2 = (os.path.getsize(wal), os.path.getmtime(wal))
    note("wal.quiescent", s1 == s2)

    # ---- build (image prebuilt duskrouter:latest may be reused) ----
    if not args.skip_build:
        run(["docker", "build", "-t", IMAGE, "."])
    else:
        run(["docker", "build", "-t", IMAGE, ".", "--pull=false"], check=False) if False else None
        # tag existing latest as rehearsal image if missing
        p = run(["docker", "image", "inspect", IMAGE], check=False)
        if p.returncode != 0:
            run(["docker", "tag", "duskrouter:latest", IMAGE])
    img = run(["docker", "image", "inspect", IMAGE, "--format",
               "{{.Id}} {{.Size}}"]).stdout.strip()
    note("image", img)

    # ---- fresh volume + seed with the three data files ----
    run(["docker", "volume", "rm", VOL], check=False)
    run(["docker", "volume", "create", "--label", "org.dr.rehearsal=1", VOL])
    seed = os.path.join(REHEARSE_DIR, "seed")
    os.makedirs(seed, exist_ok=True)
    for f in ("config.json", "secrets.json", "duskrouter.sqlite"):
        shutil.copy2(os.path.join(SRC, f), os.path.join(seed, f))
    # ship WAL+SHM too so no committed row is lost if the file alone lags
    for f in ("duskrouter.sqlite-wal", "duskrouter.sqlite-shm"):
        p = os.path.join(SRC, f)
        if os.path.exists(p): shutil.copy2(p, os.path.join(seed, f))
    tar_volume(VOL, os.path.join(REHEARSE_DIR, "unused.tar.gz"))  # touch helper path
    run(["docker", "run", "--rm", "--user", "65532:65532",
         "-v", f"{VOL}:/data", "-v", f"{seed}:/seed:ro", IMAGE,
         "true"]) if False else None
    # copy seed into the volume with a throwaway alpine, owned by 65532
    run(["docker", "run", "--rm", "--user", "0",
         "-v", f"{VOL}:/data", "-v", f"{seed}:/seed:ro", "alpine",
         "sh", "-c", "cp /seed/config.json /seed/secrets.json /seed/duskrouter.sqlite /data/ 2>/dev/null; cp /seed/duskrouter.sqlite-wal /seed/duskrouter.sqlite-shm /data/ 2>/dev/null; chmod 600 /data/secrets.json /data/duskrouter.sqlite* 2>/dev/null; chown -R 65532:65532 /data; ls -la /data"])

    # ---- run container on spare port, isolated net + name ----
    run(["docker", "rm", "-f", CONT], check=False)
    run(["docker", "run", "-d", "--name", CONT,
         "--label", f"org.docker.compose.project={CSVOL}",
         "-p", f"127.0.0.1:{SPARE}:4141",
         "-e", "DUSKROUTER_LISTEN=0.0.0.0:4141",
         "-e", "DUSKROUTER_DATA_DIR=/data",
         "-e", "TZ=America/New_York", "-e", "RUST_LOG=info",
         "--add-host", "host.docker.internal:host-gateway",
         "-v", f"{VOL}:/data",
         "--read-only", "--tmpfs", "/tmp:rw,noexec,nosuid,size=64m",
         "--security-opt", "no-new-privileges:true",
         "--cap-drop", "ALL", "--memory", "256m",
         # no --health-cmd: a plain string wraps in /bin/sh (absent in
         # distroless) and reports unhealthy; the image's own CMD
         # healthcheck is correct. See runbook "Migrating...".
         "--restart", "unless-stopped", "--user", "65532:65532", IMAGE, "serve"])
    body = wait_health(SPARE)
    note("healthz", body.strip())
    hs = "starting"
    for _ in range(30):
        hs = run(["docker", "inspect", "-f", "{{.State.Health.Status}}", CONT], check=False).stdout.strip()
        if hs == "healthy": break
        time.sleep(2)
    note("container.health", hs)

    code, sbody, _ = http("GET", f"http://127.0.0.1:{SPARE}/api/setup/status")
    note("setup.status", f"{code} {sbody.strip()}")
    code, gbody, _ = http("GET", f"http://127.0.0.1:{SPARE}/gui", timeout=10)
    note("gui", f"{code} bytes={len(gbody)}")
    code, obody, _ = http("GET", f"http://127.0.0.1:{SPARE}/v1/models")
    note("models.noauth", f"{code} {obody.strip()[:160]}")

    # pull config back out of the volume (proves the data really landed)
    def pull(name):
        return run(["docker", "run", "--rm", "-v", f"{VOL}:/data", "alpine",
                    "cat", f"/data/{name}"], check=False).stdout
    pulled_cfg = pull("config.json")
    note("volume.config.matchesSource", pulled_cfg.strip() == src_config_text.strip())
    pulled_sec_raw = pull("secrets.json")
    try:
        ps = json.loads(pulled_sec_raw)
        note("volume.secrets.keys", sorted(ps.keys()))
        note("volume.masterHashPreserved",
             ps.get("masterKeyHash") == src_sec.get("masterKeyHash") and bool(ps.get("masterKeyHash")))
        note("volume.adminHashPreserved",
             ps.get("adminPasswordHash") == src_sec.get("adminPasswordHash") and bool(ps.get("adminPasswordHash")))
        note("volume.providerKeyIds", sorted((ps.get("providerKeys") or {}).keys()))
        # sqlite integrity via a copied file
        run(["docker", "run", "--rm", "-v", f"{VOL}:/data", "-v", f"{REHEARSE_DIR}:/backups",
             "alpine", "sh", "-c",
             "cp /data/duskrouter.sqlite /backups/pulled.sqlite; cp /data/duskrouter.sqlite-wal /backups/pulled.sqlite-wal 2>/dev/null; cp /data/duskrouter.sqlite-shm /backups/pulled.sqlite-shm 2>/dev/null; true"])
        pc = db_counts(os.path.join(REHEARSE_DIR, "pulled.sqlite"))
        note("volume.db.counts", json.dumps(pc))
        note("volume.db.matchesSource", pc == src_counts)
    except Exception as e:
        note("volume.secrets.parse", f"ERR {e}")

    # ---- snapshot in-container data for the restart-survival diff ----
    snap_cfg = pull("config.json"); snap_sec = pull("secrets.json")

    # ---- restart survival: rm container, recreate on SAME volume ----
    run(["docker", "rm", "-f", CONT])
    run(["docker", "run", "-d", "--name", CONT,
         "-p", f"127.0.0.1:{SPARE}:4141",
         "-e", "DUSKROUTER_LISTEN=0.0.0.0:4141", "-e", "DUSKROUTER_DATA_DIR=/data",
         "-e", "TZ=America/New_York", "-e", "RUST_LOG=info",
         "--add-host", "host.docker.internal:host-gateway",
         "-v", f"{VOL}:/data",
         "--read-only", "--tmpfs", "/tmp:rw,noexec,nosuid,size=64m",
         "--security-opt", "no-new-privileges:true", "--cap-drop", "ALL",
         "--memory", "256m", "--restart", "unless-stopped", IMAGE, "serve"])
    wait_health(SPARE)
    note("restart.config.identical", pull("config.json") == snap_cfg)
    note("restart.secrets.identical", pull("secrets.json") == snap_sec)
    code, sbody, _ = http("GET", f"http://127.0.0.1:{SPARE}/api/setup/status")
    note("restart.setup.status", f"{code} {sbody.strip()}")

    # ---- documented JSON backup path (master key REQUIRED, not in repo) ----
    # We do NOT have the plaintext master key; only its hash lives in
    # secrets.json. The restore path below is validated against a fresh
    # bootstrapped instance instead (see runbook caveat we are fixing).
    note("backup.masterKey", "plaintext not available (hash only) - tested on fresh instance")

    # ---- fresh-instance bootstrap + backup/restore round-trip ----
    FRESH = "duskrouter-cut-fresh"; FVOL = "dr-dockercut-fresh"
    run(["docker", "volume", "rm", FVOL], check=False)
    run(["docker", "volume", "create", FVOL])
    run(["docker", "rm", "-f", FRESH], check=False)
    run(["docker", "run", "-d", "--name", FRESH, "-p", f"127.0.0.1:{SPARE}:4141",
         "-e", "DUSKROUTER_LISTEN=0.0.0.0:4141", "-e", "DUSKROUTER_DATA_DIR=/data",
         "-v", f"{FVOL}:/data", "--read-only",
         "--tmpfs", "/tmp:rw,noexec,nosuid,size=64m", IMAGE, "serve"]) if False else None
    # fresh needs a different host port while migrated one is up: use 4242
    run(["docker", "rm", "-f", FRESH], check=False)
    run(["docker", "run", "-d", "--name", FRESH, "-p", "127.0.0.1:4242:4141",
         "-e", "DUSKROUTER_LISTEN=0.0.0.0:4141", "-e", "DUSKROUTER_DATA_DIR=/data",
         "-v", f"{FVOL}:/data",
         "--read-only", "--tmpfs", "/tmp:rw,noexec,nosuid,size=64m",
         "--security-opt", "no-new-privileges:true", "--cap-drop", "ALL",
         "--memory", "256m", IMAGE, "serve"])
    wait_health("4242")
    tok = run(["docker", "run", "--rm", "-v", f"{FVOL}:/data", "alpine",
               "cat", "/data/setup-token"], check=False).stdout.strip()
    note("fresh.setupToken.found", bool(tok))
    code, bbody, _ = http("POST", "http://127.0.0.1:4242/api/auth/bootstrap",
                          {"token": tok, "password": "rehearsal-password-4242"})
    note("fresh.bootstrap", f"{code} {bbody.strip()[:300]}")
    master = None
    try: master = json.loads(bbody).get("masterKey")
    except Exception: pass
    note("fresh.masterKey.received", bool(master))
    if master:
        H = {"Authorization": f"Bearer {master}"}
        code, bk, _ = http("GET", "http://127.0.0.1:4242/api/backup", headers=H)
        note("fresh.backup.noSecrets", f"{code} bytes={len(bk)}")
        bundle = json.loads(bk)
        # restore into the MIGRATED instance would overwrite its config:
        # instead restore into fresh itself (idempotent) and verify 200.
        code, rb, _ = http("POST", "http://127.0.0.1:4242/api/restore", bundle, headers=H)
        note("fresh.restore.self", f"{code} {rb.strip()[:300]}")
        # secrets-inclusive backup needs confirmPassword (GUI path) or master:
        code, bk2, _ = http("GET", "http://127.0.0.1:4242/api/backup?includeSecrets=true", headers=H)
        note("fresh.backup.withSecrets", f"{code} bytes={len(bk2)} hasSecrets={'secrets' in bk2}")
    run(["docker", "rm", "-f", FRESH], check=False)
    run(["docker", "volume", "rm", FVOL], check=False)

    # ---- documented volume-tar path (runbook) round-trip ----
    tdest = os.path.join(REHEARSE_DIR, "duskrouter-data-rehearsal.tar.gz")
    if os.path.exists(tdest): os.remove(tdest)
    run(["docker", "run", "--rm", "-v", f"{VOL}:/data", "-v", f"{REHEARSE_DIR}:/backups",
         "alpine", "tar", "czf", "/backups/duskrouter-data-rehearsal.tar.gz", "-C", "/data", "."])
    note("volume.tar.bytes", os.path.getsize(tdest))
    TVOL = "dr-dockercut-tarcheck"
    run(["docker", "volume", "rm", TVOL], check=False)
    run(["docker", "volume", "create", TVOL])
    run(["docker", "run", "--rm", "-v", f"{TVOL}:/data", "-v", f"{REHEARSE_DIR}:/backups",
         "alpine", "sh", "-c",
         "tar xzf /backups/duskrouter-data-rehearsal.tar.gz -C /data && ls -la /data"])
    tcfg = run(["docker", "run", "--rm", "-v", f"{TVOL}:/data", "alpine",
                "cat", "/data/config.json"], check=False).stdout
    note("volume.tar.config.roundtrip", tcfg == pull("config.json"))
    run(["docker", "volume", "rm", TVOL], check=False)

    # ---- collision + live-4141 untouched proof ----
    code, lbody, _ = http("GET", "http://127.0.0.1:4141/healthz", timeout=5)
    note("live4141.after", f"{code} {lbody.strip()}")
    code, lbody, _ = http("GET", "http://127.0.0.1:4141/api/setup/status", timeout=5)
    note("live4141.setup.after", f"{code} {lbody.strip()}")

    logs = run(["docker", "logs", CONT], check=False).stdout[-3000:]
    open(os.path.join(REHEARSE_DIR, "container.log"), "w").write(logs)

    if not args.keep:
        run(["docker", "rm", "-f", CONT], check=False)
        run(["docker", "volume", "rm", VOL], check=False)
        note("cleanup", "container+volume removed (tar kept in rehearse/)")

    print(f"\nELAPSED {time.time()-t0:.1f}s")
    for k, v in log: print(f"{k}: {v}")
    return 0

if __name__ == "__main__":
    sys.exit(main())
