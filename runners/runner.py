#!/usr/bin/env python3
"""Standalone persistent Python 3.9+ NDJSON eval worker (stdlib only)."""

from __future__ import annotations

import __future__
import ast
import asyncio
import inspect
import io
import json
import os
import signal
import sys
import threading
import traceback
import types
from typing import Any, Iterator, Optional

_SENTINEL = "__rebar_cell_result__"
_NO_VALUE = object()
_FUTURE_FLAG_MASK = 0
for _fname in __future__.all_feature_names:
    _FUTURE_FLAG_MASK |= getattr(__future__, _fname).compiler_flag


def _setup_protocol_fds() -> tuple[io.BufferedReader, io.FileIO]:
    """Isolate stdin/stdout for NDJSON protocol so user code cannot corrupt framing."""
    proto_in_fd = os.dup(0)
    proto_out_fd = os.dup(1)
    os.set_inheritable(proto_in_fd, False)
    os.set_inheritable(proto_out_fd, False)

    devnull_r = os.open(os.devnull, os.O_RDONLY)
    devnull_w = os.open(os.devnull, os.O_WRONLY)
    try:
        os.dup2(devnull_r, 0)
        os.dup2(devnull_w, 1)
    finally:
        os.close(devnull_r)
        os.close(devnull_w)

    proto_in = os.fdopen(proto_in_fd, "rb")
    proto_out = os.fdopen(proto_out_fd, "wb", buffering=0)
    return proto_in, proto_out


class ToolResult(dict):
    """Bridged tool result supporting both attribute and mapping access."""

    def __init__(self, text: str, is_error: bool = False) -> None:
        self._text = text
        self._is_error = bool(is_error)
        super().__init__(text=self._text, isError=self._is_error)

    @property
    def text(self) -> str:
        return self._text

    @property
    def is_error(self) -> bool:
        return self._is_error

    @property
    def isError(self) -> bool:
        return self._is_error

    def __getitem__(self, key: str) -> Any:
        if key == "is_error":
            return self._is_error
        return super().__getitem__(key)

    def get(self, key: str, default: Any = None) -> Any:
        if key == "is_error":
            return self._is_error
        return super().get(key, default)

    def __contains__(self, key: object) -> bool:
        if key == "is_error":
            return True
        return super().__contains__(key)

    def __str__(self) -> str:
        return self._text

    def __repr__(self) -> str:
        return f"ToolResult(text={self._text!r}, is_error={self._is_error!r})"


class ResultSummary(dict):
    """Stored result metadata entry supporting both attribute and mapping access."""

    def __init__(self, data: dict[str, Any]) -> None:
        normalized = dict(data)
        if "path" not in normalized and isinstance(normalized.get("json_path"), str):
            normalized["path"] = normalized["json_path"]
        super().__init__(normalized)

    def __getattr__(self, name: str) -> Any:
        try:
            return self[name]
        except KeyError as exc:
            raise AttributeError(f"{type(self).__name__!r} object has no attribute {name!r}") from exc

    def __repr__(self) -> str:
        return (
            f"ResultSummary(id={self.get('id')!r}, tool={self.get('tool')!r}, "
            f"total={self.get('total')!r}, shown={self.get('shown')!r}, "
            f"truncated={self.get('truncated')!r})"
        )


