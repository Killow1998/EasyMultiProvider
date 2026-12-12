import itertools
import json
import queue
import re
import threading
import time
from concurrent.futures import Future, TimeoutError

MAX_FRAME_BYTES = 16 * 1024 * 1024
CANCEL_REQUEST = "$/cancelRequest"


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


class FrameError(ValueError):
    pass


def unique_object(items):
    result = {}
    for key, value in items:
        if key in result:
            raise FrameError("duplicate JSON key")
        result[key] = value
    return result


def invalid_constant(value):
    raise FrameError("invalid JSON constant: " + value)


def read_frame(reader):
    remaining = MAX_FRAME_BYTES
    length = None
    while True:
        line = reader.readline(remaining)
        if not line and remaining == MAX_FRAME_BYTES:
            return None
        if not line.endswith(b"\r\n"):
            raise FrameError("invalid frame header")
        remaining -= len(line)
        if line == b"\r\n":
            break
        try:
            name, separator, value = line[:-2].decode("utf-8").partition(": ")
        except UnicodeDecodeError as error:
            raise FrameError("invalid frame header") from error
        if not separator:
            raise FrameError("invalid frame header")
        if name.lower() == "content-length":
            if length is not None or not re.fullmatch(r"\+?[0-9]+", value):
                raise FrameError("invalid Content-Length")
            try:
                length = int(value)
            except ValueError as error:
                raise FrameError("invalid frame length") from error
    if length is None or length > remaining:
        raise FrameError("invalid frame length")
    body = reader.read(length)
    if len(body) != length:
        raise FrameError("truncated frame")
    message = json.loads(
        body.decode("utf-8"), object_pairs_hook=unique_object, parse_constant=invalid_constant
    )
    if not isinstance(message, dict):
        raise FrameError("invalid JSON-RPC message")
    return message


def encode(**message):
    body = json.dumps({"jsonrpc": "2.0", **message}, ensure_ascii=False, allow_nan=False).encode(
        "utf-8"
    )
    header = f"Content-Length: {len(body)}\r\n\r\n".encode("ascii")
    if len(header) + len(body) > MAX_FRAME_BYTES:
        raise FrameError("invalid frame length")
    return header + body


def encode_reply(identifier, **reply):
    try:
        return encode(id=identifier, **reply)
    except (ValueError, TypeError, RecursionError):
        return encode(id=identifier, error={"code": -32603, "message": "invalid frame length"})


def request_id(value, prefix):
    if (
        not isinstance(value, str)
        or not re.fullmatch(prefix + r"(0|[1-9][0-9]{0,19})", value)
        or int(value[2:]) >= 2**64
    ):
        raise FrameError("invalid request ID")
    return value


class Peer:
    def __init__(self, handlers):
        self.handlers = handlers
        self.lock = threading.Lock()
        self.closed = threading.Event()
        self.error = None
        self.frames = queue.SimpleQueue()
        self.ids = itertools.count(1)
        self.pending = {}
        self.incoming = {}

    def run(self, reader, writer):
        threading.Thread(target=self.write, args=(writer,), daemon=True).start()
        threading.Thread(target=self.read, args=(reader,), daemon=True).start()
        self.closed.wait()
        if self.error is not None:
            raise self.error

    def disconnect(self, error=None):
        with self.lock:
            if self.closed.is_set():
                return
            self.error = error
            for reply in self.pending.values():
                reply.set_exception(ConnectionError("peer disconnected"))
            self.pending.clear()
            for cancelled in self.incoming.values():
                cancelled.set()
            self.incoming.clear()
            self.frames.put(None)
            self.closed.set()

    def write(self, writer):
        try:
            while (frame := self.frames.get()) is not None and not self.closed.is_set():
                remaining = memoryview(frame)
                while remaining:
                    remaining = remaining[writer.write(remaining):]
                writer.flush()
        except OSError as error:
            self.disconnect(error)

    def call(self, method, params, timeout):
        deadline = None if timeout is None else time.monotonic() + timeout
        reply = Future()
        with self.lock:
            if self.closed.is_set():
                raise ConnectionError("peer disconnected")
            identifier = f"m:{next(self.ids)}"
            frame = encode(id=identifier, method=method, params=params)
            if deadline is not None and time.monotonic() >= deadline:
                raise TimeoutError()
            self.pending[identifier] = reply
            self.frames.put(frame)
        try:
            return reply.result(None if deadline is None else max(0, deadline - time.monotonic()))
        except TimeoutError:
            with self.lock:
                if self.pending.pop(identifier, None) is not None:
                    self.frames.put(encode(method=CANCEL_REQUEST, params={"id": identifier}))
            raise

    def read(self, reader):
        try:
            while not self.closed.is_set():
                message = read_frame(reader)
                if message is None:
                    break
                self.dispatch(message)
        except (OSError, EOFError, ValueError, TypeError, KeyError, RuntimeError) as error:
            self.disconnect(error)
        else:
            self.disconnect()

    def dispatch(self, message):
        method = message.get("method")
        params = message.get("params")
        if "method" not in message:
            identifier = request_id(message["id"], "m:")
            if ("error" in message) == ("result" in message):
                raise FrameError("invalid reply")
            error = None
            result = message.get("result")
            if "error" in message:
                response_error = message["error"]
                if not isinstance(response_error, dict):
                    raise FrameError("invalid reply error")
                code = response_error.get("code")
                description = response_error.get("message")
                if (
                    type(code) is not int
                    or not -(2**31) <= code < 2**31
                    or not isinstance(description, str)
                ):
                    raise FrameError("invalid reply error")
                error = RpcError(code, description)
            with self.lock:
                reply = self.pending.pop(identifier, None)
                if reply is not None:
                    if error is None:
                        reply.set_result(result)
                    else:
                        reply.set_exception(error)
            return
        if not isinstance(method, str):
            raise FrameError("invalid method")
        if method == CANCEL_REQUEST and "id" not in message:
            identifier = request_id(params["id"], "h:")
            with self.lock:
                cancelled = self.incoming.get(identifier)
                if cancelled is not None:
                    cancelled.set()
            return
        identifier = request_id(message["id"], "h:") if "id" in message else None
        handler = self.handlers.get(method)
        cancelled = threading.Event()
        with self.lock:
            if self.closed.is_set():
                return
            if identifier in self.incoming:
                raise FrameError("duplicate request ID")
            if handler is None:
                if identifier is not None:
                    self.frames.put(encode_reply(identifier, error={"code": -32601, "message": method}))
                return
            key = identifier if identifier is not None else cancelled
            self.incoming[key] = cancelled
            threading.Thread(
                target=self.handle, args=(handler, params, key, cancelled), daemon=True
            ).start()

    def handle(self, handler, params, key, cancelled):
        try:
            reply = {"result": handler(params, cancelled, self)}
        except RpcError as error:
            reply = {"error": {"code": error.code, "message": str(error)}}
        except Exception:
            reply = {"error": {"code": -32603, "message": "internal error"}}
        frame = encode_reply(key, **reply) if isinstance(key, str) else None
        with self.lock:
            self.incoming.pop(key, None)
            if frame is not None and not self.closed.is_set():
                self.frames.put(frame)
