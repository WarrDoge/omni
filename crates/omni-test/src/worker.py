"""Embedded zero-dependency Python test execution worker for `omni test`.

Communicates with the Rust coordinator over newline-delimited JSON on private duplicated
file descriptors while isolating fd 0 (stdin -> devnull) and fd 1 (stdout -> stderr/capture).
"""

from __future__ import annotations

import asyncio
import contextlib
import importlib.util
import inspect
import io
import itertools
import json
import logging
import math
import os
import pathlib
import re
import shutil
import signal
import sys
import tempfile
import time
import traceback
import types
import unittest
import warnings


class _Skipped(BaseException):
    def __init__(self, reason: str = "") -> None:
        super().__init__(reason)
        self.reason = reason


class _XFailed(BaseException):
    def __init__(self, reason: str = "") -> None:
        super().__init__(reason)
        self.reason = reason


class _Failed(AssertionError):
    pass


class _MarkDecorator:
    def __init__(self, name: str, args: tuple = (), kwargs: dict | None = None) -> None:
        self.name = name
        self.args = args
        self.kwargs = dict(kwargs or {})

    def __call__(self, *args, **kwargs):
        if len(args) == 1 and not kwargs and (inspect.isfunction(args[0]) or inspect.isclass(args[0])):
            obj = args[0]
            marks = list(getattr(obj, "_omni_marks", ()))
            marks.append(self)
            obj._omni_marks = marks
            pytestmarks = list(getattr(obj, "pytestmark", ()))
            pytestmarks.append(self)
            obj.pytestmark = pytestmarks
            return obj
        return _MarkDecorator(self.name, args, kwargs)


class _MarkGenerator:
    def __getattr__(self, name: str) -> _MarkDecorator:
        if name.startswith("_"):
            raise AttributeError(name)
        return _MarkDecorator(name)


class _ParamSet:
    def __init__(self, values: tuple, marks=(), id: str | None = None) -> None:
        self.values = values
        if isinstance(marks, (list, tuple)):
            self.marks = list(marks)
        elif marks:
            self.marks = [marks]
        else:
            self.marks = []
        self.id = id


class _ExceptionInfo:
    def __init__(self) -> None:
        self.type = None
        self.value = None
        self.tb = None


class _RaisesContext:
    def __init__(self, expected, match: str | None = None) -> None:
        self.expected = expected
        self.match = match
        self.excinfo = _ExceptionInfo()

    def __enter__(self) -> _ExceptionInfo:
        return self.excinfo

    def __exit__(self, exc_type, exc_val, exc_tb) -> bool:
        if exc_type is None:
            raise AssertionError(f"DID NOT RAISE {self.expected}")
        if not issubclass(exc_type, self.expected):
            return False
        self.excinfo.type = exc_type
        self.excinfo.value = exc_val
        self.excinfo.tb = exc_tb
        if self.match is not None and not re.search(self.match, str(exc_val)):
            raise AssertionError(
                f"Regex pattern {self.match!r} did not match {str(exc_val)!r}"
            )
        return True


class _WarnsContext:
    def __init__(self, expected=Warning, match: str | None = None) -> None:
        self.expected = expected
        self.match = match
        self._ctx = warnings.catch_warnings(record=True)
        self.list = []

    def __enter__(self):
        self.list = self._ctx.__enter__()
        warnings.simplefilter("always")
        return self.list

    def __exit__(self, exc_type, exc_val, exc_tb) -> bool:
        self._ctx.__exit__(exc_type, exc_val, exc_tb)
        if exc_type is not None:
            return False
        matched = [
            record for record in self.list
            if issubclass(record.category, self.expected)
            and (self.match is None or re.search(self.match, str(record.message)))
        ]
        if not matched:
            raise AssertionError(f"DID NOT WARN {self.expected}")
        return False


class _Approx:
    def __init__(self, expected, rel: float | None = None, abs: float | None = None, nan_ok: bool = False) -> None:
        self.expected = expected
        self.rel = 1e-6 if rel is None else rel
        self.abs = 1e-12 if abs is None else abs
        self.nan_ok = nan_ok

    def _eq_scalar(self, actual, expected) -> bool:
        if isinstance(actual, bool) or isinstance(expected, bool):
            return actual == expected
        if math.isnan(actual) and math.isnan(expected):
            return self.nan_ok
        if math.isinf(actual) or math.isinf(expected):
            return actual == expected
        tol = max(self.abs, self.rel * abs(expected))
        return abs(actual - expected) <= tol

    def __eq__(self, actual) -> bool:
        if isinstance(self.expected, dict) and isinstance(actual, dict):
            if set(self.expected.keys()) != set(actual.keys()):
                return False
            return all(self._eq_scalar(actual[k], v) for k, v in self.expected.items())
        if isinstance(self.expected, (list, tuple)) and isinstance(actual, (list, tuple)):
            if len(self.expected) != len(actual):
                return False
            return all(self._eq_scalar(a, e) for a, e in zip(actual, self.expected))
        try:
            return self._eq_scalar(actual, self.expected)
        except TypeError:
            return False

    def __repr__(self) -> str:
        return f"approx({self.expected!r} ± {self.rel})"


class MonkeyPatch:
    _NOTSET = object()

    def __init__(self) -> None:
        self._setattr_undo: list[tuple] = []
        self._setitem_undo: list[tuple] = []
        self._cwd: str | None = None
        self._syspath_undo: list[str] | None = None

    def setattr(self, target, name, value=_NOTSET, raising: bool = True) -> None:
        if value is self._NOTSET:
            if not isinstance(target, str) or "." not in target:
                raise TypeError("use setattr(target, name, value) or setattr('pkg.mod.attr', value)")
            dotted, value = target, name
            mod_name, attr_name = dotted.rsplit(".", 1)
            target = __import__(mod_name, fromlist=[attr_name])
            name = attr_name
        old = getattr(target, name, self._NOTSET)
        if raising and old is self._NOTSET:
            raise AttributeError(f"{target!r} has no attribute {name!r}")
        self._setattr_undo.append((target, name, old))
        setattr(target, name, value)

    def delattr(self, target, name=_NOTSET, raising: bool = True) -> None:
        if name is self._NOTSET and isinstance(target, str) and "." in target:
            mod_name, attr_name = target.rsplit(".", 1)
            target = __import__(mod_name, fromlist=[attr_name])
            name = attr_name
        old = getattr(target, name, self._NOTSET)
        if old is self._NOTSET:
            if raising:
                raise AttributeError(f"{target!r} has no attribute {name!r}")
            return
        self._setattr_undo.append((target, name, old))
        delattr(target, name)

    def setitem(self, dic, name, value) -> None:
        old = dic.get(name, self._NOTSET)
        self._setitem_undo.append((dic, name, old))
        dic[name] = value

    def delitem(self, dic, name, raising: bool = True) -> None:
        if name not in dic:
            if raising:
                raise KeyError(name)
            return
        self._setitem_undo.append((dic, name, dic[name]))
        del dic[name]

    def setenv(self, name: str, value: str, prepend: str | None = None) -> None:
        value = str(value)
        if prepend and name in os.environ:
            value = value + prepend + os.environ[name]
        self.setitem(os.environ, name, value)

    def delenv(self, name: str, raising: bool = True) -> None:
        self.delitem(os.environ, name, raising=raising)

    def chdir(self, path) -> None:
        if self._cwd is None:
            self._cwd = os.getcwd()
        os.chdir(os.fspath(path))

    def syspath_prepend(self, path) -> None:
        if self._syspath_undo is None:
            self._syspath_undo = list(sys.path)
        sys.path.insert(0, os.fspath(path))

    def undo(self) -> None:
        for target, name, old in reversed(self._setattr_undo):
            if old is self._NOTSET:
                if hasattr(target, name):
                    delattr(target, name)
            else:
                setattr(target, name, old)
        self._setattr_undo.clear()

        for dic, name, old in reversed(self._setitem_undo):
            if old is self._NOTSET:
                dic.pop(name, None)
            else:
                dic[name] = old
        self._setitem_undo.clear()

        if self._cwd is not None:
            os.chdir(self._cwd)
            self._cwd = None

        if self._syspath_undo is not None:
            sys.path[:] = self._syspath_undo
            self._syspath_undo = None


