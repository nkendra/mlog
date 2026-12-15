"""mlog_plugin: write mlog plugins in Python.

A plugin is a program declared in an mlog pack. mlog starts it, asks it to run an analyzer on a
file, and answers its calls about the file from mlog's indexes, so the plugin never reads the
big file itself. mlog puts this module on PYTHONPATH when it starts a plugin.

    import mlog_plugin

    plugin = mlog_plugin.Plugin()

    @plugin.analyzer("high-power")
    def high_power(host, file):
        high = 0
        for row in host.table("Cell", ["power"]):
            if row["power"] is not None and float(row["power"]) > 40:
                host.finding("Power above 40", line=row["line"], object=row["path"])
                high += 1
        return f"{high} cells with high power"

    plugin.run()

The protocol is JSON-RPC 2.0, one message per line, on stdin and stdout (docs/plugins.md in the
mlog repo). Never print to stdout: it carries the protocol. Use host.log(), or print to stderr,
which mlog shows if the plugin fails.

Lines count from 1, as in mlog's MCP tools.
"""

import json
import sys
import traceback

PROTOCOL = 1

__all__ = ["Plugin", "Host", "MlogError", "PROTOCOL"]


class MlogError(Exception):
    """A call to mlog failed; the message says why."""


class _Connection:
    def __init__(self, reader, writer):
        self._reader = reader
        self._writer = writer
        self._next_id = 1

    def send(self, message):
        self._writer.write(json.dumps(message, separators=(",", ":")) + "\n")
        self._writer.flush()

    def receive(self):
        while True:
            line = self._reader.readline()
            if not line:
                return None
            line = line.strip()
            if line:
                return json.loads(line)

    def call(self, method, params):
        call_id = f"p{self._next_id}"
        self._next_id += 1
        self.send({"jsonrpc": "2.0", "id": call_id, "method": method, "params": params})
        while True:
            message = self.receive()
            if message is None:
                raise MlogError("mlog closed the connection")
            if message.get("id") == call_id and "method" not in message:
                if "error" in message:
                    raise MlogError(message["error"].get("message", "failed"))
                return message.get("result")
            if message.get("method") == "exit":
                sys.exit(0)

    def notify(self, method, params):
        self.send({"jsonrpc": "2.0", "method": method, "params": params})


