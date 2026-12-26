#!/usr/bin/env python3
"""A rolling update and its way back, on this machine: two nodes in one fleet,
moved one at a time from an older release to this version and back, on the same
data and the local test containers that check.sh starts. An app built with the
older release's SDK must work all the while, through both nodes, and no
acknowledged write may be lost.

  git worktree add --detach /tmp/old v0.2.0
  (cd /tmp/old/combd && cargo build --release)
  (cd /tmp/old/guest-sdk && cargo build --release --target wasm32-unknown-unknown)
  ./bench/drill/mixed.py /tmp/old       (from combd/, after ./check.sh)

While one is old and one new, apps that use what's new land on both. The new
one runs them, and the old one says why it can't, and goes on with the rest.
With both new, they work through either.
"""

import base64, concurrent.futures, http.server, json, os, shutil, signal, socket, subprocess, sys, tempfile, threading, time, urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
NEW, OLD = os.path.abspath(f"{HERE}/../../.."), os.path.abspath(sys.argv[1])
WORK = tempfile.mkdtemp(prefix="combd-mixed-")
TAG = f"mixed-{os.getpid()}"
PORTS = [28520, 28521]


def guest(tree, target):
    return f"{tree}/guest-sdk/target/wasm32-{target}/release/combd_guest_sdk.wasm"


def container(name, key):
    env = subprocess.run(["docker", "inspect", name, "--format", "{{json .Config}}"], capture_output=True, text=True, check=True)
    c = json.loads(env.stdout)
    return next(e.split("=", 1)[1] for e in c["Env"] if e.startswith(key + "=")) if key else c["Cmd"][c["Cmd"].index("--requirepass") + 1]


REDIS_PASS = container("combd-redis-test", None)
PG_URL = f"postgres://postgres:{container('combd-pg-test', 'POSTGRES_PASSWORD')}@127.0.0.1:25432/postgres"
REDIS_URL = f"redis://:{REDIS_PASS}@127.0.0.1:26379"
ENV = {
    **os.environ,
    "COMBD_S3": "http://127.0.0.1:29000", "COMBD_S3_REGION": "us-east-1", "COMBD_S3_BUCKET": f"combd-{TAG}",
    "COMBD_S3_KEY": container("combd-s3-test", "MINIO_ROOT_USER"), "COMBD_S3_SECRET": container("combd-s3-test", "MINIO_ROOT_PASSWORD"),
    "COMBD_PEERS": "0=127.0.0.1:28620,1=127.0.0.1:28621", "COMBD_WIRE_CERTS": f"{WORK}/certs", "COMBD_REPLICAS": "1", "COMBD_LEASE_MS": "2000",
    "COMBD_ADMIN_TOKENS": f"{WORK}/tokens", "COMBD_PG_ALLOW": "127.0.0.1/32", "COMBD_FETCH_ALLOW": "127.0.0.0/8", "COMBD_THREADS": "2",
}
nodes, seen = {}, []


def combd(tree):
    return f"{tree}/combd/target/release/combd"


def log(n):
    return open(f"{WORK}/log{n}", errors="replace").read()


def ask(n, method, path, body=None, host="old.test", limit=30):
    data = body if isinstance(body, bytes) or body is None else json.dumps(body).encode()
    r = urllib.request.Request(f"http://127.0.0.1:{PORTS[n]}{path}", data, {"host": host}, method=method)
    try:
        with urllib.request.urlopen(r, timeout=limit) as a:
            status, text = a.status, a.read()
    except urllib.error.HTTPError as e:
        status, text = e.code, e.read()
    try:
        return status, json.loads(text)
    except ValueError:
        return status, text.decode(errors="replace")


def until(what, f, secs=60):
    end, last = time.time() + secs, None
    while time.time() < end:
        try:
            last = f()
            if last is True:
                return
        except OSError as e:
            last = e
        time.sleep(0.2)
    raise AssertionError(f"{what}: {last}")