_SCOPE_RANK = {"session": 3, "module": 2, "class": 1, "function": 0}
_BUILTIN_SCOPES = {
    "tmp_path": "function",
    "tmp_path_factory": "session",
    "monkeypatch": "function",
    "capsys": "function",
    "capfd": "function",
    "caplog": "function",
    "request": "function",
}


class _FixtureDef:
    def __init__(self, func, scope: str = "function", params=None, autouse: bool = False, ids=None, name: str | None = None) -> None:
        self.func = func
        self.scope = scope if scope in _SCOPE_RANK else "function"
        self.params = list(params) if params is not None else None
        self.autouse = autouse
        self.ids = ids
        self.name = name or func.__name__


def _fixture_decorator(func=None, *, scope: str = "function", params=None, autouse: bool = False, ids=None, name: str | None = None):
    def wrap(target):
        target._omni_fixture = _FixtureDef(target, scope=scope, params=params, autouse=autouse, ids=ids, name=name)
        return target
    if func is not None and callable(func):
        return wrap(func)
    return wrap


def _skip(reason: str = "") -> None:
    raise _Skipped(reason)


_skip.Exception = _Skipped


def _fail(reason: str = "") -> None:
    raise _Failed(reason)


def _xfail(reason: str = "") -> None:
    raise _XFailed(reason)


_xfail.Exception = _XFailed


def _importorskip(modname: str, minversion: str | None = None, reason: str | None = None):
    try:
        return __import__(modname)
    except ImportError as exc:
        raise _Skipped(reason or f"could not import {modname!r}: {exc}") from exc


def _param(*values, marks=(), id: str | None = None) -> _ParamSet:
    return _ParamSet(values, marks=marks, id=id)


_SKIP_EXC_TYPES: tuple[type[BaseException], ...] = (_Skipped, unittest.SkipTest)
_XFAIL_EXC_TYPES: tuple[type[BaseException], ...] = (_XFailed,)


def _install_compat_module() -> None:
    global _SKIP_EXC_TYPES, _XFAIL_EXC_TYPES

    mod = types.ModuleType("omni_test")
    mod.__version__ = "0.0.0-omni"
    mod.mark = _MarkGenerator()
    mod.fixture = _fixture_decorator
    mod.raises = _RaisesContext
    mod.warns = _WarnsContext
    mod.approx = _Approx
    mod.skip = _skip
    mod.fail = _fail
    mod.xfail = _xfail
    mod.importorskip = _importorskip
    mod.param = _param
    mod.MonkeyPatch = MonkeyPatch
    sys.modules["omni_test"] = mod

    if "pytest" not in sys.modules:
        try:
            real_pytest = __import__("pytest")
            skip_exc = getattr(getattr(real_pytest, "skip", None), "Exception", None)
            if isinstance(skip_exc, type) and issubclass(skip_exc, BaseException):
                _SKIP_EXC_TYPES = (_Skipped, unittest.SkipTest, skip_exc)
            xfail_exc = getattr(getattr(real_pytest, "xfail", None), "Exception", None)
            if isinstance(xfail_exc, type) and issubclass(xfail_exc, BaseException):
                _XFAIL_EXC_TYPES = (_XFailed, xfail_exc)
        except ImportError:
            sys.modules["pytest"] = mod


class _CaptureResult:
    def __init__(self, out: str, err: str) -> None:
        self.out = out
        self.err = err

    def __iter__(self):
        yield self.out
        yield self.err


class _CapsysFixture:
    def __init__(self, stdout_buf: io.StringIO, stderr_buf: io.StringIO) -> None:
        self._out = stdout_buf
        self._err = stderr_buf
        self._out_pos = 0
        self._err_pos = 0

    def readouterr(self) -> _CaptureResult:
        self._out.seek(self._out_pos)
        out = self._out.read()
        self._out_pos = self._out.tell()
        self._err.seek(self._err_pos)
        err = self._err.read()
        self._err_pos = self._err.tell()
        return _CaptureResult(out, err)


class _CaplogHandler(logging.Handler):
    def __init__(self) -> None:
        super().__init__()
        self.records: list[logging.LogRecord] = []

    def emit(self, record: logging.LogRecord) -> None:
        self.records.append(record)


class _CaplogFixture:
    def __init__(self) -> None:
        self.handler = _CaplogHandler()
        self._root = logging.getLogger()
        self._old_level = self._root.level
        self._root.addHandler(self.handler)

    @property
    def records(self) -> list[logging.LogRecord]:
        return self.handler.records

    @property
    def messages(self) -> list[str]:
        return [record.getMessage() for record in self.handler.records]

    @property
    def text(self) -> str:
        return "\n".join(self.messages)

    def set_level(self, level, logger: str | None = None) -> None:
        logging.getLogger(logger).setLevel(level)

    @contextlib.contextmanager
    def at_level(self, level, logger: str | None = None):
        target = logging.getLogger(logger)
        old = target.level
        target.setLevel(level)
        try:
            yield
        finally:
            target.setLevel(old)

    def clear(self) -> None:
        self.handler.records.clear()

    def close(self) -> None:
        self._root.removeHandler(self.handler)
        self._root.setLevel(self._old_level)


class _TmpPathFactory:
    def __init__(self, base: pathlib.Path) -> None:
        self._base = base
        self._counter = 0

    def mktemp(self, basename: str, numbered: bool = True) -> pathlib.Path:
        safe = re.sub(r"[^A-Za-z0-9._-]", "_", basename)
        if numbered:
            path = self._base / f"{safe}{self._counter}"
            self._counter += 1
        else:
            path = self._base / safe
        path.mkdir(parents=True, exist_ok=True)
        return path

    def getbasetemp(self) -> pathlib.Path:
        return self._base


_NO_PARAM = object()


class _FixtureRequest:
    def __init__(self, node_id: str, fixturename: str, param=_NO_PARAM) -> None:
        self.node = types.SimpleNamespace(nodeid=node_id, name=node_id.rsplit("::", 1)[-1])
        self.fixturename = fixturename
        if param is not _NO_PARAM:
            self.param = param
        self._finalizers: list = []

    def addfinalizer(self, fin) -> None:
        self._finalizers.append(fin)

    def _run_finalizers(self) -> list[BaseException]:
        errors: list[BaseException] = []
        for fin in reversed(self._finalizers):
            try:
                fin()
            except Exception as exc:
                errors.append(exc)
        self._finalizers.clear()
        return errors


def _extract_fixture_def(obj) -> _FixtureDef | None:
    if hasattr(obj, "_omni_fixture"):
        return obj._omni_fixture
    # Interoperate with pytest < 8.4 (`_pytestfixturefunction`) and pytest 8.4+ (`_fixture_function_marker`).
    for attr in ("_fixture_function_marker", "_pytestfixturefunction"):
        marker = getattr(obj, attr, None)
        if marker is not None:
            func = getattr(obj, "_get_wrapped_function", None)
            if callable(func):
                func = func()
            else:
                func = getattr(obj, "__wrapped__", obj)
            return _FixtureDef(
                func,
                scope=getattr(marker, "scope", "function"),
                params=getattr(marker, "params", None),
                autouse=getattr(marker, "autouse", False),
                ids=getattr(marker, "ids", None),
                name=getattr(marker, "name", None) or getattr(func, "__name__", None),
            )
    return None


def _extract_marks(obj) -> list:
    marks = []
    seen = set()
    for attr in ("_omni_marks", "pytestmark"):
        val = getattr(obj, attr, None)
        if val is None:
            continue
        items = val if isinstance(val, (list, tuple)) else [val]
        for item in items:
            if id(item) not in seen:
                seen.add(id(item))
                marks.append(item)
    return marks


