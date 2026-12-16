"""tests/engine.py — hold a conversation with a spawned `loded` from a suite.

The fifo-and-jq style of the older suites cannot send while an answer is still
outstanding, which is exactly what a cancel or a disconnect mid-statement
needs. This is the same conversation, held from python3 (stdlib only).

    sys.path.insert(0, tests_dir); from engine import Engine
    e = Engine(path_to_loded)
    conn = e.result("conn.connect", {...})["conn_id"]
"""
import json
import queue
import subprocess
import sys
import threading
import time


class Engine:
    def __init__(self, binary, env=None):
        import os
        full = dict(os.environ, **(env or {}))
        self.p = subprocess.Popen([binary], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, text=True, bufsize=1, env=full)
        self.inbox = queue.Queue()
        self.held = []
        self.next_id = 100
        self.failed = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.p.stdout:
            self.inbox.put(json.loads(line))

    def send(self, method, params):
        self.next_id += 1
        self.p.stdin.write(json.dumps({"id": self.next_id, "method": method, "params": params}) + "\n")
        self.p.stdin.flush()
        return self.next_id

    def wait(self, pred, limit=15.0):
        """The first message matching `pred`, keeping the others for later waits."""
        for i, m in enumerate(self.held):
            if pred(m):
                return self.held.pop(i)
        end = time.time() + limit
        while time.time() < end:
            try:
                m = self.inbox.get(timeout=max(0.01, end - time.time()))
            except queue.Empty:
                break
            if pred(m):
                return m
            self.held.append(m)
        return None

    def reply(self, i, limit=15.0):
        return self.wait(lambda m: m.get("id") == i, limit)

    def result(self, method, params, limit=15.0):
        r = self.reply(self.send(method, params), limit)
        if r is None or "error" in r:
            raise RuntimeError("%s: %s" % (method, r))
        return r["result"]

    def state(self, call, limit=15.0):
        """The query.state that ends `call`."""
        return self.wait(lambda m: m.get("method") == "query.state"
                         and m["params"]["call_id"] == call
                         and m["params"]["state"] != "running", limit)

    def execute(self, conn, sql):
        return self.result("query.execute", {"conn_id": conn, "statement": sql})["call_id"]

    def check(self, ok, what):
        print(("  ok   " if ok else "  FAIL ") + what)
        if not ok:
            self.failed += 1

    def close(self, suite):
        """Stop the engine and say how the suite went; the number of failures."""
        self.p.stdin.close()
        self.p.wait(timeout=5)
        print("%s: %s" % (suite, "PASS" if self.failed == 0 else "FAIL (%d)" % self.failed))
        return self.failed

    def finish(self, suite):
        sys.exit(1 if self.close(suite) else 0)


def scalar(v):
    """A cell as plain text: integers past 2^53 arrive as {"__int": "…"}."""
    if isinstance(v, dict):
        return str(v.get("__int", v))
    return str(v)