def start(n, tree):
    env = {**ENV, "COMBD_NODE": str(n), "COMBD_WIRE_PORT": str(28620 + n), "COMBD_ADMIN_PORT": str(28720 + n), "COMBD_DATA": f"{WORK}/d{n}"}
    nodes[n] = subprocess.Popen([combd(tree), "serve-fleet", "interp", str(PORTS[n])], env=env, stdout=open(f"{WORK}/log{n}", "a"), stderr=subprocess.STDOUT)
    until(f"node {n} starts", lambda: nodes[n].poll() is not None or ask(n, "GET", "/_combd/ping")[0] == 200)
    assert nodes[n].poll() is None, f"node {n} stopped: {log(n)[-2000:]}"


def stop(n, how):
    p = nodes.pop(n)
    p.send_signal(how)
    p.wait(60)


def deploy(n, tree, name, module, manifest):
    app = f"{WORK}/{name}"
    os.makedirs(f"{app}/modules", exist_ok=True)
    shutil.copy(module, f"{app}/modules/guest.wasm")
    # ("flow" is at 127.0.0.1 too, for its fetches to the other node's port.)
    domains = f'"{name}.test"' + ', "127.0.0.1"' * (name == "flow")
    open(f"{app}/combd.toml", "w").write(manifest.replace("NAME", name).replace("DOMAINS", domains))
    env = {**os.environ, "COMBD_TOKEN": TOKEN, "COMBD_ADMIN_CA": f"{WORK}/certs/ca.pem", "COMBD_ADMIN_NAME": f"node{n}.combd"}
    r = subprocess.run([combd(tree), "deploy", app, "acme", f"https://127.0.0.1:{28720 + n}"], env=env, capture_output=True, text=True)
    return r.returncode, (r.stdout + r.stderr).strip()


def redis(*cmd):
    return subprocess.run(["docker", "exec", "-e", f"REDISCLI_AUTH={REDIS_PASS}", "combd-redis-test", "redis-cli", *cmd], capture_output=True, text=True, check=True).stdout.strip()


class Socket:
    """A WebSocket, as far as this needs one."""

    def __init__(self, n, path):
        self.s = socket.create_connection(("127.0.0.1", PORTS[n]), 20)
        key = base64.b64encode(os.urandom(16)).decode()
        self.s.sendall(f"GET {path} HTTP/1.1\r\nhost: old.test\r\nupgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-version: 13\r\nsec-websocket-key: {key}\r\n\r\n".encode())
        self.f = self.s.makefile("rb")
        self.status = int(self.f.readline().split()[1])
        while self.f.readline().strip():
            pass

    def say(self, text):
        b, mask = text.encode(), os.urandom(4)
        self.s.sendall(bytes([0x81, 0x80 | len(b)]) + mask + bytes(c ^ mask[i % 4] for i, c in enumerate(b)))

    def hear(self):
        while True:
            op, n = self.f.read(2)
            n = int.from_bytes(self.f.read(2), "big") if n == 126 else n
            b = self.f.read(n)
            if op & 15 == 1:
                return b.decode()


class Server(http.server.BaseHTTPRequestHandler):
    """What the apps fetch: it says what it was sent."""

    def do_GET(self):
        n = int(self.headers.get("content-length") or 0)
        body = self.rfile.read(n) if n else b""
        if self.headers.get("transfer-encoding") == "chunked":
            while n := int(self.rfile.readline(), 16):
                body += self.rfile.read(n)
                self.rfile.readline()
            self.rfile.readline()
        body = f"{self.command} ".encode() + body
        self.send_response(200)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_POST = do_PUT = do_GET
    log_message = lambda *_: None


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Server)
threading.Thread(target=server.serve_forever, daemon=True).start()
WEB = server.server_address[1]