class StoredResult:
    """Hydrated structured tool result supporting attribute, mapping, and length access."""

    def __init__(
        self,
        data: dict[str, Any],
        items: Any,
        *,
        inline_text: Optional[str] = None,
        has_inline_text: bool = False,
    ) -> None:
        self._data: dict[str, Any] = dict(data)
        self._data["items"] = items
        self._items: Any = items
        self._text: Optional[str] = inline_text if has_inline_text else None
        self._text_loaded: bool = has_inline_text
        if has_inline_text:
            self._data["text"] = inline_text if inline_text is not None else ""
        else:
            self._data.pop("text", None)

    @property
    def id(self) -> str:
        val = self._data.get("id", "")
        return val if isinstance(val, str) else str(val)

    @property
    def tool(self) -> str:
        val = self._data.get("tool", "")
        return val if isinstance(val, str) else str(val)

    @property
    def summary(self) -> str:
        val = self._data.get("summary", "")
        return val if isinstance(val, str) else str(val)

    @property
    def total(self) -> int:
        val = self._data.get("total")
        if isinstance(val, int) and not isinstance(val, bool):
            return val
        return len(self._items)

    @property
    def shown(self) -> int:
        val = self._data.get("shown")
        if isinstance(val, int) and not isinstance(val, bool):
            return val
        returned = self._data.get("returned")
        if isinstance(returned, int) and not isinstance(returned, bool):
            return returned
        return len(self._items)

    @property
    def truncated(self) -> bool:
        return bool(self._data.get("truncated", False))

    @property
    def path(self) -> str:
        val = self._data.get("path", "")
        return val if isinstance(val, str) else ("" if val is None else str(val))

    @property
    def text_path(self) -> str:
        val = self._data.get("text_path", "")
        return val if isinstance(val, str) else ("" if val is None else str(val))

    @property
    def items(self) -> Any:
        return self._items

    @property
    def text(self) -> str:
        if not self._text_loaded:
            text_path = self._data.get("text_path")
            if isinstance(text_path, str) and text_path:
                try:
                    with open(text_path, "r", encoding="utf-8", errors="replace") as fh:
                        self._text = fh.read()
                except OSError as exc:
                    raise RuntimeError(f"Failed to read result text from {text_path}: {exc}") from exc
            else:
                self._text = ""
            self._text_loaded = True
            self._data["text"] = self._text
        return self._text if self._text is not None else ""

    def __getattr__(self, name: str) -> Any:
        data = self.__dict__.get("_data")
        if data is not None and name in data:
            return data[name]
        raise AttributeError(f"{type(self).__name__!r} object has no attribute {name!r}")

    def __getitem__(self, key: Any) -> Any:
        if key == "text":
            return self.text
        if key == "items":
            return self._items
        if isinstance(key, str):
            return self._data[key]
        if isinstance(key, (int, slice)):
            return self._items[key]
        raise KeyError(key)

    def get(self, key: str, default: Any = None) -> Any:
        if key == "text":
            if self._text_loaded or "text" in self._data or bool(self._data.get("text_path")):
                return self.text
            return default
        if key == "items":
            return self._items
        return self._data.get(key, default)

    def keys(self) -> list[str]:
        ks = list(self._data.keys())
        if "text" not in ks and self._data.get("text_path"):
            ks.append("text")
        return ks

    def __contains__(self, key: object) -> bool:
        if key == "text":
            return self._text_loaded or "text" in self._data or bool(self._data.get("text_path"))
        if key == "items":
            return True
        return key in self._data

    def __len__(self) -> int:
        return len(self._items)

    def __iter__(self) -> Iterator[Any]:
        return iter(self._items)

    def __bool__(self) -> bool:
        return True

    def __repr__(self) -> str:
        return (
            f"StoredResult(id={self.id!r}, tool={self.tool!r}, "
            f"total={self.total!r}, items={len(self._items)}, "
            f"truncated={self.truncated!r}, summary={self.summary!r})"
        )