def _mark_name(mark) -> str:
    return getattr(mark, "name", "")


def _mark_args(mark) -> tuple:
    return tuple(getattr(mark, "args", ()))


def _mark_kwargs(mark) -> dict:
    return dict(getattr(mark, "kwargs", {}))


def _expand_parametrize(marks: list) -> list[tuple[dict, str, list, set[str]]]:
    """Returns a list of (arg_values_dict, id_suffix, extra_marks, indirect_names)."""
    param_marks = [m for m in marks if _mark_name(m) == "parametrize"]
    if not param_marks:
        return [({}, "", [], set())]

    axes = []
    for mark in reversed(param_marks):
        args = _mark_args(mark)
        kwargs = _mark_kwargs(mark)
        argnames = args[0] if len(args) > 0 else kwargs["argnames"]
        argvalues = args[1] if len(args) > 1 else kwargs["argvalues"]
        ids = kwargs.get("ids")
        indirect = kwargs.get("indirect", False)

        if isinstance(argnames, str):
            names = [n.strip() for n in argnames.split(",") if n.strip()]
        else:
            names = [str(n).strip() for n in argnames]

        if indirect is True:
            axis_indirect = set(names)
        elif indirect is False or indirect is None:
            axis_indirect = set()
        else:
            axis_indirect = {str(n) for n in indirect}

        entries = []
        for idx, raw in enumerate(argvalues):
            extra_marks = []
            custom_id = None
            if isinstance(raw, _ParamSet):
                vals = raw.values
                extra_marks = list(raw.marks)
                custom_id = raw.id
            elif type(raw).__name__ == "ParameterSet" and hasattr(raw, "values"):
                vals = tuple(raw.values)
                extra_marks = list(getattr(raw, "marks", ()))
                custom_id = getattr(raw, "id", None)
            elif len(names) == 1:
                vals = (raw,)
            else:
                vals = tuple(raw)

            if len(vals) != len(names):
                raise ValueError(
                    f"parametrize expected {len(names)} values for {names}, got {len(vals)}"
                )

            if custom_id is not None:
                entry_id = str(custom_id)
            elif callable(ids):
                entry_id = str(ids(vals[0] if len(vals) == 1 else vals))
            elif isinstance(ids, (list, tuple)) and idx < len(ids):
                entry_id = str(ids[idx])
            else:
                entry_id = "-".join(_format_param_id(v) for v in vals)

            entries.append((dict(zip(names, vals)), entry_id, extra_marks, axis_indirect))
        axes.append(entries)

    combined = []
    for combo in itertools.product(*axes):
        merged_vals: dict = {}
        id_parts: list[str] = []
        extra_marks: list = []
        indirect_names: set[str] = set()
        for vals, entry_id, emarks, ind in combo:
            merged_vals.update(vals)
            id_parts.append(entry_id)
            extra_marks.extend(emarks)
            indirect_names.update(ind)
        combined.append((merged_vals, "-".join(id_parts), extra_marks, indirect_names))
    return combined


def _collect_fixture_param_combinations(
    param_names: list[str],
    fixtures: dict[str, _FixtureDef],
    direct_params: set[str],
) -> list[tuple[dict[str, tuple[int, object]], str]]:
    """Expands `@fixture(params=[...])` across transitive fixture dependencies."""
    ordered: list[str] = []
    visited: set[str] = set()

    def visit(name: str) -> None:
        if name in visited or name in direct_params:
            return
        visited.add(name)
        fdef = fixtures.get(name)
        if fdef is None:
            return
        try:
            sig = inspect.signature(fdef.func)
            for pname in sig.parameters:
                if pname != "self":
                    visit(pname)
        except (TypeError, ValueError):
            pass
        if fdef.params is not None:
            ordered.append(name)

    for pname in param_names:
        visit(pname)

    if not ordered:
        return [({}, "")]

    axes = []
    for fname in ordered:
        fdef = fixtures[fname]
        axis_entries = []
        for idx, val in enumerate(fdef.params or []):
            if callable(fdef.ids):
                label = str(fdef.ids(val))
            elif isinstance(fdef.ids, (list, tuple)) and idx < len(fdef.ids):
                label = str(fdef.ids[idx])
            else:
                label = _format_param_id(val)
            axis_entries.append((fname, idx, val, label))
        axes.append(axis_entries)

    combos = []
    for combo in itertools.product(*axes):
        mapping: dict[str, tuple[int, object]] = {}
        labels: list[str] = []
        for fname, idx, val, label in combo:
            mapping[fname] = (idx, val)
            labels.append(label)
        combos.append((mapping, "-".join(labels)))
    return combos


def _format_param_id(value) -> str:
    if isinstance(value, (int, float, bool, str)) or value is None:
        return str(value)
    return type(value).__name__


def _read_failing_source_line(exc_tb) -> str | None:
    """Reads the source line of the innermost failure frame without re-evaluating side effects."""
    tb = exc_tb
    while tb is not None and tb.tb_next is not None:
        tb = tb.tb_next
    if tb is None:
        return None
    filename = tb.tb_frame.f_code.co_filename
    lineno = tb.tb_lineno
    try:
        with open(filename, encoding="utf-8") as fh:
            lines = fh.readlines()
        if 1 <= lineno <= len(lines):
            return lines[lineno - 1].strip()
    except OSError:
        return None
    return None


def _extract_exception_notes(exc_val) -> list[str]:
    raw_notes = getattr(exc_val, "__notes__", None)
    if not raw_notes:
        return []
    notes: list[str] = []
    for note in raw_notes:
        text = str(note)
        if text:
            notes.append(text)
    return notes


def _format_traceback(exc_type, exc_val, exc_tb, tb_style: str) -> str:
    sub_exceptions = getattr(exc_val, "exceptions", None)
    if isinstance(sub_exceptions, tuple) and sub_exceptions:
        return _format_exception_group(exc_type, exc_val, exc_tb, sub_exceptions, tb_style)

    source_line = None
    if issubclass(exc_type, AssertionError) and not str(exc_val) and exc_tb is not None:
        source_line = _read_failing_source_line(exc_tb)
    notes = _extract_exception_notes(exc_val)

    if tb_style == "line":
        tb = exc_tb
        while tb is not None and tb.tb_next is not None:
            tb = tb.tb_next
        loc = f"{tb.tb_frame.f_code.co_filename}:{tb.tb_lineno}: " if tb is not None else ""
        detail = str(exc_val) or source_line or ""
        header = f"{loc}{exc_type.__name__}: {detail}" if detail else f"{loc}{exc_type.__name__}"
        if notes:
            return "\n".join([header, *notes])
        return header

    frames = traceback.extract_tb(exc_tb)
    worker_file = os.path.abspath(__file__) if "__file__" in globals() else ""
    filtered = [
        f for f in frames
        if f.filename not in ("<omni-worker>", "<string>") and os.path.abspath(f.filename) != worker_file
    ]

    if tb_style == "short":
        lines = []
        for frame in filtered:
            lines.append(f"{frame.filename}:{frame.lineno}: in {frame.name}")
            if frame.line:
                lines.append(f"    {frame.line}")
        detail = str(exc_val) or source_line or ""
        lines.append(f"E   {exc_type.__name__}: {detail}" if detail else f"E   {exc_type.__name__}")
        for note in notes:
            for note_line in note.splitlines():
                lines.append(f"    {note_line}")
        return "\n".join(lines)

    formatted = "".join(traceback.format_list(filtered))
    tail = "".join(traceback.format_exception_only(exc_type, exc_val)).rstrip()
    if source_line:
        tail = f"{tail}\nE   {source_line}"
    return f"{formatted}{tail}".rstrip()