APP = f"""
[app]
name = "NAME"
domains = [DOMAINS]
[http.worker]
module = "guest"
routes = ["/*"]
callers = ["object"]
max_concurrent = 100
fetch = ["127.0.0.1"]
[durable.object]
module = "guest"
routes = ["/o/:id/*"]
callers = ["worker", "object"]
[pool.main]
module = "combd:postgres"
url = "{PG_URL}"
max = 1
callers = ["worker"]
[pool.cache]
module = "combd:redis"
url = "{REDIS_URL}"
max = 1
callers = ["worker"]
"""
EVENTS = f"""
[ws.session]
module = "guest"
routes = ["/session"]
[durable.mail]
module = "combd:queue"
consumer = "worker"
max_batch_timeout = 0
callers = ["worker"]
[durable.news]
module = "combd:topic"
subscribers = ["object"]
callers = ["worker"]
[pool.feeds]
module = "combd:redis"
url = "{REDIS_URL}"
max = 2
[durable.feed]
module = "combd:source"
pool = "feeds"
stream = "{TAG}:feed"
consumer = "worker"
"""


def kv(n, obj):
    """What the object has. (While it changes owner, the answer is "retry".)"""
    got = []
    until(f"{obj} at node {n}", lambda: got.append(ask(n, "GET", f"/o/{obj}/kv")) or got[-1][0] == 200)
    return dict(got[-1][1])


def call(n, to, obj, method, path, body):
    status, r = ask(n, "POST", "/call", {"to": to, "id": obj, "method": method, "path": path, "body": json.dumps(body)})
    assert status == 200 and r["status"] == 200, (to, status, r)


def works(stage):
    """All that the older release has, asked of each node."""
    for obj, k in seen:
        assert kv(0, obj).get(k, 0) >= 1, f"{stage}: {obj} lost {k}"
    msg = lambda k: {"messages": [{"body": {"k": k}}]}
    for n in nodes:
        k = f"{stage}{n}"
        other = max(nodes) - n
        until(f"{k}: http", lambda: ask(n, "GET", "/hits")[0] == 200)
        # Objects the other node may have, and one that calls and waits.
        for obj in ("a", "b", f"new-{k}"):
            until(f"{k}: a write", lambda: ask(n, "POST", f"/o/{obj}/count?as={k}")[0] == 200)
            assert kv(other, obj).get(k, 0) >= 1, (k, obj, kv(other, obj))
            seen.append((obj, k))
        assert ask(n, "POST", f"/o/a/two?as={k}&ms=20")[0] == 200
        assert kv(other, "a")[f"{k} after"] == 1
        # A durable send, a queue, a topic, a source.
        ask(n, "POST", "/o/a/post", [{"to": "object", "id": "b", "method": "POST", "path": f"/take?as=sent-{k}"}])
        call(n, "mail", None, "POST", "/", msg(k))
        call(n, "news", "t", "PUT", "/subscribers", {"to": "object", "id": "x"})
        call(n, "news", "t", "POST", "/", msg(k))
        redis("XADD", f"{TAG}:feed", "*", "k", k)
        until(f"{k}: a durable send", lambda: kv(other, "b").get(f"sent-{k}") == 1)
        until(f"{k}: a queue", lambda: kv(other, "mail").get(k, 0) >= 1)
        until(f"{k}: a topic", lambda: kv(other, "x").get(f"t:{k}", 0) >= 1)
        until(f"{k}: a source", lambda: kv(other, "feed").get(k, 0) >= 1)
        # Sockets at one node, of an object that's maybe the other's.
        s = Socket(n, "/o/a/ws")
        assert s.status == 101 and s.hear().startswith("welcome"), s.status
        until(f"{k}: a broadcast", lambda: ask(other, "POST", "/o/a/say", k.encode())[1]["sent"] >= 1)
        until(f"{k}: heard", lambda: s.hear() == k)
        s = Socket(n, "/session")
        assert s.status == 101 and s.hear().startswith("welcome"), s.status
        s.say(k)
        assert s.hear() == "sent to 0"
        assert ask(n, "POST", "/fetch/1", {"method": "POST", "url": f"http://127.0.0.1:{WEB}/", "body": k}) == (200, f"POST {k}")
    pools()


