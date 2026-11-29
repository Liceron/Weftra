"""weftra component worker for Langflow (lfx) custom components.

Embedded in the weftra binary and started as `<python> -I -c <this file>` when
WEFTRA_PYTHON_COMPONENTS is on. It speaks the component worker protocol (spec 10, section 2.8):
one JSON request per line on stdin, one JSON response per line on stdout, requests answered in order.
The worker exits when stdin closes. Everything user code prints goes to stderr (the server logs it), so
stdout carries protocol lines only.

This is NOT a sandbox: component code runs with the server's OS user and can do anything that user can.
"""

import asyncio
import importlib.metadata
import json
import math
import os
import sys
import traceback

PROTOCOL = 1
SUPPORTED = "text, numbers, bools, JSON, Message, Data, DataFrame"
MESSAGE_KEYS = (
    "text", "sender", "sender_name", "session_id", "context_id", "flow_id", "component_id", "timestamp",
    "files", "error", "edit", "properties", "category", "content_blocks", "id",
)


class WorkerError(Exception):
    """An error reported to the server without a Python traceback."""


def _protocol_stream():
    # Keep a private handle on the real stdout, then point fd 1 (and sys.stdout) at stderr so that
    # print() in component code, C extensions and lfx logging can never corrupt the protocol stream.
    fd = os.dup(1)
    os.dup2(2, 1)
    sys.stdout = sys.stderr
    return os.fdopen(fd, "w", encoding="utf-8", buffering=1)


def _lfx():
    import lfx  # noqa: F401  (fails clearly when the interpreter has no lfx)
    from lfx.custom.custom_component.component import Component
    from lfx.custom.eval import eval_custom_component_code
    from lfx.custom import utils as cu
    from lfx.schema.message import Message
    from lfx.schema.data import Data
    from lfx.schema.dataframe import DataFrame

    return Component, eval_custom_component_code, cu, Message, Data, DataFrame


# ---- values ---------------------------------------------------------------------------------------

def _json_safe(v):
    """A JSON-serialisable copy of plain data (non-finite floats become strings, unknown objects str())."""
    if v is None or isinstance(v, (bool, int, str)):
        return v
    if isinstance(v, float):
        return v if math.isfinite(v) else str(v)
    if isinstance(v, dict):
        return {str(k): _json_safe(x) for k, x in v.items()}
    if isinstance(v, (list, tuple, set)):
        return [_json_safe(x) for x in v]
    if hasattr(v, "model_dump"):
        try:
            return _json_safe(v.model_dump(mode="json"))
        except Exception:  # noqa: BLE001
            pass
    return str(v)


def decode(tv):
    """Wire value -> Python object handed to the component."""
    _, _, _, Message, Data, DataFrame = _lfx()
    if not isinstance(tv, dict) or "type" not in tv:
        raise WorkerError("malformed value: expected {type, value}")
    t, v = tv["type"], tv.get("value")
    if t in ("text", "number", "bool", "json", "secret"):
        return v
    if t == "null":
        return None
    if t == "list":
        return [decode(x) for x in (v or [])]
    if t == "message":
        fields = {k: x for k, x in (v or {}).items() if k in getattr(Message, "model_fields", {}) and x is not None}
        try:
            return Message(**fields)
        except Exception:  # noqa: BLE001
            return Message(text=str((v or {}).get("text", "")))
    if t == "data":
        v = v or {}
        return Data(data=v.get("data") or {}, text_key=v.get("text_key") or "text", default_value=v.get("default_value") or "")
    if t == "dataframe":
        return DataFrame(list(v or []))
    raise WorkerError(f"unsupported value type '{t}' (supported: {SUPPORTED})")