def _format_exception_group(exc_type, exc_val, exc_tb, sub_exceptions: tuple, tb_style: str) -> str:
    frames = traceback.extract_tb(exc_tb)
    worker_file = os.path.abspath(__file__) if "__file__" in globals() else ""
    filtered = [
        f for f in frames
        if f.filename not in ("<omni-worker>", "<string>") and os.path.abspath(f.filename) != worker_file
    ]

    lines: list[str] = []
    if tb_style == "short":
        for frame in filtered:
            lines.append(f"{frame.filename}:{frame.lineno}: in {frame.name}")
            if frame.line:
                lines.append(f"    {frame.line}")
        lines.append(f"E   {exc_type.__name__}: {exc_val}")
    elif tb_style == "line":
        lines.append(f"{exc_type.__name__}: {exc_val}")
    else:
        formatted = "".join(traceback.format_list(filtered)).rstrip()
        if formatted:
            lines.append(formatted)
        lines.append(f"{exc_type.__name__}: {exc_val}")

    for note in _extract_exception_notes(exc_val):
        for note_line in note.splitlines():
            lines.append(f"    {note_line}")

    total = len(sub_exceptions)
    for idx, sub in enumerate(sub_exceptions, start=1):
        lines.append(f"+- Sub-exception {idx}/{total} ---")
        sub_text = _format_traceback(type(sub), sub, sub.__traceback__, tb_style)
        for sub_line in sub_text.splitlines():
            lines.append(f"| {sub_line}")
    return "\n".join(lines)


_HYPOTHESIS_APPLIED_KEY: str | None = None


def _has_hypothesis_config(hyp_cfg: dict | None) -> bool:
    if not hyp_cfg:
        return False
    return any([
        hyp_cfg.get("profile"),
        hyp_cfg.get("verbosity"),
        hyp_cfg.get("show_statistics"),
        hyp_cfg.get("seed") is not None,
        hyp_cfg.get("explain"),
        hyp_cfg.get("max_examples") is not None,
        hyp_cfg.get("deadline_ms") is not None,
        hyp_cfg.get("deadline_disabled"),
        hyp_cfg.get("derandomize") is not None,
        hyp_cfg.get("database") is not None,
    ])


def _configure_hypothesis(hyp_cfg: dict | None) -> None:
    global _HYPOTHESIS_APPLIED_KEY

    if not _has_hypothesis_config(hyp_cfg):
        return
    cfg_key = json.dumps(hyp_cfg, sort_keys=True)
    if _HYPOTHESIS_APPLIED_KEY == cfg_key:
        return

    try:
        import hypothesis
        from hypothesis import Phase, Verbosity, core, settings
    except ImportError as exc:
        raise RuntimeError(
            "Hypothesis options are configured, but `hypothesis` is not installed in the test environment"
        ) from exc

    profile = hyp_cfg.get("profile")
    if profile:
        settings.load_profile(profile)

    overrides: dict = {}
    verbosity_name = hyp_cfg.get("verbosity")
    if verbosity_name and verbosity_name != settings.default.verbosity.name:
        overrides["verbosity"] = Verbosity[verbosity_name]
    if hyp_cfg.get("explain") and Phase.explain not in settings.default.phases:
        overrides["phases"] = (*settings.default.phases, Phase.explain)
    if hyp_cfg.get("max_examples") is not None:
        overrides["max_examples"] = int(hyp_cfg["max_examples"])
    if hyp_cfg.get("deadline_disabled"):
        overrides["deadline"] = None
    elif hyp_cfg.get("deadline_ms") is not None:
        overrides["deadline"] = int(hyp_cfg["deadline_ms"])
    if hyp_cfg.get("derandomize") is not None:
        overrides["derandomize"] = bool(hyp_cfg["derandomize"])
    database = hyp_cfg.get("database")
    if database is not None:
        if str(database).lower() == "none":
            overrides["database"] = None
        else:
            from hypothesis.database import DirectoryBasedExampleDatabase

            overrides["database"] = DirectoryBasedExampleDatabase(str(database))

    if overrides:
        derived_name = f"{settings.get_current_profile_name()}-omni"
        settings.register_profile(derived_name, **overrides)
        settings.load_profile(derived_name)

    seed = hyp_cfg.get("seed")
    if seed is not None:
        try:
            seed_val: int | str = int(seed)
        except (TypeError, ValueError):
            seed_val = str(seed)
        core.global_force_seed = seed_val

    _ = hypothesis
    _HYPOTHESIS_APPLIED_KEY = cfg_key


def _is_hypothesis_test_obj(obj) -> bool:
    if "hypothesis" not in sys.modules:
        return False
    return bool(getattr(obj, "is_hypothesis_test", False))


def _is_hypothesis_testcase_class(cls) -> bool:
    if "hypothesis" not in sys.modules or not isinstance(cls, type):
        return False
    if getattr(cls, "is_hypothesis_test", False):
        return True
    run_test = getattr(cls, "runTest", None)
    if getattr(run_test, "is_hypothesis_test", False):
        return True
    try:
        from hypothesis.stateful import GenericStateMachine

        sm = getattr(cls, "state_machine_class", None)
        if isinstance(sm, type) and issubclass(sm, GenericStateMachine):
            return True
    except Exception:
        pass
    return False


def _check_misplaced_hypothesis_decorators(node_id: str, obj) -> None:
    if "hypothesis" not in sys.modules or _is_hypothesis_test_obj(obj):
        return
    from hypothesis.errors import InvalidArgument

    if getattr(obj, "is_hypothesis_strategy_function", False):
        raise InvalidArgument(
            f"{node_id} is a function that returns a Hypothesis strategy, "
            "not a test function. Use @given instead of @composite."
        )
    for name, attr in (
        ("example", "hypothesis_explicit_examples"),
        ("seed", "_hypothesis_internal_use_seed"),
        ("settings", "_hypothesis_internal_settings_applied"),
        ("reproduce_example", "_hypothesis_internal_use_reproduce_failure"),
    ):
        if hasattr(obj, attr):
            raise InvalidArgument(
                f"Using `@{name}` on a test without `@given` has no effect."
            )


@contextlib.contextmanager
def _hypothesis_run_context(
    node_id: str,
    target,
    is_parametrized: bool,
    capture: bool,
    stdout_buf: io.StringIO,
    show_statistics: bool,
):
    stats_holder: list[str] = []
    if "hypothesis" not in sys.modules:
        yield stats_holder
        return

    is_hyp = _is_hypothesis_test_obj(target)
    if is_hyp and is_parametrized:
        from hypothesis import HealthCheck, settings as Settings

        fn = getattr(target, "__func__", target)
        current_settings = getattr(fn, "_hypothesis_internal_use_settings", Settings.default)
        unwrapped = getattr(fn, "_hypothesis_internal_unwrapped_settings", current_settings)
        fn._hypothesis_internal_unwrapped_settings = unwrapped
        fn._hypothesis_internal_use_settings = Settings(
            parent=unwrapped,
            suppress_health_check={HealthCheck.differing_executors}
            | set(unwrapped.suppress_health_check),
        )
        hyp_handle = getattr(target, "hypothesis", None)
        inner_test = getattr(hyp_handle, "inner_test", None)
        if inner_test is not None:
            inner_test._hypothesis_internal_add_digest = node_id.encode()

    from hypothesis.reporting import default as default_reporter, with_reporter
    from hypothesis.statistics import collector, describe_statistics

    def _reporter(msg) -> None:
        text = msg if isinstance(msg, str) else repr(msg)
        if capture:
            stdout_buf.write(text + "\n")
        else:
            default_reporter(msg)

    def _note_statistics(stats: dict) -> None:
        stats["nodeid"] = node_id
        stats_holder.append(describe_statistics(stats))

    with contextlib.ExitStack() as stack:
        stack.enter_context(with_reporter(_reporter))
        if show_statistics:
            stack.enter_context(collector.with_value(_note_statistics))
        yield stats_holder


