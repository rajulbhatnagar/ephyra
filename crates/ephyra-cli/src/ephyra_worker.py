"""ephyra_worker: answer ephyra's requests (ephyra::worker) and report per-request line
coverage in the generic wire format. Written out by `ephyra worker-shim python`.

    import ephyra_worker, mylib
    ephyra_worker.serve(lambda x: mylib.parse(x), targets=[mylib])

`handle(input)` returns the output (JSON-serializable). An exception becomes the output
{"exception": "<type>", "message": "<text>"}, with where it was raised in the targets.
`targets` are modules, packages or paths whose lines are covered. Coverage needs Python
3.12 (sys.monitoring); EPHYRA_SHIM_COVERAGE=cases (default: each request's lines),
novelty (each line once per worker: near free, novelty only) or off. Whatever the
worker prints goes to stderr, which ephyra keeps in failure messages.
"""
import dis, faulthandler, json, os, sys

BUDGET = 256 * 1024  # bytes of table additions per reply, beyond what a request hit
# A function's prologue carries its `def` line, but never raises a LINE event.
PROLOGUE = {"RESUME", "RETURN_GENERATOR", "COPY_FREE_VARS", "MAKE_CELL"}
# Module and class bodies run at import, before any request: only functions are covered.
CO_OPTIMIZED = 0x0001


def serve(handle, targets=()):
    proto = os.fdopen(os.dup(1), "w", encoding="utf-8")  # the protocol keeps fd 1
    os.dup2(2, 1)  # print() and stray writes go to stderr,
    sys.stdout.flush()  # what was printed before serve() too
    mode = os.environ.get("EPHYRA_SHIM_COVERAGE", "cases")
    mon = getattr(sys, "monitoring", None)
    if mon is None and mode != "off":
        print("ephyra_worker: no sys.monitoring before Python 3.12; no coverage", file=sys.stderr)
        mode = "off"
    cov = _Coverage(targets, mode == "novelty") if mode in ("cases", "novelty") else None
    if cov:
        tool = mon.COVERAGE_ID
        mon.use_tool_id(tool, "ephyra")
        mon.register_callback(tool, mon.events.LINE, cov.on_line)
        mon.set_events(tool, mon.events.LINE)
    for raw in sys.stdin:
        req = json.loads(raw)
        if cov:
            if mode == "cases":
                mon.restart_events()
            cov.hits.clear()
        reply = {"id": req["id"]}
        faulthandler.dump_traceback_later(max(req["deadline_ms"] * 0.0009, 0.001))
        try:
            reply["output"] = handle(req["input"])
        except Exception as e:
            reply["output"] = {"exception": type(e).__name__, "message": str(e)}
            at = cov.innermost(e.__traceback__) if cov else None
            if at:
                reply["ephyra"] = {"at": at}
        finally:
            faulthandler.cancel_dump_traceback_later()
        if cov:
            reply.setdefault("ephyra", {})["cov"] = cov.report(list(cov.hits))
        try:
            line = json.dumps(reply, allow_nan=False)  # NaN is not JSON
        except (TypeError, ValueError) as e:
            reply["output"] = {"exception": type(e).__name__, "message": f"output is not JSON: {e}"}
            line = json.dumps(reply, allow_nan=False)
        proto.write(line + "\n")
        proto.flush()