def encode(v, where):
    """Python object -> wire value; anything else is an error naming the type."""
    _, _, _, Message, Data, DataFrame = _lfx()
    try:
        import pandas
        frame_types = (DataFrame, pandas.DataFrame)
    except ImportError:  # pragma: no cover
        frame_types = (DataFrame,)
    if v is None:
        return {"type": "null"}
    if isinstance(v, bool):
        return {"type": "bool", "value": v}
    if isinstance(v, (int, float)):
        if isinstance(v, float) and not math.isfinite(v):
            return {"type": "text", "value": str(v)}
        return {"type": "number", "value": v}
    if isinstance(v, str):
        return {"type": "text", "value": v}
    if isinstance(v, Message):
        d = v.model_dump(mode="json")
        out = {k: _json_safe(d.get(k)) for k in MESSAGE_KEYS if d.get(k) not in (None, "")}
        text = getattr(v, "text", "")
        out["text"] = text if isinstance(text, str) else ("" if text is None else str(text))
        return {"type": "message", "value": out}
    if isinstance(v, frame_types):
        rows = v.to_dict(orient="records")
        return {"type": "dataframe", "value": _json_safe(rows)}
    if isinstance(v, Data):
        return {"type": "data", "value": {"data": _json_safe(v.data), "text_key": v.text_key or "text", "default_value": v.default_value or ""}}
    if isinstance(v, (list, tuple)):
        if any(isinstance(x, (Message, Data)) or isinstance(x, frame_types) for x in v):
            return {"type": "list", "value": [encode(x, where) for x in v]}
        return {"type": "json", "value": _json_safe(list(v))}
    if isinstance(v, dict):
        return {"type": "json", "value": _json_safe(v)}
    cls = type(v)
    raise WorkerError(
        f"{where} returned a value of type '{cls.__module__}.{cls.__qualname__}', which cannot cross the "
        f"component worker boundary (supported: {SUPPORTED})"
    )


# ---- ops ------------------------------------------------------------------------------------------

def _class_name(req):
    name = req.get("class_name")
    if isinstance(name, str) and name and name != "CustomComponent":
        return name
    return None


def _template_node(req):
    Component, _, cu, _, _, _ = _lfx()
    code = req.get("code")
    if not isinstance(code, str) or not code.strip():
        raise WorkerError("no component code was given")
    comp = Component(_code=code)
    try:
        node, inst = cu.build_custom_component_template(comp, user_id=req.get("user_id"), class_name=_class_name(req))
    except TypeError:  # older lfx without class_name
        node, inst = cu.build_custom_component_template(comp, user_id=req.get("user_id"))
    return code, node, inst


async def op_describe(req):
    Component, _, cu, _, _, _ = _lfx()
    _, node, inst = _template_node(req)
    if isinstance(req.get("frontend_node"), dict) and hasattr(inst, "update_frontend_node"):
        node = await inst.update_frontend_node(node, req["frontend_node"])
    if isinstance(inst, Component):
        await inst.run_and_validate_update_outputs(frontend_node=node, field_name="tool_mode", field_value=node.get("tool_mode", False))
    return {"type": cu.get_instance_name(inst), "frontend_node": _json_safe(node)}


def _parse_param(value, input_type):
    if value == "":
        return {} if input_type == "DictInput" else value
    try:
        if input_type == "IntInput":
            return int(value) if value is not None else None
        if input_type == "FloatInput":
            return float(value) if value is not None else None
    except (TypeError, ValueError):
        return value
    if input_type == "DictInput":
        if isinstance(value, dict):
            return value
        try:
            parsed = json.loads(value) if value is not None else {}
            return parsed if isinstance(parsed, dict) else {}
        except (TypeError, ValueError):
            return {}
    return value


async def op_update(req):
    Component, _, cu, _, _, _ = _lfx()
    from lfx.schema.dotdict import dotdict

    code, node, inst = _template_node(req)
    template = req.get("template") if isinstance(req.get("template"), dict) else {}
    field = req.get("field") or None
    field_value = req.get("field_value")
    node["tool_mode"] = bool(req.get("tool_mode", False))
    variables = req.get("variables") if isinstance(req.get("variables"), dict) else {}
    if hasattr(inst, "set_attributes"):
        params = {}
        for key, fd in template.items():
            if isinstance(fd, dict):
                value = fd.get("value")
                if fd.get("load_from_db") and value:
                    value = variables.get(key)  # resolved by the server for the caller, else None
                params[key] = _parse_param(value, str(fd.get("_input_type")))
        if isinstance(inst, Component):
            inst.set_attributes(params)
    build_config = dotdict(template)
    await cu.update_component_build_config(inst, build_config=build_config, field_value=field_value, field_name=field)
    if not (isinstance(build_config.get("code"), dict) and build_config["code"].get("value")):
        build_config = cu.add_code_field_to_build_config(build_config, code)
    node["template"] = build_config
    if isinstance(inst, Component):
        await inst.run_and_validate_update_outputs(frontend_node=node, field_name=field, field_value=field_value)
    return {"frontend_node": _json_safe(node)}