def _hydrate_stored_result(payload_text: str) -> StoredResult:
    try:
        parsed = json.loads(payload_text)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"Invalid JSON returned by result tool: {exc}") from exc
    if not isinstance(parsed, dict):
        raise RuntimeError("Result tool returned non-object JSON payload")

    data: dict[str, Any] = dict(parsed)
    if "path" not in data and isinstance(data.get("json_path"), str):
        data["path"] = data["json_path"]

    has_inline_text = "text" in data and data["text"] is not None
    inline_text: Optional[str] = str(data["text"]) if has_inline_text else None

    raw_items = data.get("items")
    if raw_items is not None:
        items: Any = raw_items
    else:
        json_path = data.get("path")
        if isinstance(json_path, str) and json_path:
            try:
                with open(json_path, "r", encoding="utf-8") as fh:
                    disk_data = json.load(fh)
            except (OSError, json.JSONDecodeError) as exc:
                raise RuntimeError(f"Failed to hydrate result items from {json_path}: {exc}") from exc
            if isinstance(disk_data, list):
                items = disk_data
            elif isinstance(disk_data, dict):
                disk_items = disk_data.get("items")
                items = disk_items if disk_items is not None else []
                if not data.get("text_path") and isinstance(disk_data.get("text_path"), str):
                    data["text_path"] = disk_data["text_path"]
                if not has_inline_text and isinstance(disk_data.get("text"), str):
                    has_inline_text = True
                    inline_text = disk_data["text"]
            else:
                items = []
        else:
            items = []

    if "total" not in data or data["total"] is None:
        data["total"] = len(items)
    if "shown" not in data or data["shown"] is None:
        returned = data.get("returned")
        data["shown"] = returned if isinstance(returned, int) and not isinstance(returned, bool) else len(items)
    if "truncated" not in data or data["truncated"] is None:
        total_val = data["total"]
        shown_val = data["shown"]
        data["truncated"] = (
            bool(shown_val < total_val)
            if isinstance(total_val, int)
            and not isinstance(total_val, bool)
            and isinstance(shown_val, int)
            and not isinstance(shown_val, bool)
            else False
        )

    return StoredResult(data, items, inline_text=inline_text, has_inline_text=has_inline_text)


class _BinaryStreamCapture(io.RawIOBase):
    def __init__(self, text_stream: "_StreamCapture") -> None:
        self._text_stream = text_stream

    def writable(self) -> bool:
        return True

    def write(self, b: Any) -> int:
        raw = bytes(b)
        if raw:
            self._text_stream.write(raw.decode("utf-8", errors="replace"))
        return len(raw)


class _StreamCapture(io.TextIOBase):
    def __init__(self, kind: str, emit_fn: Any) -> None:
        self._kind = kind
        self._emit = emit_fn
        self.buffer = _BinaryStreamCapture(self)

    @property
    def encoding(self) -> str:
        return "utf-8"

    @property
    def errors(self) -> str:
        return "replace"

    def writable(self) -> bool:
        return True

    def isatty(self) -> bool:
        return False

    def flush(self) -> None:
        return None

    def write(self, s: str) -> int:
        if not isinstance(s, str):
            raise TypeError(f"write() argument must be str, not {type(s).__name__}")
        if s:
            self._emit(self._kind, s)
        return len(s)

    def writelines(self, lines: Any) -> None:
        for line in lines:
            self.write(line)


class _ToolBridge:
    def __init__(self, worker: "_Worker") -> None:
        self._worker = worker

    async def _call(self, name: str, _args: Optional[dict[str, Any]] = None, /, **kwargs: Any) -> ToolResult:
        if _args is None:
            payload_args: dict[str, Any] = dict(kwargs)
        elif isinstance(_args, dict):
            payload_args = dict(_args)
            payload_args.update(kwargs)
        else:
            raise TypeError("Tool arguments must be a dict or keyword arguments")
        return await self._worker.call_tool(name, payload_args)

    async def snapshot_read(self, _args: Optional[dict[str, Any]] = None, /, **kwargs: Any) -> ToolResult:
        return await self._call("snapshot_read", _args, **kwargs)

    async def read(self, _args: Optional[dict[str, Any]] = None, /, **kwargs: Any) -> ToolResult:
        return await self._call("read", _args, **kwargs)

    async def lsp(self, _args: Optional[dict[str, Any]] = None, /, **kwargs: Any) -> ToolResult:
        return await self._call("lsp", _args, **kwargs)

    async def ast_grep(self, _args: Optional[dict[str, Any]] = None, /, **kwargs: Any) -> ToolResult:
        return await self._call("ast_grep", _args, **kwargs)

    async def result(
        self,
        id: Optional[Any] = None,
        *,
        query: Optional[str] = None,
        regex: Optional[bool] = None,
        offset: Optional[int] = None,
        limit: Optional[int] = None,
    ) -> StoredResult:
        payload_args: dict[str, Any] = {}
        if isinstance(id, dict):
            for k, v in id.items():
                if v is not None:
                    payload_args[k] = v
        elif isinstance(id, str):
            payload_args["id"] = id
        elif id is not None:
            raise TypeError("result id must be a string, dict, or None")
        if query is not None:
            payload_args["query"] = query
        if regex is not None:
            payload_args["regex"] = regex
        if offset is not None:
            payload_args["offset"] = offset
        if limit is not None:
            payload_args["limit"] = limit

        res = await self._worker.call_tool("result", payload_args)
        if res.is_error:
            raise RuntimeError(res.text or "Failed to load stored result")
        return _hydrate_stored_result(res.text)

    async def last_result(
        self,
        *,
        query: Optional[str] = None,
        regex: Optional[bool] = None,
        offset: Optional[int] = None,
        limit: Optional[int] = None,
    ) -> StoredResult:
        return await self.result("latest", query=query, regex=regex, offset=offset, limit=limit)

    async def results(self) -> list[ResultSummary]:
        res = await self._worker.call_tool("results", {})
        if res.is_error:
            raise RuntimeError(res.text or "Failed to list stored results")
        try:
            parsed = json.loads(res.text)
        except json.JSONDecodeError as exc:
            raise RuntimeError(f"Invalid JSON returned by results tool: {exc}") from exc
        if isinstance(parsed, dict) and isinstance(parsed.get("results"), list):
            entries = parsed["results"]
        elif isinstance(parsed, list):
            entries = parsed
        else:
            raise RuntimeError("Results tool returned non-list JSON payload")
        out: list[ResultSummary] = []
        for entry in entries:
            if not isinstance(entry, dict):
                raise RuntimeError("Results tool list contained non-object entry")
            out.append(ResultSummary(entry))
        return out