class _Coverage:
    def __init__(self, targets, novelty):
        self.novelty, self.hits, self.sent = novelty, set(), False
        self.files, self.dirs, self.names = set(), [], {}  # names: file -> module name
        self.own = own = os.path.abspath(__file__)
        for t in targets:
            if hasattr(t, "__path__"):  # a package: every file below it
                bases = [(os.path.abspath(b), t.__name__) for b in t.__path__]
            else:
                path = os.path.abspath(getattr(t, "__file__", None) or str(t))
                if os.path.isdir(path):  # a directory: every file below it
                    bases = [(path, os.path.basename(path))]
                else:
                    bases = []
                    self.files.add(path)
                    self.names[path] = getattr(t, "__name__", os.path.splitext(os.path.basename(path))[0])
            for base, name in bases:
                self.dirs.append((os.path.join(base, ""), name))
                for d, _, fs in os.walk(base):
                    self.files.update(os.path.join(d, f) for f in fs if f.endswith(".py"))
        self.names = {f: n.replace(".", "::") for f, n in self.names.items()}
        self.dirs = [(d, n.replace(".", "::")) for d, n in self.dirs]
        self.files.discard(own)
        self.file_ids, self.ids, self.code_ids, self.next = {}, {}, {}, 0
        self.new_files, self.queue, self.table = [], [], []
        for f in sorted(self.files):  # the static tables: "never reached" means something
            try:
                with open(f, encoding="utf-8") as src:
                    code = compile(src.read(), f, "exec")
            except (OSError, SyntaxError, ValueError):
                continue
            stack = [code]
            while stack:
                c = stack.pop()
                self.queue.append(c)
                stack.extend(k for k in reversed(c.co_consts) if hasattr(k, "co_lines"))
        self.queue.reverse()  # popped from the end, in file order

    def module(self, f):
        if f not in self.names:
            name = os.path.splitext(os.path.basename(f))[0]
            for d, pkg in self.dirs:
                if f.startswith(d):
                    parts = os.path.splitext(f[len(d):])[0].split(os.sep)
                    name = "::".join([pkg] + [p for p in parts if p != "__init__"])
            self.names[f] = name
        return self.names[f]

    def covered(self, f):
        # Never the shim itself, wherever it lies, nor code with no file (`<string>`).
        if f == self.own or os.path.basename(f).startswith("<"):
            return False
        return f in self.files or any(f.startswith(d) for d, _ in self.dirs)

    def announce(self, c):
        f = os.path.abspath(c.co_filename)  # the same whichever way it was imported
        key = (f, c.co_qualname, c.co_firstlineno)
        if key not in self.ids:
            if not c.co_flags & CO_OPTIMIZED:
                self.ids[key] = {}
                return {}
            ins = dis.get_instructions(c)
            lines = sorted({i.positions.lineno for i in ins if i.opname not in PROLOGUE
                            and i.positions and i.positions.lineno and i.positions.lineno > 0})
            if not lines:
                self.ids[key] = {}
                return {}
            if f not in self.file_ids:
                self.file_ids[f] = len(self.file_ids)
                self.new_files.append(f)
            self.ids[key] = {l: self.next + i for i, l in enumerate(lines)}
            self.next += len(lines)
            name = self.module(f) + "::" + c.co_qualname.replace(".", "::")
            self.table.append([self.file_ids[f], name, lines])
        return self.ids[key]

    def on_line(self, code, line):
        ids = self.code_ids.get(code)
        if ids is None:
            covered = self.covered(os.path.abspath(code.co_filename))
            ids = self.code_ids[code] = self.announce(code) if covered else {}
        i = ids.get(line)
        if i is not None:
            self.hits.add(i)
        return sys.monitoring.DISABLE

    def report(self, hits):
        size = 0
        while self.queue and size < BUDGET:
            c = self.queue.pop()
            size += 16 + len(c.co_qualname) + 8 * len(self.announce(c))
        out = {"files": self.new_files, "t": self.table, "h": [[i, 1] for i in sorted(hits)]}
        if not self.sent:
            self.sent = True
            out["source"] = {"name": "python (lines)", "counts": False, "novelty": self.novelty}
        self.new_files, self.table = [], []
        return out

    def innermost(self, tb):
        at = None
        while tb is not None:
            f = os.path.abspath(tb.tb_frame.f_code.co_filename)
            if self.covered(f):
                at = {"file": f, "line": tb.tb_lineno}
            tb = tb.tb_next
        return at