async def op_validate(req):
    from lfx.custom.validate import validate_code

    errors = validate_code(req.get("code") or "")
    return {"imports": _json_safe(errors.get("imports", {"errors": []})), "function": _json_safe(errors.get("function", {"errors": []}))}


async def op_build(req):
    Component, eval_code, _, _, _, _ = _lfx()
    code = req.get("code")
    if not isinstance(code, str) or not code.strip():
        raise WorkerError("this worker builds code components only; no code was given")
    cls = eval_code(code, _class_name(req))
    params = {k: decode(v) for k, v in (req.get("inputs") or {}).items()}
    obj = cls(_user_id=req.get("user_id"), _parameters=dict(params), _id=req.get("vertex_id") or None)
    if req.get("session_id"):
        try:
            obj._session_id = req["session_id"]
        except Exception:  # noqa: BLE001
            pass
    outputs = {}
    names = [n for n in (req.get("output_names") or []) if isinstance(n, str)]
    if isinstance(obj, Component):
        obj.set_attributes(params)
        if hasattr(obj, "_pre_run_setup_if_needed"):
            obj._pre_run_setup_if_needed()
        omap = getattr(obj, "_outputs_map", {})
        for name in names:
            out = omap.get(name)
            if out is None:
                raise WorkerError(f"the component has no output named '{name}'")
            obj._current_output = name
            # the edge value (Langflow sanitises only the display copy)
            outputs[name] = encode(await obj._get_output_result(out), f"output '{name}'")
    else:  # legacy CustomComponent: one build(**params) result
        params.pop("code", None)
        result = obj.build(**params)
        if asyncio.iscoroutine(result):
            result = await result
        for name in names[:1] or ["output"]:
            outputs[name] = encode(result, f"output '{name}'")
    status = getattr(obj, "status", None)
    return {"outputs": outputs, "status": None if status is None else _json_safe(status)}


async def op_hello(_req):
    try:
        version = importlib.metadata.version("lfx")
    except importlib.metadata.PackageNotFoundError:
        version = None
    _lfx()
    return {"protocol": PROTOCOL, "worker": "lfx", "version": version, "ops": ["hello", "list", "describe", "update", "validate", "build"]}


async def op_list(_req):
    return {"components": []}


OPS = {"hello": op_hello, "list": op_list, "describe": op_describe, "update": op_update, "validate": op_validate, "build": op_build}


def _error_detail(exc):
    # FastAPI HTTPException raised by lfx's template builder carries {error, traceback} in `detail`
    detail = getattr(exc, "detail", None)
    if isinstance(detail, dict) and detail.get("error"):
        return str(detail["error"]), str(detail.get("traceback") or traceback.format_exc())
    if isinstance(exc, WorkerError):
        return str(exc), ""
    return f"{type(exc).__name__}: {exc}", traceback.format_exc()


def main():
    out = _protocol_stream()
    loop = asyncio.new_event_loop()
    asyncio.set_event_loop(loop)
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        rid = None
        try:
            req = json.loads(line)
            rid = req.get("id")
            handler = OPS.get(req.get("op"))
            if handler is None:
                raise WorkerError(f"unknown op '{req.get('op')}'")
            resp = {"id": rid, "ok": True}
            resp.update(loop.run_until_complete(handler(req)))
        except Exception as exc:  # noqa: BLE001
            error, tb = _error_detail(exc)
            resp = {"id": rid, "ok": False, "error": error, "traceback": tb}
        try:
            payload = json.dumps(resp, allow_nan=False)
        except (TypeError, ValueError) as exc:
            payload = json.dumps({"id": rid, "ok": False, "error": f"response is not serialisable: {exc}", "traceback": ""})
        out.write(payload + "\n")
        out.flush()


main()
