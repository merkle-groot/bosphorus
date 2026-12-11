# A newcomer's onboarding on v0.4 with a gas voucher, over the C ABI as the Basecamp view drives it
# (docs/plan/voucher-plan.md, V3): a fresh wallet → open with the voucher server's URL →
# `voucher_claim` → the five onboarding steps (E13): WBTC claim, supply_collateral, borrow the UI's
# suggestion, USDC claim, lend in USDC/WETH `held`. Prints each tx's fee and the voucher's note
# after it; asserts the user's own Private native stays 0 and every step landed. Then a second
# claim from the same wallet (`voucher_held`); with `--second-wallet`, one from a second fresh
# wallet too (the server's refusal; it spends a voucher if this address is under its daily limit).
#   python3 basecamp/dev/voucher_flow.py SETTINGS.json VOUCHER_URL [WORKDIR] [--from N] [--second-wallet]
# Real proofs: run with `env -u RISC0_DEV_MODE`, nothing else proving, Basecamp closed. The
# recovery phrase goes to WORKDIR/user-phrase (mode 600), never to the output.
# `--from N` resumes a run that stopped: it reopens WORKDIR/user, registers a voucher the server
# handed out but the wallet didn't register yet, waits for the jobs the app left unfinished, and
# does steps N..5 (step 1 is skipped if the WBTC claim landed). Without `--from`, an existing
# WORKDIR/user is resumed from step 1.
import argparse, ctypes, json, os, re, sys, time

ap = argparse.ArgumentParser()
ap.add_argument("settings"); ap.add_argument("url"); ap.add_argument("work", nargs="?", default="/tmp/v3")
ap.add_argument("--from", dest="start", type=int, default=1, choices=range(1, 6))
ap.add_argument("--second-wallet", action="store_true")
args = ap.parse_args()
settings = json.load(open(args.settings))
url, work, start = args.url, args.work, args.start
os.makedirs(work, mode=0o700, exist_ok=True)

# The library's stderr ([measure] lines with each tx's fee) goes to a log this script reads.
log_path = os.path.join(work, "app-stderr.log")
log_fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
os.dup2(log_fd, 2)

lib = ctypes.CDLL(os.path.expanduser("~/Work/money-market/target/release/libbosphorus_ffi.dylib"))
lib.bos_wallet_create.restype = ctypes.c_void_p; lib.bos_wallet_create.argtypes = [ctypes.c_char_p]
class Open(ctypes.Structure): _fields_ = [("app", ctypes.c_void_p), ("result_json", ctypes.c_void_p)]
lib.bos_app_open.restype = Open; lib.bos_app_open.argtypes = [ctypes.c_char_p]
lib.bos_app_call.restype = ctypes.c_void_p; lib.bos_app_call.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
lib.bos_app_string_free.argtypes = [ctypes.c_void_p]; lib.bos_app_close.argtypes = [ctypes.c_void_p]

def take(p):
    s = ctypes.string_at(p).decode(); lib.bos_app_string_free(p); return json.loads(s)

def out(*a):
    print(*a, flush=True)

def new_wallet(home):
    assert not os.path.exists(home), f"{home} exists"
    r = take(lib.bos_wallet_create(json.dumps({"wallet_home": home, "sequencer": settings["sequencer"]}).encode()))
    assert "result" in r, r
    path = os.path.join(os.path.dirname(home), os.path.basename(home) + "-phrase")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.write(fd, r["result"]["mnemonic"].encode()); os.close(fd)

def open_app(home):
    p = {"wallet_home": home, "lending": settings["lending"], "faucet": settings["faucet"], "scan_from": settings["scan_from"], "voucher": url}
    o = lib.bos_app_open(json.dumps(p).encode())
    r = take(o.result_json); assert "result" in r, r
    out("open:", json.dumps(r["result"]["prover"]))
    return o.app