def _format_cell_exception(exc: BaseException) -> str:
    if isinstance(exc, SyntaxError):
        return "".join(traceback.format_exception_only(type(exc), exc)).rstrip("\n")
    tb = exc.__traceback__
    cur = tb
    while cur is not None:
        if cur.tb_frame.f_code.co_filename.startswith("<cell-"):
            tb = cur
            break
        cur = cur.tb_next
    return "".join(traceback.format_exception(type(exc), exc, tb)).rstrip("\n")


class _Worker:
    def __init__(self, proto_in: io.BufferedReader, proto_out: io.FileIO) -> None:
        self._proto_in = proto_in
        self._proto_out = proto_out
        self._send_lock = threading.Lock()
        self._loop: Optional[asyncio.AbstractEventLoop] = None
        self._eval_queue: Optional[asyncio.Queue[Optional[dict[str, Any]]]] = None
        self._shutting_down = False
        self._stdin_closed = False

        self._active_eval_id: Optional[str] = None
        self._active_cell_task: Optional[asyncio.Task[None]] = None
        self._interrupted_eval_id: Optional[str] = None
        self._cell_counter = 0
        self._call_counter = 0
        self._compiler_flags = 0
        self._pending_tools: dict[str, tuple[str, asyncio.Future[ToolResult]]] = {}

        # Create a clean __main__ module namespace isolated from runner internals.
        cell_module = types.ModuleType("__main__")
        sys.modules["__main__"] = cell_module
        self.user_globals: dict[str, Any] = cell_module.__dict__
        self.user_globals["__builtins__"] = __builtins__
        self.user_globals["tool"] = _ToolBridge(self)

        self._stdout_capture = _StreamCapture("stdout", self._emit_stream)
        self._stderr_capture = _StreamCapture("stderr", self._emit_stream)
        sys.stdout = self._stdout_capture  # type: ignore[assignment]
        sys.stderr = self._stderr_capture  # type: ignore[assignment]
        sys.__stdout__ = self._stdout_capture  # type: ignore[assignment]
        sys.__stderr__ = self._stderr_capture  # type: ignore[assignment]

    def send_frame(self, payload: dict[str, Any]) -> None:
        raw = (json.dumps(payload, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
        with self._send_lock:
            try:
                view = memoryview(raw)
                written = 0
                while written < len(raw):
                    n = self._proto_out.write(view[written:])
                    if n is None or n <= 0:
                        break
                    written += n
            except OSError:
                pass

    def _emit_stream(self, kind: str, data: str) -> None:
        eval_id = self._active_eval_id
        if eval_id is not None:
            self.send_frame({"type": kind, "id": eval_id, "data": data})

    async def call_tool(self, name: str, args: dict[str, Any]) -> ToolResult:
        eval_id = self._active_eval_id
        if eval_id is None:
            raise RuntimeError("tool calls are only valid during an active eval cell")
        if self._stdin_closed or self._shutting_down:
            raise RuntimeError("Cannot invoke tool after stdin closed")
        assert self._loop is not None
        # Validate JSON serializability before sending.
        json.dumps(args, ensure_ascii=False)
        self._call_counter += 1
        call_id = f"tc-{self._call_counter}"
        fut: asyncio.Future[ToolResult] = self._loop.create_future()
        self._pending_tools[call_id] = (eval_id, fut)
        self.send_frame({
            "type": "tool_call",
            "id": call_id,
            "evalId": eval_id,
            "name": name,
            "args": args,
        })
        try:
            return await fut
        finally:
            self._pending_tools.pop(call_id, None)

    def _resolve_tool_result(self, msg: dict[str, Any]) -> None:
        call_id = msg.get("id")
        if not isinstance(call_id, str):
            return
        entry = self._pending_tools.pop(call_id, None)
        if entry is None:
            return
        _, fut = entry
        if not fut.done():
            text = msg.get("text")
            text_str = text if isinstance(text, str) else ("" if text is None else str(text))
            is_error = bool(msg.get("isError", False))
            fut.set_result(ToolResult(text=text_str, is_error=is_error))

    def _cancel_tools_for_eval(self, eval_id: str, reason: str) -> None:
        for call_id in list(self._pending_tools.keys()):
            entry = self._pending_tools.get(call_id)
            if entry is not None and entry[0] == eval_id:
                self._pending_tools.pop(call_id, None)
                if not entry[1].done():
                    entry[1].set_exception(RuntimeError(reason))

    def _on_stdin_closed(self) -> None:
        if self._stdin_closed:
            return
        self._stdin_closed = True
        for call_id, (_, fut) in list(self._pending_tools.items()):
            self._pending_tools.pop(call_id, None)
            if not fut.done():
                fut.set_exception(RuntimeError("stdin closed"))
        if self._eval_queue is not None:
            self._eval_queue.put_nowait(None)

    def _request_exit(self) -> None:
        if self._shutting_down:
            return
        self._shutting_down = True
        self._stdin_closed = True
        for call_id, (_, fut) in list(self._pending_tools.items()):
            self._pending_tools.pop(call_id, None)
            if not fut.done():
                fut.set_exception(RuntimeError("Worker shutting down"))
        if self._active_cell_task is not None and not self._active_cell_task.done():
            self._active_cell_task.cancel()
        if self._eval_queue is not None:
            self._eval_queue.put_nowait(None)

    def _handle_sigint(self, _signum: int, frame: Any) -> None:
        if self._active_eval_id is None:
            return
        # If user code is currently executing on the Python call stack, raise KeyboardInterrupt directly.
        cur = frame
        while cur is not None:
            if cur.f_globals is self.user_globals or cur.f_code.co_filename.startswith("<cell-"):
                raise KeyboardInterrupt()
            cur = cur.f_back
        # Otherwise the cell is suspended inside the event loop; cancel the active task.
        self._interrupted_eval_id = self._active_eval_id
        if self._loop is not None and self._active_cell_task is not None and not self._active_cell_task.done():
            self._loop.call_soon_threadsafe(self._active_cell_task.cancel)

    def _handle_sigterm(self, _signum: int, _frame: Any) -> None:
        if self._loop is not None:
            self._loop.call_soon_threadsafe(self._request_exit)

    def _stdin_reader(self) -> None:
        assert self._loop is not None
        assert self._eval_queue is not None
        try:
            while True:
                raw_line = self._proto_in.readline()
                if not raw_line:
                    break
                line = raw_line.decode("utf-8", errors="replace").strip()
                if not line:
                    continue
                try:
                    msg = json.loads(line)
                except json.JSONDecodeError:
                    continue
                if not isinstance(msg, dict):
                    continue
                msg_type = msg.get("type")
                if msg_type == "tool_result":
                    self._loop.call_soon_threadsafe(self._resolve_tool_result, msg)
                elif msg_type == "eval":
                    self._loop.call_soon_threadsafe(self._eval_queue.put_nowait, msg)
                elif msg_type == "exit":
                    break
        except OSError:
            pass
        finally:
            try:
                self._loop.call_soon_threadsafe(self._on_stdin_closed)
            except RuntimeError:
                pass

    async def _execute_cell(self, msg: dict[str, Any]) -> None:
        eval_id = str(msg.get("id", ""))
        code = msg.get("code")
        cwd = msg.get("cwd")

        self._active_eval_id = eval_id
        self._interrupted_eval_id = None
        try:
            if not isinstance(code, str):
                self.send_frame({"type": "done", "id": eval_id, "ok": False, "error": "Missing or invalid 'code' field"})
                return

            if isinstance(cwd, str) and cwd:
                os.chdir(cwd)

            self._cell_counter += 1
            filename = f"<cell-{self._cell_counter}>"
            tree = ast.parse(code, filename=filename, mode="exec")
            if not tree.body:
                self.send_frame({"type": "done", "id": eval_id, "ok": True})
                return

            if isinstance(tree.body[-1], ast.Expr):
                last_expr = tree.body[-1]
                assign = ast.Assign(
                    targets=[ast.Name(id=_SENTINEL, ctx=ast.Store())],
                    value=last_expr.value,
                )
                ast.copy_location(assign, last_expr)
                ast.fix_missing_locations(assign)
                tree.body[-1] = assign

            flags = self._compiler_flags | ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
            code_obj = compile(tree, filename, "exec", flags=flags, dont_inherit=True)
            self._compiler_flags |= code_obj.co_flags & _FUTURE_FLAG_MASK

            self.user_globals.pop(_SENTINEL, None)
            result = eval(code_obj, self.user_globals)
            if inspect.iscoroutine(result):
                await result

            last_val = self.user_globals.pop(_SENTINEL, _NO_VALUE)
            done: dict[str, Any] = {"type": "done", "id": eval_id, "ok": True}
            if last_val is not _NO_VALUE and last_val is not None:
                try:
                    done["value"] = repr(last_val)
                except Exception:
                    done["value"] = f"<{type(last_val).__name__}>"
            self.send_frame(done)
        except asyncio.CancelledError:
            if self._shutting_down:
                raise
            err = "KeyboardInterrupt" if self._interrupted_eval_id == eval_id else "Cell cancelled"
            self.send_frame({"type": "done", "id": eval_id, "ok": False, "error": err})
        except BaseException as exc:
            self.send_frame({"type": "done", "id": eval_id, "ok": False, "error": _format_cell_exception(exc)})
        finally:
            self.user_globals.pop(_SENTINEL, None)
            self._cancel_tools_for_eval(eval_id, "Cell finished or interrupted")
            self._active_eval_id = None
            self._interrupted_eval_id = None

    async def _run_async(self) -> None:
        self._loop = asyncio.get_running_loop()
        self._eval_queue = asyncio.Queue()

        signal.signal(signal.SIGINT, self._handle_sigint)
        if hasattr(signal, "SIGTERM"):
            signal.signal(signal.SIGTERM, self._handle_sigterm)

        reader = threading.Thread(target=self._stdin_reader, name="ndjson-stdin", daemon=True)
        reader.start()

        self.send_frame({"type": "ready"})

        while not self._shutting_down:
            msg = await self._eval_queue.get()
            if msg is None or self._shutting_down:
                break
            task = asyncio.create_task(self._execute_cell(msg))
            self._active_cell_task = task
            try:
                await task
            except asyncio.CancelledError:
                if self._shutting_down:
                    break
            finally:
                self._active_cell_task = None

    def run(self) -> None:
        loop = asyncio.new_event_loop()
        asyncio.set_event_loop(loop)
        try:
            loop.run_until_complete(self._run_async())
        finally:
            try:
                loop.run_until_complete(loop.shutdown_asyncgens())
            except Exception:
                pass
            loop.close()


def main() -> None:
    proto_in, proto_out = _setup_protocol_fds()
    worker = _Worker(proto_in, proto_out)
    worker.run()


if __name__ == "__main__":
    main()