def fresh(old=None):
    """What's new, through each node; `old` is the one that's older."""
    new = [n for n in nodes if n != old]
    ping = b"*2\r\n$4\r\nPING\r\n$3\r\n\x00\xff\x01\r\n"
    big = os.urandom(1 << 20).hex().encode()
    pem = open(f"{WORK}/certs/ca.pem").read()
    streams = APP.replace("max_concurrent = 100", "max_concurrent = 100\nstream_mb = 64")
    ca = APP.replace("max = 1", 'max = 1\nca = "$CA"', 1) + '[vars]\nCA = { type = "certificate", default = """' + pem + '""" }\n'
    for a, target, manifest in (("bin", "unknown-unknown", APP), ("wasi", "wasip1", APP), ("flow", "unknown-unknown", streams), ("ca", "unknown-unknown", ca)):
        code, said = deploy(new[0], NEW, a, guest(NEW, target), manifest)
        assert code == 0, said
        until(f"{a} is up", lambda: all(ask(n, "GET", "/hits", host=f"{a}.test")[0] == 200 for n in new))
    # One connection for both nodes, so one of them uses the other's.
    held = set()
    for n in new * 5:
        r = ask(n, "POST", "/pg-bin", {"q": "SELECT pg_backend_pid()", "p": []}, "bin.test")
        assert r[0] == 200, r
        held.add(r[1]["rows"][0][0])
        r = ask(n, "POST", "/resp", ping, "bin.test")
        assert r[0] == 200 and r[1].startswith("$3\r\n\x00"), r
        assert ask(n, "GET", "/system", host="wasi.test")[1]["ms"] >= 50

    def flow(i):
        """Up through one node and a fetch to the other, and all the way back."""
        n, to = new[i % len(new)], PORTS[new[(i + 1) % len(new)]]
        r = ask(n, "PUT", f"/relay?port={to}&path=echo", big, "flow.test")
        return r == (200, big.decode()) or (r[0], len(r[1]), str(r[1])[:200])

    assert len(held) == 1, held
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        bad = [r for r in ex.map(flow, range(16)) if r is not True]
    assert not bad, bad[:3]
    # That server has no TLS, so with a `ca` there's no connection to it.
    assert ask(new[0], "POST", "/pg", {"q": "SELECT 1"}, "ca.test")[0] == 400
    if old is None:
        return
    at = lambda a, method, path, body=None: ask(old, method, path, body, f"{a}.test")
    needs = "this needs combd 0.2.1: a node here is older"
    # (0.2.0 can lose even the first ask of all: again, then.)
    until("the old node's pools", lambda: at("wasi", "POST", "/pg", {"q": "SELECT 1"})[0] == at("wasi", "POST", "/redis", {"cmds": [["PING"]]})[0] == 200)
    for r, status, says in (
        (at("bin", "GET", "/hits"), 200, "hits"),
        (at("bin", "POST", "/pg-bin", {"q": "SELECT 1", "p": []}), 400, needs),
        (at("bin", "POST", "/resp", ping), 599, needs),
        (at("bin", "PUT", "/relay", b"x"), 500, "the cell crashed"),
        (at("wasi", "GET", "/hits"), 200, "hits"),
        (at("wasi", "GET", "/system"), 500, "the cell crashed"),
        (at("flow", "PUT", "/echo", b"x"), 500, "stream_mb: an event module can't stream yet"),
        (at("ca", "GET", "/hits"), 404, "no route"),
        # The new node's asks, on connections that the old one has.
        (ask(new[0], "POST", "/pg-bin", {"q": "SELECT 1", "p": []}, "wasi.test"), 400, needs),
        (ask(new[0], "POST", "/resp", ping, "wasi.test"), 599, needs),
        (ask(new[0], "POST", "/pg", {"q": "SELECT 2"}, "wasi.test"), 200, "[[2]]"),
    ):
        assert r[0] == status and says in str(r[1]), (r, says)
    said = log(old)
    for line in ("unknown import combd.fetch_open_async", "exit 71", "deploys skipped for now: acme/ca", "pool.main.ca: unknown setting"):
        assert line in said, f"the old node's log doesn't say {line!r}"
    code, said = deploy(old, NEW, "ca2", guest(NEW, "unknown-unknown"), ca)
    assert code != 0 and "pool.main.ca: unknown setting" in said, said