class App:
    def __init__(self, handle): self.h, self.n = handle, 0
    def call(self, method, params={}, ok=True, quiet=False):
        self.n += 1; t = time.time()
        r = take(lib.bos_app_call(self.h, json.dumps({"id": self.n, "method": method, "params": params}).encode()))
        if not quiet: out(f"  {method} ({time.time() - t:.1f} s):", json.dumps(r.get("result", r.get("error")))[:300])
        if ok: assert "result" in r, r
        return r.get("result", r.get("error"))
    def close(self): lib.bos_app_close(self.h)

def measure(tx):
    for line in open(log_path):
        if line.startswith("[measure]") and f"tx={tx}" in line:
            return dict(kv.split("=", 1) for kv in line.split()[1:])
    return {}

steps = []
def record(name, tx, wall, app, voucher, priv):
    m = measure(tx)
    accounts = {a["account"]: a for a in app.call("accounts", quiet=True)}
    v, u = int(accounts[voucher]["native"] or 0), int(accounts[priv]["native"] or 0)
    pays = app.call("voucher", quiet=True)
    steps.append({"step": name, "tx": tx, "block": m.get("block"), "fee": m.get("fee"), "proving_ms": m.get("proving_ms"), "wall_s": round(wall, 1), "voucher_after": v, "user_native": u, "pays_next": pays["pays"]})
    out(f"  -> {name}: tx {tx} block {m.get('block')} fee {m.get('fee')} proof {m.get('proving_ms')} ms wall {wall:.1f} s; voucher {v}, user native {u}, voucher pays next: {pays['pays']} (reserve {pays['reserve']})")
    assert u == 0, f"the user's Private native is {u}"

def wait_job(app, job):
    while True:
        j = app.call("job", {"id": job}, quiet=True)
        if j["state"] in ("done", "failed", "interrupted", "unknown"): return j
        time.sleep(3)

def op(app, **req):
    t = time.time()
    j = app.call("submit", req)
    done = wait_job(app, j["id"])
    out(f"  job {done['state']}: {json.dumps(done.get('error'))} {done.get('note') or ''}")
    assert done["state"] == "done", done
    return done["tx"], time.time() - t

symbol = {v: k for k, v in settings["tokens"].items()}
usdc, weth, wbtc = symbol["USDC"], symbol["WETH"], symbol["WBTC"]

home = os.path.join(work, "user")
if start == 1 and not os.path.exists(home):
    out("== fresh wallet", home)
    new_wallet(home)
    app = App(open_app(home))
    accounts = app.call("accounts")
    priv = next((a["account"] for a in accounts if a["account"].startswith("Private/")), None) or app.call("new_account", {"private": True})["account"]
    out("  user private:", priv)

    out("== voucher_claim")
    t = time.time()
    v = app.call("voucher_claim")
    out(f"  voucher {v['account']} note {v['native']}, solve {v['solve_ms']} ms, whole claim {time.time() - t:.1f} s")
    voucher = v["account"]
    info = app.call("voucher")
    assert info["account"] == voucher and info["pays"], info
    acc = app.call("accounts")
    assert any(a["account"] == voucher and a["voucher"] for a in acc), acc
else:
    out(f"== resume from step {start}: reopen", home)
    app = App(open_app(home))
    info = app.call("voucher")
    if not info["account"]:
        out("== voucher_claim (registers the answer kept from the failed try)")
        t = time.time()
        v = app.call("voucher_claim")
        out(f"  voucher {v['account']} note {v['native']}, solve {v['solve_ms']} ms, whole claim {time.time() - t:.1f} s")
        info = app.call("voucher"); assert info["account"] == v["account"] and info["pays"], info
    voucher = info["account"]; assert voucher, info
    acc = app.call("accounts")
    assert any(a["account"] == voucher and a["voucher"] for a in acc), acc
    priv = next(a["account"] for a in acc if a["account"].startswith("Private/") and not a["voucher"])
    out("  user private:", priv, " voucher:", voucher)
    for j in app.call("jobs"):
        if j["state"] not in ("done", "failed", "interrupted"):
            out(f"  unfinished job {j['id']} ({j['request']['op']}, {j['state']}, tx {j.get('tx')}): waiting")
            j = wait_job(app, j["id"])
        out(f"  job {j['id']} {j['request']['op']}: {j['state']} tx {j.get('tx')} block {j.get('block')} {json.dumps(j.get('error'))}")