class _ScopeManager:
    def __init__(self, tmp_base: pathlib.Path) -> None:
        self._caches: dict[str, dict[tuple[int, object], object]] = {
            "session": {},
            "module": {},
            "class": {},
            "function": {},
        }
        self._teardowns: dict[str, list] = {
            "session": [],
            "module": [],
            "class": [],
            "function": [],
        }
        self.tmp_factory = _TmpPathFactory(tmp_base)

    def teardown(self, scope: str) -> list[BaseException]:
        callbacks = self._teardowns[scope]
        self._teardowns[scope] = []
        self._caches[scope].clear()
        errors: list[BaseException] = []
        for callback in reversed(callbacks):
            try:
                sub_errors = callback()
                if isinstance(sub_errors, list):
                    errors.extend(sub_errors)
            except Exception as exc:
                errors.append(exc)
        return errors

    def resolve(
        self,
        name: str,
        fixtures: dict[str, _FixtureDef],
        builtins: dict[str, object],
        node_id: str,
        stack: set[str],
        caller_scope: str,
        fixture_params: dict[str, tuple[int, object]],
        indirect_params: dict[str, object],
    ):
        caller_rank = _SCOPE_RANK[caller_scope]

        if name in builtins and name not in fixtures:
            builtin_scope = _BUILTIN_SCOPES.get(name, "function")
            if _SCOPE_RANK[builtin_scope] < caller_rank:
                raise RuntimeError(
                    f"ScopeMismatch: {caller_scope}-scoped fixture cannot depend on {builtin_scope}-scoped fixture {name!r}"
                )
            return builtins[name]

        fdef = fixtures.get(name)
        if fdef is None:
            if name in builtins:
                return builtins[name]
            raise LookupError(f"fixture {name!r} not found")

        if _SCOPE_RANK[fdef.scope] < caller_rank:
            raise RuntimeError(
                f"ScopeMismatch: {caller_scope}-scoped fixture cannot depend on {fdef.scope}-scoped fixture {name!r}"
            )

        if name in indirect_params:
            param_key = ("indirect", id(indirect_params[name]))
            param_val = indirect_params[name]
            effective_scope = "function"
        elif name in fixture_params:
            pidx, pval = fixture_params[name]
            param_key = ("param", pidx)
            param_val = pval
            effective_scope = fdef.scope
        else:
            param_key = ("none", 0)
            param_val = _NO_PARAM
            effective_scope = fdef.scope

        cache_key = (id(fdef.func), param_key)
        if cache_key in self._caches[effective_scope]:
            return self._caches[effective_scope][cache_key]

        if name in stack:
            raise RuntimeError(f"Circular fixture dependency involving {name!r}")

        if inspect.iscoroutinefunction(fdef.func) or inspect.isasyncgenfunction(fdef.func):
            raise RuntimeError(
                f"Async fixture {name!r} is not supported yet; convert to a synchronous fixture"
            )

        stack.add(name)
        try:
            sig = inspect.signature(fdef.func)
            req = _FixtureRequest(node_id=node_id, fixturename=name, param=param_val)
            local_builtins = dict(builtins)
            local_builtins["request"] = req

            kwargs = {}
            for pname, param in sig.parameters.items():
                if pname == "self":
                    continue
                if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
                    continue
                if pname == "request":
                    kwargs[pname] = req
                else:
                    kwargs[pname] = self.resolve(
                        pname,
                        fixtures,
                        local_builtins,
                        node_id,
                        stack,
                        effective_scope,
                        fixture_params,
                        indirect_params,
                    )

            result = fdef.func(**kwargs)
            if inspect.isgenerator(result):
                value = next(result)

                def _close_gen(gen=result, request_obj=req):
                    errs: list[BaseException] = []
                    try:
                        next(gen)
                    except StopIteration:
                        pass
                    except Exception as exc:
                        errs.append(exc)
                    errs.extend(request_obj._run_finalizers())
                    return errs

                self._teardowns[effective_scope].append(_close_gen)
            elif inspect.isawaitable(result):
                if inspect.iscoroutine(result):
                    result.close()
                raise RuntimeError(
                    f"Async fixture {name!r} returned an awaitable, which is not supported"
                )
            else:
                value = result
                self._teardowns[effective_scope].append(req._run_finalizers)

            self._caches[effective_scope][cache_key] = value
            return value
        finally:
            stack.discard(name)


def _derive_module_name(path: pathlib.Path, project_root: pathlib.Path) -> tuple[str, pathlib.Path]:
    """Derives a qualified dotted module name walking up `__init__.py` packages."""
    resolved = path.resolve()
    parts = [resolved.stem]
    current = resolved.parent
    while (current / "__init__.py").is_file():
        parts.append(current.name)
        if current.parent == current:
            break
        current = current.parent

    if len(parts) > 1:
        parts.reverse()
        return ".".join(parts), current

    return f"_omni_mod_{resolved.stem}_{abs(hash(str(resolved)))}", project_root