def pools():
    """One connection for both nodes, asked by both at once."""

    def one(i):
        n = i % 2
        pg = ask(n, "POST", "/pg", {"q": "SELECT $1::int + 1", "p": [i]})
        tx = ask(n, "POST", "/tx/1", ["SELECT 1", f"SELECT {i}"]) if i % 5 == 0 else None
        red = ask(n, "POST", "/redis", {"cmds": [["SET", f"{TAG}:{i}", str(i)], ["GET", f"{TAG}:{i}"], ["DEL", f"{TAG}:{i}"]], "atomic": True})
        return pg == (200, {"rows": [[i + 1]]}) and (tx is None or tx[0] == 200) and red[0] == 200 and red[1][1] == f"Bytes({list(str(i).encode())})" or (pg, tx, red)

    # (0.2.0 loses an ask while a pool gets a new manager, and one that has
    # just started takes its pool back only for an ask of its own.)
    for n in reversed(nodes):
        until(f"node {n}: a pool", lambda: one(5 * n) is True)
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        bad = [r for r in ex.map(one, range(40)) if r is not True]
    assert not bad, bad[:3]


class Writer(threading.Thread):
    """Writes through whichever node answers, all the while, and counts."""

    def __init__(self):
        super().__init__(daemon=True)
        self.said = self.maybe = 0
        self.over = False

    def run(self):
        i = 0
        while not self.over:
            i += 1
            try:
                status = ask(i % 2, "POST", "/o/steady/count?as=n", limit=20)[0]
            except OSError as e:
                status = 0 if "refused" in str(e) else 1
            self.said += status == 200
            self.maybe += status not in (0, 200)
            time.sleep(0.02)


def step(n, tree, how, name):
    stop(n, how)
    start(n, tree)
    print(f"  node {n} is {'new' if tree == NEW else 'old'} now", flush=True)
    works(name)


try:
    subprocess.run([combd(NEW), "wire-certs", f"{WORK}/certs", "2"], check=True, capture_output=True)
    out = subprocess.run([combd(NEW), "admin-token", "*/*:*"], check=True, capture_output=True, text=True)
    lines = (out.stdout + out.stderr).splitlines()
    TOKEN = next(w for l in lines for w in l.split() if w.startswith("combd_"))
    open(f"{WORK}/tokens", "w").write(next(l.split(":", 1)[1].strip() for l in lines if l.startswith("line for the tokens file")) + "\n")

    print("both nodes old", flush=True)
    start(0, OLD), start(1, OLD)
    code, said = deploy(0, OLD, "old", guest(OLD, "unknown-unknown"), APP + EVENTS)
    assert code == 0, said
    works("both-old")
    w = Writer()
    w.start()
    step(1, NEW, signal.SIGTERM, "one-new")
    fresh(old=0)
    step(0, NEW, signal.SIGKILL, "both-new")
    fresh()
    print("and back, on what the new ones wrote", flush=True)
    step(1, OLD, signal.SIGTERM, "one-old")
    step(0, OLD, signal.SIGKILL, "all-old")
    w.over = True
    w.join()
    n = kv(0, "steady")["n"]
    assert w.said <= n <= w.said + w.maybe, f"{w.said} writes acknowledged, {w.maybe} unsure, and there are {n}"
    for i in (0, 1):
        assert "\nthread '" not in log(i), f"node {i} panicked"
    print(f"mixed: ok ({w.said} writes acknowledged meanwhile, {w.maybe} unsure, all there)")
except BaseException:
    print(f"mixed: failed (kept {WORK})")
    raise
else:
    shutil.rmtree(WORK)
finally:
    for p in nodes.values():
        p.kill()
    redis("DEL", f"{TAG}:feed")
    subprocess.run(["docker", "exec", "combd-s3-test", "rm", "-rf", f"/data/combd-{TAG}"], check=True)
