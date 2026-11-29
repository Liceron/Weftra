"""A stdlib-only component worker for the tests of the component worker protocol (spec 10, 2.8).

Usage: fake_worker.py --log PATH [--no-list] [--bad-protocol]

Every request is appended to the log as `<pid> <op> <type-or-class>` so tests can count builds and see
restarts. Listed components (external-worker mode):
  FakeUpper  input `input_value` -> outputs `upper` (Message), `length` (Data), `rows` (DataFrame);
             writes a non-protocol line on stdout first (the server must skip it)
  FakeSlow   sleeps `seconds`, then answers
  FakeCrash  prints to stderr and exits mid-request
  FakeFail   fails with a traceback quoting its `api_key` input (the server must scrub it)
Code components (Python mode, `build {code}`): class `Shout` returns `input_value` upper-cased plus "!";
a code line `touch:<path>` creates that file when the code is built (proves code ran); `SLEEP` sleeps
30 s; `CRASH` exits.
"""

import json
import os
import sys
import time

args = sys.argv[1:]
LOG = args[args.index("--log") + 1] if "--log" in args else None
NO_LIST = "--no-list" in args
BAD_PROTOCOL = "--bad-protocol" in args


def log(op, what):
    if LOG:
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(f"{os.getpid()} {op} {what}\n")


def field(name, input_type="MessageTextInput", **extra):
    f = {"name": name, "display_name": name, "type": "str", "_input_type": input_type, "value": "", "show": True,
         "input_types": ["Message"] if input_type == "MessageTextInput" else [], "tool_mode": True}
    f.update(extra)
    return f


def node(display, inputs, outputs):
    return {
        "display_name": display,
        "description": f"{display} (fake worker)",
        "template": {"_type": "Component", **{f["name"]: f for f in inputs}},
        "field_order": [f["name"] for f in inputs],
        "outputs": [{"name": n, "display_name": n, "method": n, "types": t, "cache": True} for n, t in outputs],
    }


COMPONENTS = [
    {"type": "FakeUpper", "category": "fake", "frontend_node": node("Fake Upper", [field("input_value")],
                                                                    [("upper", ["Message"]), ("length", ["Data"]), ("rows", ["DataFrame"])])},
    {"type": "FakeSlow", "category": "fake", "frontend_node": node("Fake Slow", [field("seconds", "FloatInput", type="float", value=0.0)], [("out", ["Message"])])},
    {"type": "FakeCrash", "category": "fake", "frontend_node": node("Fake Crash", [field("input_value")], [("out", ["Message"])])},
    {"type": "FakeFail", "category": "fake", "frontend_node": node("Fake Fail", [field("api_key", "SecretStrInput", password=True, load_from_db=True)], [("out", ["Message"])])},
]


def text_of(tv):
    if not tv:
        return ""
    v = tv.get("value")
    if tv.get("type") == "message":
        return v.get("text", "")
    return v if isinstance(v, str) else json.dumps(v)


def message(text):
    return {"type": "message", "value": {"text": text, "sender": "Machine", "sender_name": "AI"}}


class Fail(Exception):
    def __init__(self, error, traceback=""):
        super().__init__(error)
        self.error, self.traceback = error, traceback


def build_type(req):
    ty, inputs = req.get("type"), req.get("inputs") or {}
    names = req.get("output_names") or []
    if ty == "FakeUpper":
        sys.stdout.write("noise that is not a protocol line\n")
        sys.stdout.flush()
        t = text_of(inputs.get("input_value"))
        all_out = {
            "upper": message(t.upper()),
            "length": {"type": "data", "value": {"data": {"length": len(t), "text": t}, "text_key": "text"}},
            "rows": {"type": "dataframe", "value": [{"ch": c} for c in t]},
        }
        return {"outputs": {n: all_out[n] for n in names if n in all_out}, "status": f"{len(t)} chars"}
    if ty == "FakeSlow":
        time.sleep(float((inputs.get("seconds") or {}).get("value") or 0))
        return {"outputs": {"out": message("slept")}}
    if ty == "FakeCrash":
        sys.stderr.write("fake worker: dying on purpose\n")
        sys.stderr.flush()
        os._exit(3)
    if ty == "FakeFail":
        key = (inputs.get("api_key") or {}).get("value", "")
        raise Fail("ValueError: kaput", f"Traceback (most recent call last):\n  File \"fake.py\", line 1\nValueError: kaput key={key}")
    raise Fail(f"unknown component type '{ty}'")


def build_code(req):
    code, inputs = req.get("code") or "", req.get("inputs") or {}
    for line in code.splitlines():
        if line.startswith("touch:"):
            open(line[len("touch:"):].strip(), "w").close()
    if "CRASH" in code:
        os._exit(1)
    if "SLEEP" in code:
        time.sleep(30)
    for k, v in inputs.items():
        if v.get("type") not in ("text", "number", "bool", "json", "null", "message", "data", "dataframe", "list", "secret"):
            raise Fail(f"input '{k}' has unknown type {v.get('type')}")
    t = text_of(inputs.get("input_value"))
    return {"outputs": {n: message(t.upper() + "!") for n in (req.get("output_names") or ["out"])}, "status": "shouted"}


def describe(req):
    code = req.get("code") or ""
    if "SYNTAX ERROR" in code:
        raise Fail("Error building Component: invalid syntax (<unknown>, line 1)", "Traceback (most recent call last):\nSyntaxError: invalid syntax")
    name = req.get("class_name") or "Shout"
    n = node("Shout", [field("input_value")], [("out", ["Message"])])
    n["template"]["code"] = {"type": "code", "value": code, "show": True, "advanced": True}
    n["metadata"] = {"component_class_name": name}
    return {"type": name, "frontend_node": n}


def update(req):
    template = dict(req.get("template") or {})
    f, v = req.get("field"), req.get("field_value")
    if f in template and isinstance(template[f], dict):
        template[f] = dict(template[f], value=v)
    if v == "more":
        template["extra_field"] = field("extra_field")
    template["code"] = {"type": "code", "value": req.get("code"), "show": True}
    return {"frontend_node": {"display_name": "Shout", "template": template, "tool_mode": bool(req.get("tool_mode")),
                              "variables_seen": sorted((req.get("variables") or {}).keys())}}


def validate(req):
    code = req.get("code") or ""
    imports = ["No module named 'nonexistent'"] if "import nonexistent" in code else []
    return {"imports": {"errors": imports}, "function": {"errors": []}}


def handle(req):
    op = req.get("op")
    log(op, req.get("type") or req.get("class_name") or "-")
    if op == "hello":
        return {"protocol": 99 if BAD_PROTOCOL else 1, "worker": "fake", "version": "0"}
    if op == "list":
        return {"components": [] if NO_LIST else COMPONENTS}
    if op == "build":
        return build_type(req) if req.get("type") else build_code(req)
    if op == "describe":
        return describe(req)
    if op == "update":
        return update(req)
    if op == "validate":
        return validate(req)
    raise Fail(f"unknown op '{op}'")


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    request = json.loads(raw)
    try:
        resp = {"id": request.get("id"), "ok": True}
        resp.update(handle(request))
    except Fail as e:
        resp = {"id": request.get("id"), "ok": False, "error": e.error, "traceback": e.traceback}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