def _load_module_from_path(path: pathlib.Path, project_root: pathlib.Path):
    mod_name, import_root = _derive_module_name(path, project_root)
    if str(import_root) not in sys.path:
        sys.path.insert(0, str(import_root))

    if "." in mod_name:
        pkg_name = mod_name.rsplit(".", 1)[0]
        if pkg_name not in sys.modules:
            __import__(pkg_name)

    spec = importlib.util.spec_from_file_location(mod_name, str(path))
    if spec is None or spec.loader is None:
        raise ImportError(f"Cannot load Python module from {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[mod_name] = module
    spec.loader.exec_module(module)
    return module


def _collect_fixtures_from_object(obj, out: dict[str, _FixtureDef]) -> None:
    for attr_name in dir(obj):
        try:
            val = getattr(obj, attr_name)
        except Exception:
            continue
        fdef = _extract_fixture_def(val)
        if fdef is not None:
            out[fdef.name] = fdef


def _discover_conftests(
    project_root: pathlib.Path,
    test_file: pathlib.Path,
    loaded: dict[pathlib.Path, object],
) -> list:
    file_parent = test_file.parent.resolve()
    root_resolved = project_root.resolve()

    try:
        rel = file_parent.relative_to(root_resolved)
        dirs = [root_resolved]
        acc = root_resolved
        for part in rel.parts:
            acc = acc / part
            dirs.append(acc)
    except ValueError:
        # Test file lies outside project_root; only inspect its immediate directory.
        dirs = [file_parent]

    modules = []
    for directory in dirs:
        conftest = directory / "conftest.py"
        if conftest.is_file():
            if conftest not in loaded:
                loaded[conftest] = _load_module_from_path(conftest, project_root)
            modules.append(loaded[conftest])
    return modules


def _eval_mark_condition(cond, module_globals: dict) -> bool:
    if isinstance(cond, str):
        ns = {"sys": sys, "os": os}
        ns.update(module_globals)
        return bool(eval(cond, ns))
    return bool(cond)


def _eval_marks(marks: list, module_globals: dict):
    """Returns (is_skipped, skip_reason, xfail_info_or_none)."""
    for mark in marks:
        name = _mark_name(mark)
        args = _mark_args(mark)
        kwargs = _mark_kwargs(mark)
        if name == "skip":
            reason = kwargs.get("reason") or (str(args[0]) if args else "")
            return True, reason, None
        if name == "skipif":
            cond = args[0] if args else kwargs.get("condition", False)
            if _eval_mark_condition(cond, module_globals):
                reason = kwargs.get("reason", "condition met")
                return True, reason, None
        if name == "xfail":
            cond = args[0] if args else kwargs.get("condition", True)
            if _eval_mark_condition(cond, module_globals):
                return False, None, {
                    "reason": kwargs.get("reason", ""),
                    "strict": bool(kwargs.get("strict", False)),
                    "run": bool(kwargs.get("run", True)),
                    "raises": kwargs.get("raises"),
                }
    return False, None, None


def _matches_filter_expr(expr: str | None, match_fn) -> bool:
    if not expr:
        return True
    tokens = re.findall(r"\(|\)|[^\s()]+", expr)
    pos = 0

    def parse_or() -> bool:
        nonlocal pos
        val = parse_and()
        while pos < len(tokens) and tokens[pos] == "or":
            pos += 1
            rhs = parse_and()
            val = val or rhs
        return val

    def parse_and() -> bool:
        nonlocal pos
        val = parse_not()
        while pos < len(tokens) and tokens[pos] == "and":
            pos += 1
            rhs = parse_not()
            val = val and rhs
        return val

    def parse_not() -> bool:
        nonlocal pos
        if pos < len(tokens) and tokens[pos] == "not":
            pos += 1
            return not parse_not()
        return parse_primary()

    def parse_primary() -> bool:
        nonlocal pos
        if pos >= len(tokens):
            return True
        tok = tokens[pos]
        pos += 1
        if tok == "(":
            val = parse_or()
            if pos < len(tokens) and tokens[pos] == ")":
                pos += 1
            return val
        return bool(match_fn(tok))

    return parse_or()


def _emit_case(emit, payload: dict) -> None:
    payload["event"] = "case"
    emit(payload)


def _run_unittest_class(
    cls,
    method_items: list[dict],
    tb_style: str,
    capture: bool,
    timeout: int,
    show_statistics: bool,
    emit,
) -> int:
    """Runs all selected methods on a `unittest.TestCase` subclass via `TestSuite`."""
    failures = 0
    node_map = {item["function_name"]: item["node_id"] for item in method_items}
    suite = unittest.TestSuite()
    for item in method_items:
        suite.addTest(cls(item["function_name"]))

    class _OmniUnitResult(unittest.TestResult):
        def __init__(self) -> None:
            super().__init__()
            self._starts: dict[str, float] = {}
            self._out_buf = io.StringIO()
            self._err_buf = io.StringIO()
            self._ctx_out = None
            self._ctx_err = None
            self._ctx_hyp = None
            self._hyp_stats: list[str] = []
            self._has_alarm = False
            self._prev_handler = None

        def _node_for(self, test) -> str:
            method_name = getattr(test, "_testMethodName", str(test))
            return node_map.get(method_name, f"{cls.__name__}::{method_name}")

        def _stats_text(self) -> str | None:
            if not self._hyp_stats:
                return None
            return "\n\n".join(self._hyp_stats)

        def startTest(self, test) -> None:
            super().startTest(test)
            nid = self._node_for(test)
            self._starts[nid] = time.perf_counter()
            self._out_buf = io.StringIO()
            self._err_buf = io.StringIO()
            self._hyp_stats = []
            if capture:
                self._ctx_out = contextlib.redirect_stdout(self._out_buf)
                self._ctx_err = contextlib.redirect_stderr(self._err_buf)
                self._ctx_out.__enter__()
                self._ctx_err.__enter__()
            method_name = getattr(test, "_testMethodName", "")
            method_obj = getattr(test, method_name, None)
            self._ctx_hyp = _hypothesis_run_context(
                nid,
                method_obj,
                False,
                capture,
                self._out_buf,
                show_statistics,
            )
            self._hyp_stats = self._ctx_hyp.__enter__()
            if timeout > 0 and hasattr(signal, "SIGALRM"):
                def _on_timeout(_signum, _frame):
                    raise TimeoutError(f"Test exceeded timeout of {timeout}s")
                self._has_alarm = True
                self._prev_handler = signal.signal(signal.SIGALRM, _on_timeout)
                signal.alarm(int(timeout))

        def stopTest(self, test) -> None:
            if self._has_alarm:
                signal.alarm(0)
                if self._prev_handler is not None:
                    signal.signal(signal.SIGALRM, self._prev_handler)
                self._has_alarm = False
            if self._ctx_hyp is not None:
                self._ctx_hyp.__exit__(None, None, None)
                self._ctx_hyp = None
            if self._ctx_err is not None:
                self._ctx_err.__exit__(None, None, None)
                self._ctx_err = None
            if self._ctx_out is not None:
                self._ctx_out.__exit__(None, None, None)
                self._ctx_out = None
            super().stopTest(test)

        def _elapsed_ms(self, node_id: str) -> float:
            started = self._starts.get(node_id)
            return (time.perf_counter() - started) * 1000.0 if started is not None else 0.0

        def addSuccess(self, test) -> None:
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "passed",
                "duration_ms": self._elapsed_ms(nid),
                "message": None,
                "traceback": None,
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

        def addFailure(self, test, err) -> None:
            nonlocal failures
            failures += 1
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "failed",
                "duration_ms": self._elapsed_ms(nid),
                "message": str(err[1]),
                "traceback": _format_traceback(err[0], err[1], err[2], tb_style),
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

        def addError(self, test, err) -> None:
            nonlocal failures
            failures += 1
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "error",
                "duration_ms": self._elapsed_ms(nid),
                "message": str(err[1]),
                "traceback": _format_traceback(err[0], err[1], err[2], tb_style),
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

        def addSkip(self, test, reason) -> None:
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "skipped",
                "duration_ms": self._elapsed_ms(nid),
                "message": str(reason) or "skipped",
                "traceback": None,
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

        def addExpectedFailure(self, test, err) -> None:
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "xfailed",
                "duration_ms": self._elapsed_ms(nid),
                "message": str(err[1]) or "expected failure",
                "traceback": None,
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

        def addUnexpectedSuccess(self, test) -> None:
            nid = self._node_for(test)
            _emit_case(emit, {
                "node_id": nid,
                "outcome": "xpassed",
                "duration_ms": self._elapsed_ms(nid),
                "message": "unexpected success",
                "traceback": None,
                "stdout": self._out_buf.getvalue(),
                "stderr": self._err_buf.getvalue(),
                "hypothesis_stats": self._stats_text(),
            })

    result = _OmniUnitResult()
    suite.run(result)
    return failures


def _execute_file_batch(
    batch: dict,
    project_root: pathlib.Path,
    conftest_cache: dict[pathlib.Path, object],
    scopes: _ScopeManager,
    emit,
) -> None:
    file_path = pathlib.Path(batch["file"])
    tb_style = batch.get("tb_style", "short")
    capture = batch.get("capture", True)
    timeout = batch.get("timeout") or 0
    max_failures = batch.get("max_failures")
    keyword_expr = batch.get("keyword_expr")
    marker_expr = batch.get("marker_expr")
    hyp_cfg = batch.get("hypothesis") or {}
    show_statistics = bool(hyp_cfg.get("show_statistics", False))
    items = batch["items"]

    fixtures: dict[str, _FixtureDef] = {}
    try:
        for conftest_mod in _discover_conftests(project_root, file_path, conftest_cache):
            _collect_fixtures_from_object(conftest_mod, fixtures)

        _configure_hypothesis(hyp_cfg)
        module = _load_module_from_path(file_path, project_root)
        _collect_fixtures_from_object(module, fixtures)
    except _SKIP_EXC_TYPES as exc:
        reason = getattr(exc, "reason", None) or str(exc) or "skipped"
        for item in items:
            _emit_case(emit, {
                "node_id": item["node_id"],
                "outcome": "skipped",
                "duration_ms": 0.0,
                "message": reason,
                "traceback": None,
                "stdout": "",
                "stderr": "",
            })
        return
    except Exception:
        exc_type, exc_val, exc_tb = sys.exc_info()
        tb = _format_traceback(exc_type, exc_val, exc_tb, tb_style)
        for item in items:
            _emit_case(emit, {
                "node_id": item["node_id"],
                "outcome": "error",
                "duration_ms": 0.0,
                "message": str(exc_val),
                "traceback": tb,
                "stdout": "",
                "stderr": "",
            })
        return

    module_marks = _extract_marks(module)
    current_class_name = None
    local_failures = 0

    def reached_limit() -> bool:
        return max_failures is not None and local_failures >= max_failures

    try:
        idx = 0
        while idx < len(items):
            if reached_limit():
                break
            item = items[idx]
            class_name = item.get("class_name")
            func_name = item["function_name"]
            base_node_id = item["node_id"]
            requested_ids = set(item.get("requested_ids") or ())

            if class_name != current_class_name:
                if current_class_name is not None:
                    for td_err in scopes.teardown("class"):
                        local_failures += 1
                        _emit_case(emit, {
                            "node_id": f"{file_path.name}::{current_class_name}::<teardown>",
                            "outcome": "error",
                            "duration_ms": 0.0,
                            "message": str(td_err),
                            "traceback": "".join(traceback.format_exception(type(td_err), td_err, td_err.__traceback__)),
                            "stdout": "",
                            "stderr": "",
                        })
                current_class_name = class_name

            try:
                if class_name is not None:
                    cls = getattr(module, class_name)
                    if isinstance(cls, type) and issubclass(cls, unittest.TestCase):
                        group_items = [item]
                        while idx + 1 < len(items) and items[idx + 1].get("class_name") == class_name:
                            idx += 1
                            group_items.append(items[idx])
                        class_marks = list(module_marks) + _extract_marks(cls)
                        is_hyp_cls = _is_hypothesis_testcase_class(cls)
                        selected_unit_items = []
                        for uitem in group_items:
                            unode = uitem["node_id"]
                            if keyword_expr and not _matches_filter_expr(
                                keyword_expr, lambda atom, nid=unode.lower(): atom.lower() in nid
                            ):
                                continue
                            if marker_expr:
                                umethod = getattr(cls, uitem["function_name"], None)
                                umarks = list(class_marks) + (_extract_marks(umethod) if umethod is not None else [])
                                mark_set = {_mark_name(m) for m in umarks}
                                if is_hyp_cls or (umethod is not None and _is_hypothesis_test_obj(umethod)):
                                    mark_set.add("hypothesis")
                                if not _matches_filter_expr(marker_expr, lambda atom, ms=mark_set: atom in ms):
                                    continue
                            selected_unit_items.append(uitem)
                        if selected_unit_items:
                            local_failures += _run_unittest_class(
                                cls,
                                selected_unit_items,
                                tb_style,
                                capture,
                                timeout,
                                show_statistics,
                                emit,
                            )
                        idx += 1
                        continue
                    class_marks = _extract_marks(cls)
                    raw_func = getattr(cls, func_name)
                    class_fixtures = dict(fixtures)
                    _collect_fixtures_from_object(cls, class_fixtures)
                else:
                    cls = None
                    class_marks = []
                    raw_func = getattr(module, func_name)
                    class_fixtures = fixtures
            except Exception:
                exc_type, exc_val, exc_tb = sys.exc_info()
                local_failures += 1
                _emit_case(emit, {
                    "node_id": base_node_id,
                    "outcome": "error",
                    "duration_ms": 0.0,
                    "message": str(exc_val),
                    "traceback": _format_traceback(exc_type, exc_val, exc_tb, tb_style),
                    "stdout": "",
                    "stderr": "",
                })
                idx += 1
                continue

            # Runtime safeguard: skip fixtures aliased under non-obvious decorators.
            if _extract_fixture_def(raw_func) is not None:
                idx += 1
                continue

            if inspect.isgeneratorfunction(raw_func) or inspect.isasyncgenfunction(raw_func):
                local_failures += 1
                _emit_case(emit, {
                    "node_id": base_node_id,
                    "outcome": "error",
                    "duration_ms": 0.0,
                    "message": "Generator test functions are not supported",
                    "traceback": None,
                    "stdout": "",
                    "stderr": "",
                })
                idx += 1
                continue

            combined_marks = list(module_marks) + list(class_marks) + _extract_marks(raw_func)
            if _is_hypothesis_test_obj(raw_func):
                combined_marks.append(_MarkDecorator("hypothesis"))
            try:
                param_cases = _expand_parametrize(combined_marks)
            except Exception:
                exc_type, exc_val, exc_tb = sys.exc_info()
                local_failures += 1
                _emit_case(emit, {
                    "node_id": base_node_id,
                    "outcome": "error",
                    "duration_ms": 0.0,
                    "message": str(exc_val),
                    "traceback": _format_traceback(exc_type, exc_val, exc_tb, tb_style),
                    "stdout": "",
                    "stderr": "",
                })
                idx += 1
                continue

            sig_params = [
                pname for pname in inspect.signature(raw_func).parameters
                if pname != "self"
            ]

            for param_vals, id_suffix, extra_marks, indirect_names in param_cases:
                if reached_limit():
                    break
                direct_keys = set(param_vals.keys()) - indirect_names
                fixture_combos = _collect_fixture_param_combinations(
                    sig_params, class_fixtures, direct_keys
                )

                for fixture_param_map, fix_suffix in fixture_combos:
                    if reached_limit():
                        break
                    full_suffix = "-".join(p for p in (id_suffix, fix_suffix) if p)
                    node_id = f"{base_node_id}[{full_suffix}]" if full_suffix else base_node_id

                    if requested_ids and node_id not in requested_ids:
                        continue

                    case_marks = combined_marks + extra_marks
                    if keyword_expr and not _matches_filter_expr(
                        keyword_expr, lambda atom, nid=node_id.lower(): atom.lower() in nid
                    ):
                        continue
                    if marker_expr:
                        mark_set = {_mark_name(m) for m in case_marks}
                        if not _matches_filter_expr(marker_expr, lambda atom, ms=mark_set: atom in ms):
                            continue

                    try:
                        is_skipped, skip_reason, xfail_info = _eval_marks(case_marks, module.__dict__)
                    except Exception:
                        exc_type, exc_val, exc_tb = sys.exc_info()
                        local_failures += 1
                        _emit_case(emit, {
                            "node_id": node_id,
                            "outcome": "error",
                            "duration_ms": 0.0,
                            "message": str(exc_val),
                            "traceback": _format_traceback(exc_type, exc_val, exc_tb, tb_style),
                            "stdout": "",
                            "stderr": "",
                        })
                        continue

                    if is_skipped:
                        _emit_case(emit, {
                            "node_id": node_id,
                            "outcome": "skipped",
                            "duration_ms": 0.0,
                            "message": skip_reason or "skipped",
                            "traceback": None,
                            "stdout": "",
                            "stderr": "",
                        })
                        continue

                    if xfail_info is not None and not xfail_info["run"]:
                        _emit_case(emit, {
                            "node_id": node_id,
                            "outcome": "xfailed",
                            "duration_ms": 0.0,
                            "message": xfail_info["reason"] or "[NOTRUN]",
                            "traceback": None,
                            "stdout": "",
                            "stderr": "",
                        })
                        continue

                    direct_vals = {k: v for k, v in param_vals.items() if k not in indirect_names}
                    indirect_vals = {k: v for k, v in param_vals.items() if k in indirect_names}

                    outcome = _run_single_case(
                        node_id=node_id,
                        cls=cls,
                        func_name=func_name,
                        raw_func=raw_func,
                        param_vals=direct_vals,
                        indirect_vals=indirect_vals,
                        fixture_params=fixture_param_map,
                        case_marks=case_marks,
                        fixtures=class_fixtures,
                        scopes=scopes,
                        xfail_info=xfail_info,
                        tb_style=tb_style,
                        capture=capture,
                        timeout=timeout,
                        show_statistics=show_statistics,
                        emit=emit,
                    )
                    if outcome in ("failed", "error"):
                        local_failures += 1
            idx += 1
    finally:
        for scope_name in ("class", "module"):
            for td_err in scopes.teardown(scope_name):
                _emit_case(emit, {
                    "node_id": f"{file_path.name}::<{scope_name}-teardown>",
                    "outcome": "error",
                    "duration_ms": 0.0,
                    "message": str(td_err),
                    "traceback": "".join(traceback.format_exception(type(td_err), td_err, td_err.__traceback__)),
                    "stdout": "",
                    "stderr": "",
                })


def _run_single_case(
    node_id: str,
    cls,
    func_name: str,
    raw_func,
    param_vals: dict,
    indirect_vals: dict,
    fixture_params: dict[str, tuple[int, object]],
    case_marks: list,
    fixtures: dict[str, _FixtureDef],
    scopes: _ScopeManager,
    xfail_info: dict | None,
    tb_style: str,
    capture: bool,
    timeout: int,
    show_statistics: bool,
    emit,
) -> str:
    started = time.perf_counter()
    stdout_buf = io.StringIO()
    stderr_buf = io.StringIO()
    mp = MonkeyPatch()
    caplog = _CaplogFixture()
    tmp_path = scopes.tmp_factory.mktemp(func_name)
    capsys = _CapsysFixture(stdout_buf, stderr_buf)
    req = _FixtureRequest(node_id=node_id, fixturename=func_name)

    builtins = {
        "tmp_path": tmp_path,
        "tmp_path_factory": scopes.tmp_factory,
        "monkeypatch": mp,
        "capsys": capsys,
        "capfd": capsys,
        "caplog": caplog,
        "request": req,
    }

    outcome = "passed"
    message = None
    tb_text = None
    setup_complete = False
    hyp_stats: list[str] = []

    ctx_out = contextlib.redirect_stdout(stdout_buf) if capture else contextlib.nullcontext()
    ctx_err = contextlib.redirect_stderr(stderr_buf) if capture else contextlib.nullcontext()
    has_alarm = timeout > 0 and hasattr(signal, "SIGALRM")
    prev_handler = None

    with ctx_out, ctx_err:
        try:
            if has_alarm:
                def _on_timeout(_signum, _frame):
                    raise TimeoutError(f"Test exceeded timeout of {timeout}s")
                prev_handler = signal.signal(signal.SIGALRM, _on_timeout)
                signal.alarm(int(timeout))

            for fname, fdef in fixtures.items():
                if fdef.autouse:
                    scopes.resolve(
                        fname, fixtures, builtins, node_id, set(), "function", fixture_params, indirect_vals
                    )

            for mark in case_marks:
                if _mark_name(mark) == "usefixtures":
                    for fname in _mark_args(mark):
                        scopes.resolve(
                            str(fname), fixtures, builtins, node_id, set(), "function", fixture_params, indirect_vals
                        )

            target = getattr(cls(), func_name) if cls is not None else raw_func
            sig = inspect.signature(target)
            kwargs = {}
            for pname, param in sig.parameters.items():
                if param.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
                    continue
                if pname in param_vals:
                    kwargs[pname] = param_vals[pname]
                elif pname in indirect_vals or pname in builtins or pname in fixtures:
                    kwargs[pname] = scopes.resolve(
                        pname, fixtures, builtins, node_id, set(), "function", fixture_params, indirect_vals
                    )
                elif param.default is inspect.Parameter.empty:
                    raise LookupError(f"fixture {pname!r} not found")

            setup_complete = True
            _check_misplaced_hypothesis_decorators(node_id, target)
            is_parametrized = bool(param_vals or indirect_vals or fixture_params)
            with _hypothesis_run_context(
                node_id,
                target,
                is_parametrized,
                capture,
                stdout_buf,
                show_statistics,
            ) as hyp_stats:
                if inspect.iscoroutinefunction(target):
                    asyncio.run(target(**kwargs))
                else:
                    ret = target(**kwargs)
                    if inspect.isawaitable(ret):
                        asyncio.run(ret)

            if xfail_info is not None:
                if xfail_info["strict"]:
                    outcome = "failed"
                    message = f"[XPASS(strict)] {xfail_info['reason'] or 'unexpectedly passed'}"
                else:
                    outcome = "xpassed"
                    message = xfail_info["reason"] or "unexpectedly passed"
        except _SKIP_EXC_TYPES as exc:
            outcome = "skipped"
            message = getattr(exc, "reason", None) or str(exc) or "skipped"
        except _XFAIL_EXC_TYPES as exc:
            outcome = "xfailed"
            message = getattr(exc, "reason", None) or str(exc) or "xfail"
        except BaseException as exc:
            if isinstance(exc, (KeyboardInterrupt, SystemExit)):
                raise
            exc_type, exc_val, exc_tb = sys.exc_info()
            raises_constraint = xfail_info["raises"] if xfail_info is not None else None
            matches_xfail = (
                xfail_info is not None
                and setup_complete
                and not isinstance(exc, TimeoutError)
                and (raises_constraint is None or isinstance(exc, raises_constraint))
            )
            if matches_xfail:
                outcome = "xfailed"
                message = xfail_info["reason"] or str(exc_val)
            else:
                outcome = "failed" if setup_complete else "error"
                message = str(exc_val) or exc_type.__name__
                tb_text = _format_traceback(exc_type, exc_val, exc_tb, tb_style)
        finally:
            if has_alarm:
                signal.alarm(0)
                if prev_handler is not None:
                    signal.signal(signal.SIGALRM, prev_handler)

            teardown_errors: list[BaseException] = []
            teardown_errors.extend(scopes.teardown("function"))
            teardown_errors.extend(req._run_finalizers())
            try:
                mp.undo()
            except Exception as exc:
                teardown_errors.append(exc)
            try:
                caplog.close()
            except Exception as exc:
                teardown_errors.append(exc)

            if teardown_errors and outcome == "passed":
                err = teardown_errors[0]
                outcome = "error"
                message = f"Teardown failed: {err}"
                tb_text = "".join(traceback.format_exception(type(err), err, err.__traceback__))

    _emit_case(emit, {
        "node_id": node_id,
        "outcome": outcome,
        "duration_ms": (time.perf_counter() - started) * 1000.0,
        "message": message,
        "traceback": tb_text,
        "stdout": stdout_buf.getvalue(),
        "stderr": stderr_buf.getvalue(),
        "hypothesis_stats": "\n\n".join(hyp_stats) if hyp_stats else None,
    })
    return outcome


def main() -> None:
    # Duplicate stdin/stdout for private JSON protocol and isolate OS fd 0 / fd 1 so test code
    # calling `input()` or `os.write(1, ...)` cannot hang or corrupt the protocol pipe.
    proto_in_fd = os.dup(sys.stdin.fileno())
    proto_out_fd = os.dup(sys.stdout.fileno())
    devnull_fd = os.open(os.devnull, os.O_RDONLY)
    try:
        os.dup2(devnull_fd, 0)
    finally:
        os.close(devnull_fd)
    os.dup2(sys.stderr.fileno(), 1)

    proto_in = os.fdopen(proto_in_fd, "r", encoding="utf-8")
    proto_out = os.fdopen(proto_out_fd, "w", encoding="utf-8", buffering=1)
    sys.stdin = open(os.devnull, encoding="utf-8")
    sys.stdout = sys.stderr

    _install_compat_module()

    project_root = pathlib.Path(os.environ.get("OMNI_TEST_ROOT", os.getcwd())).resolve()
    if str(project_root) not in sys.path:
        sys.path.insert(0, str(project_root))
    src_dir = project_root / "src"
    if src_dir.is_dir() and str(src_dir) not in sys.path:
        sys.path.insert(0, str(src_dir))

    tmp_base = pathlib.Path(tempfile.mkdtemp(prefix="omni-test-"))
    scopes = _ScopeManager(tmp_base)
    conftest_cache: dict[pathlib.Path, object] = {}

    def emit(payload: dict) -> None:
        proto_out.write(json.dumps(payload) + "\n")
        proto_out.flush()

    try:
        for raw_line in proto_in:
            raw_line = raw_line.strip()
            if not raw_line:
                continue
            batch = json.loads(raw_line)
            if batch.get("cmd") == "shutdown":
                break
            _execute_file_batch(batch, project_root, conftest_cache, scopes, emit)
            emit({"event": "batch_done"})
    finally:
        for td_err in scopes.teardown("session"):
            _emit_case(emit, {
                "node_id": "<session-teardown>",
                "outcome": "error",
                "duration_ms": 0.0,
                "message": str(td_err),
                "traceback": "".join(traceback.format_exception(type(td_err), td_err, td_err.__traceback__)),
                "stdout": "",
                "stderr": "",
            })
        shutil.rmtree(tmp_base, ignore_errors=True)
        proto_in.close()
        proto_out.close()


if __name__ == "__main__":
    main()