class Host:
    """mlog, answering questions about the file being analyzed."""

    def __init__(self, connection):
        self._c = connection

    def call(self, method, **params):
        """Calls a host method by name, for methods without a helper below."""
        return self._c.call(method, params)

    # Reporting

    def finding(self, title, detail="", severity="warning", line=None, object=None):
        """Records a finding, shown in mlog's findings panel. severity: info, warning, error."""
        params = {"title": title, "detail": detail, "severity": severity}
        if line is not None:
            params["line"] = int(line)
        if object is not None:
            params["object"] = object
        return self.call("findings.add", **params)

    def mark(self, line):
        """Marks a line, as the user would with m."""
        self.call("marks.add", first=int(line))

    def progress(self, message, fraction=None):
        """Shows what the plugin is doing; fraction is 0 to 1."""
        params = {"message": message}
        if fraction is not None:
            params["fraction"] = float(fraction)
        self._c.notify("progress", params)

    def log(self, message):
        self._c.notify("log", {"message": str(message)})

    # The file

    def info(self):
        """Size, line count, encoding, pack, and whether it's XML."""
        return self.call("file.info")

    def lines(self, first, count=1):
        """The text of `count` lines from line `first`."""
        out = []
        while count > 0:
            answer = self.call("lines.read", first=first, count=count)
            got = [l["text"] for l in answer["lines"]]
            out.extend(got)
            if not got or answer.get("next") is None:
                break
            first += len(got)
            count -= len(got)
        return out

    def search(self, pattern, mode="regex", ignore_case=False, invert=False, limit=None):
        """Matching lines as dicts with "line" and "text", in file order. mode: regex,
        wildcard or fixed. Pages through every match unless limit is given."""
        offset = 0
        returned = 0
        while True:
            page = 10_000 if limit is None else min(10_000, limit - returned)
            if page <= 0:
                return
            answer = self.call(
                "search.run",
                pattern=pattern,
                mode=mode,
                ignore_case=ignore_case,
                invert=invert,
                offset=offset,
                limit=page,
            )
            for line in answer["lines"]:
                yield line
                returned += 1
            if answer.get("next_offset") is None:
                return
            offset = answer["next_offset"]

    def count(self, pattern, mode="regex", ignore_case=False):
        """How many lines match."""
        return self.call(
            "search.run", pattern=pattern, mode=mode, ignore_case=ignore_case, limit=1
        )["total"]

    # XML objects

    def classes(self):
        """{class name: object count}."""
        answer = self.call("mo.classes")
        return {c["class"]: c["count"] for c in answer["classes"]}

    def find(self, pattern, anchored=False, ignore_case=False, limit=None):
        """Objects whose path matches pattern, as dicts with "path", "class" and "line"."""
        offset = 0
        returned = 0
        while True:
            page = 10_000 if limit is None else min(10_000, limit - returned)
            if page <= 0:
                return
            answer = self.call(
                "mo.find",
                pattern=pattern,
                anchored=anchored,
                ignore_case=ignore_case,
                offset=offset,
                limit=page,
            )
            for o in answer["objects"]:
                yield o
                returned += 1
            if answer.get("next_offset") is None:
                return
            offset = answer["next_offset"]

    def get(self, path):
        """One object: path, class, first_line, last_line, children and its xml."""
        return self.call("mo.get", path=path)

    def attributes(self, path):
        """One object's attributes as a list of (name, value)."""
        return [tuple(a) for a in self.call("mo.attributes", path=path)]

    def children(self, path, limit=None):
        offset = 0
        while True:
            answer = self.call("mo.children", path=path, offset=offset, limit=limit or 10_000)
            yield from answer["objects"]
            if limit is not None or answer.get("next_offset") is None:
                return
            offset = answer["next_offset"]

    def table(self, cls, attributes, page=10_000):
        """Every object of class `cls`, in file order, as dicts with "path", "line" and each
        attribute (its first value, or None). Fetched in pages of `page` rows."""
        after = None
        while True:
            answer = self.call(
                "mo.table", **{"class": cls}, attributes=list(attributes), after=after, limit=page
            )
            columns = answer["columns"]
            for row in answer["rows"]:
                yield dict(zip(columns, row))
            after = answer.get("next")
            if after is None:
                return


class Plugin:
    """Analyzers, and the loop that answers mlog."""

    def __init__(self):
        self._analyzers = {}

    def analyzer(self, name):
        """Registers a function(host, file) as the analyzer `name` (as listed in the pack).
        What it returns is shown to the user as a summary."""

        def register(function):
            self._analyzers[name] = function
            return function

        return register

    def run(self, reader=None, writer=None):
        """Answers mlog until it says to exit."""
        connection = _Connection(reader or sys.stdin, writer or sys.stdout)
        # Anything printed by mistake goes to stderr, not into the protocol.
        real_stdout = sys.stdout
        sys.stdout = sys.stderr
        try:
            self._serve(connection)
        finally:
            sys.stdout = real_stdout

    def _serve(self, connection):
        host = Host(connection)
        while True:
            message = connection.receive()
            if message is None or message.get("method") == "exit":
                return
            method = message.get("method")
            if "id" not in message:
                continue
            reply = {"jsonrpc": "2.0", "id": message["id"]}
            try:
                if method == "initialize":
                    reply["result"] = {
                        "protocol": PROTOCOL,
                        "analyzers": sorted(self._analyzers),
                    }
                elif method == "analyze":
                    params = message.get("params") or {}
                    name = params.get("analyzer")
                    function = self._analyzers.get(name)
                    if function is None:
                        raise MlogError(f"this plugin has no analyzer {name!r}")
                    summary = function(host, params.get("file"))
                    reply["result"] = {"summary": "" if summary is None else str(summary)}
                else:
                    raise MlogError(f"unknown method {method!r}")
            except Exception as e:  # report it to mlog rather than dying
                traceback.print_exc(file=sys.stderr)
                reply["error"] = {"code": -32000, "message": str(e) or type(e).__name__}
            connection.send(reply)