e = app.call("voucher_claim", ok=False); assert e["code"] == "voucher_held", e

markets = app.call("markets")
mk_wbtc = next(m for m in markets if m["collateral_asset"] == wbtc and m["loan_asset"] == usdc and not m["pool"])
mk_weth = next(m for m in markets if m["collateral_asset"] == weth and m["loan_asset"] == usdc and not m["pool"])

held = int(app.call("balances", {"account": priv, "market": mk_wbtc["market"]})["collateral"])
if start <= 1 and held > 0:
    out(f"== 1. skipped: the private account already holds {held} WBTC (a claim that landed before the stop)")
elif start <= 1:
    out("== 1. faucet_claim WBTC (claimer = to = private)")
    t = time.time()
    r = app.call("faucet_claim", {"claimer": priv, "to": priv, "token": wbtc})
    record("claim WBTC", r["tx"], time.time() - t, app, voucher, priv)

if start <= 2:
    wbtc_held = int(app.call("balances", {"account": priv, "market": mk_wbtc["market"]})["collateral"])
    assert wbtc_held > 0, wbtc_held
    out("== 2. supply_collateral all WBTC in USDC/WBTC")
    tx, wall = op(app, op="supply_collateral", market=mk_wbtc["market"], **{"from": priv}, index=0, amount=str(wbtc_held))
    record("supply_collateral", tx, wall, app, voucher, priv)

if start <= 3:
    out("== 3. borrow the UI's suggestion (health ≈ 2.3, rounded down to 100 USDC)")
    d = app.call("market", {"market": mk_wbtc["market"]}, quiet=True)
    pos = [p for p in app.call("positions", {"market": mk_wbtc["market"], "owner": priv}) if not p["held"]][0]
    cap = float(pos["collateral"]) * float(d["feed"]["price"]) / 1e36 * float(mk_wbtc["lltv"])
    unit = 10 ** (mk_wbtc["loan_decimals"] or 0) * 100
    amount = int((cap / 2.3 - float(pos.get("debt") or 0)) // unit * unit)
    out(f"  suggestion: {amount / 10 ** mk_wbtc['loan_decimals']} USDC (feed age {d['feed']['age_ms'] / 60000:.0f} min)")
    tx, wall = op(app, op="borrow", market=mk_wbtc["market"], owner=priv, index=0, amount=str(amount))
    record("borrow", tx, wall, app, voucher, priv)

if start <= 4:
    out("== 4. faucet_claim USDC")
    t = time.time()
    r = app.call("faucet_claim", {"claimer": priv, "to": priv, "token": usdc})
    record("claim USDC", r["tx"], time.time() - t, app, voucher, priv)

out("== 5. supply the USDC drop in USDC/WETH, held")
drop = int(next(x["amount"] for x in app.call("faucet", {"claimer": priv})["drops"] if x["token"] == usdc))
have = int(app.call("balances", {"account": priv, "market": mk_weth["market"]})["loan"])
tx, wall = op(app, op="supply", market=mk_weth["market"], **{"from": priv}, held=True, amount=str(min(drop, have)))
record("supply held", tx, wall, app, voucher, priv)

app.call("sync")
out("== after: positions", json.dumps(app.call("positions", {"market": mk_wbtc["market"], "owner": priv})), json.dumps(app.call("positions", {"market": mk_weth["market"], "owner": priv})))
out("== voucher", json.dumps(app.call("voucher")))
app.close()

if args.second_wallet:
    out("== a second wallet asks the same server")
    home2 = next(h for h in (os.path.join(work, f"user{i}") for i in range(2, 100)) if not os.path.exists(h))
    new_wallet(home2)
    app2 = App(open_app(home2))
    e = app2.call("voucher_claim", ok=False)
    out("  refused:", e["code"])
    assert e["code"] in ("empty", "rate_limited"), e
    app2.close()

out("== summary")
for s in steps: out(json.dumps(s))
total = sum(int(s["fee"]) for s in steps if s["fee"] not in (None, "?"))
out(f"fees charged in all: {total}")
out("OK")
