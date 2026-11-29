import argparse
import concurrent.futures
import http.client
import json
import logging
import logging.handlers
import secrets
import select
import socket
import sqlite3
import stat
import sys
import threading
import time
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

from engine import AeroError, Engine, digest, expand_continuation
from events import ResponseEvents
from profiles import encoded, route_name
from settings import DEFAULT_RUNTIME, ROOT, gateway_key, load_config


class Cancellation:
    def __init__(self):
        self.event = threading.Event()
        self.lock = threading.Lock()
        self.connection = None
        self.stream_socket = None

    def __call__(self):
        return self.event.is_set()

    def attach(self, connection):
        with self.lock:
            self.connection = connection
            if self.event.is_set():
                self._shutdown_locked()
                return False
            return True

    def publish(self, stream_socket):
        with self.lock:
            self.stream_socket = stream_socket
            if self.event.is_set():
                self._shutdown_locked()
                return False
            return True

    def detach(self, connection):
        with self.lock:
            if self.connection is connection:
                self.connection = None
                self.stream_socket = None

    def _shutdown_locked(self):
        target = self.stream_socket or (
            self.connection.sock if self.connection else None
        )
        if target is not None:
            try:
                target.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        if self.connection:
            try:
                self.connection.close()
            except OSError:
                pass

    def cancel(self):
        with self.lock:
            self.event.set()
            self._shutdown_locked()


class CoreError(AeroError):
    def __init__(self, status, payload):
        error = payload["error"]
        super().__init__(error["message"], status, error["code"])
        self.payload = payload


class EmpBackend:
    def __init__(
        self, base_url, token, session, on_event=None, headers=None, operation=None,
        pair=None,
    ):
        self.url = urlsplit(base_url)
        self.token = token
        self.session = session
        self.pair = pair
        self.on_event = on_event
        self.headers = headers or {}
        self.operation = operation

    def __call__(self, body, cancelled):
        return self.request(body, cancelled, "/responses")

    def compact(self, body, cancelled):
        return self.request(body, cancelled, "/responses/compact")

    def respond_for_role(self, body, cancelled, role):
        return self.request(body, cancelled, "/responses", role)

    def request(self, body, cancelled, path, role=None):
        connection_class = (
            http.client.HTTPSConnection
            if self.url.scheme == "https"
            else http.client.HTTPConnection
        )
        connection = connection_class(self.url.hostname, self.url.port, timeout=2)
        if not cancelled.attach(connection):
            connection.close()
            raise AeroError("request cancelled", 499)
        try:
            if cancelled():
                raise AeroError("request cancelled", 499)
            connection.connect()
            if not cancelled.publish(connection.sock):
                raise AeroError("request cancelled", 499)
            connection.sock.settimeout(None)
            if cancelled():
                raise AeroError("request cancelled", 499)
            headers = {
                **self.headers,
                "Authorization": "Bearer " + self.token,
                "User-Agent": "aero/0.1",
                "X-EMP-Client": "aero",
            }
            if self.operation:
                headers["x-emp-operation"] = self.operation
            if body is not None:
                headers["Content-Type"] = "application/json"
                headers["session-id"] = self.session + ":" + digest(body["model"])[:12]
                if role:
                    headers["x-emp-aero-role-session"] = digest([self.pair, role])
            connection.request(
                "POST",
                self.url.path.rstrip("/") + path if body is not None else path,
                body=json.dumps(body, ensure_ascii=False).encode() if body is not None else None,
                headers=headers,
            )
            response = connection.getresponse()
            if cancelled():
                raise AeroError("request cancelled", 499)
            if response.status != 200:
                detail = response.read(4096).decode(errors="replace")
                if self.operation:
                    try:
                        payload = json.loads(detail)
                        code = payload["error"]["code"]
                    except (ValueError, KeyError, TypeError):
                        pass
                    else:
                        if isinstance(code, str) and (
                            code.startswith("workspace_")
                            or code in (
                                "aero_recursive_route",
                                "callback_backend_unsupported",
                                "history_reconstruction_failed",
                            )
                        ):
                            raise CoreError(response.status, payload)
                raise AeroError(f"EMP returned HTTP {response.status}: {detail}", 502)
            if "text/event-stream" not in response.getheader("Content-Type", ""):
                final = json.load(response)
                if cancelled():
                    raise AeroError("request cancelled", 499)
                return final
            data = []
            final = None
            for line in response:
                if cancelled():
                    raise AeroError("request cancelled", 499)
                line = line.rstrip(b"\r\n")
                if line.startswith(b"data:"):
                    value = line[5:]
                    data.append(value[1:] if value.startswith(b" ") else value)
                elif not line and data:
                    payload = b"\n".join(data)
                    data.clear()
                    if payload == b"[DONE]":
                        continue
                    event = json.loads(payload)
                    if self.on_event and path == "/responses":
                        self.on_event(event)
                    if event.get("type") in (
                        "response.completed",
                        "response.incomplete",
                    ):
                        final = event["response"]
                    elif event.get("type") in ("error", "response.failed"):
                        raise AeroError(
                            "EMP stream failed: "
                            + json.dumps(
                                event.get("error")
                                or event.get("response", {}).get("error"),
                                ensure_ascii=False,
                            ),
                            502,
                        )
            if final is None:
                raise AeroError("EMP stream ended without a completed response", 502)
            if cancelled():
                raise AeroError("request cancelled", 499)
            return final
        except AeroError:
            raise
        except Exception as error:
            if cancelled():
                raise AeroError("request cancelled", 499) from error
            raise
        finally:
            cancelled.detach(connection)
            connection.close()


def configure_worker_diagnostics():
    logging.raiseExceptions = False
    sys.excepthook = lambda kind, *_: print(f"Aero worker failed: {kind.__name__}", file=sys.stderr)
    threading.excepthook = lambda error: sys.excepthook(error.exc_type, None, None)


class StoreUnavailable(Exception):
    def __init__(self, corrupt):
        self.corrupt = corrupt


class Store:
    LOAD = "SELECT state FROM sessions WHERE id = ?"
    SAVE = "INSERT INTO sessions VALUES (?, ?) ON CONFLICT(id) DO UPDATE SET state = excluded.state"

    def __init__(self, directory, deferred=False):
        self.path = directory / "sessions.sqlite3"
        self.db = None
        self.lock = threading.RLock()
        self.locks = {}
        if deferred:
            try:
                metadata = self.path.stat()
            except FileNotFoundError:
                return
            except OSError as error:
                raise StoreUnavailable(False) from error
            if not stat.S_ISREG(metadata.st_mode):
                raise StoreUnavailable(False)
            try:
                uri = self.path.absolute().as_uri() + "?mode=ro&immutable=1"
                with closing(sqlite3.connect(uri, uri=True)) as db:
                    db.execute("PRAGMA schema_version").fetchone()
                    db.execute("EXPLAIN " + self.LOAD, (None,))
                    db.execute("EXPLAIN " + self.SAVE, (None, None))
            except sqlite3.Error as error:
                code = getattr(error, "sqlite_errorcode", None)
                if code is None:
                    corrupt = type(error) is sqlite3.DatabaseError or str(error).startswith((
                        "no such table:",
                        "no such column:",
                        "table sessions has ",
                        "ON CONFLICT clause does not match ",
                    ))
                else:
                    corrupt = (code & 0xff) in (
                        sqlite3.SQLITE_ERROR, sqlite3.SQLITE_CORRUPT, sqlite3.SQLITE_NOTADB
                    )
                raise StoreUnavailable(corrupt) from error
        else:
            self.open()

    def open(self):
        if self.db is None:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            db = sqlite3.connect(self.path, check_same_thread=False)
            try:
                self.path.chmod(0o600)
                db.execute(
                    "CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, state TEXT NOT NULL)"
                )
                db.commit()
            except (OSError, sqlite3.Error):
                db.close()
                raise
            self.db = db
        return self.db

    def session_lock(self, key):
        with self.lock:
            return self.locks.setdefault(key, threading.Lock())

    def get(self, key):
        with self.lock:
            row = self.open().execute(
                self.LOAD, (key,)
            ).fetchone()
            return json.loads(row[0]) if row else None

    def put(self, key, state):
        with self.lock:
            db = self.open()
            db.execute(
                self.SAVE,
                (key, json.dumps(state, ensure_ascii=False)),
            )
            db.commit()

    def close(self):
        if self.db is not None:
            self.db.close()


class GatewayServer(ThreadingHTTPServer):
    daemon_threads = True
    block_on_close = True

    def handle_error(self, _request, _client_address):
        print("Aero HTTP handler failed", file=sys.stderr)

    def __init__(self, address, handler, endpoint=None):
        self.stop_event = threading.Event()
        self.lifecycle = threading.Condition()
        self.active_requests = 0
        self.accepting = True
        self.sockets = set()
        self.cancellations = set()
        self.threads = set()
        super().__init__(address, handler, bind_and_activate=endpoint is None)
        if endpoint is not None:
            self.socket.close()
            self.socket = endpoint
            self.server_address = endpoint.getsockname()
            self.server_name, self.server_port = self.server_address

    def register_cancellation(self, cancellation):
        with self.lifecycle:
            if self.stop_event.is_set():
                cancellation.cancel()
                return False
            self.cancellations.add(cancellation)
            return True

    def unregister_cancellation(self, cancellation):
        with self.lifecycle:
            self.cancellations.discard(cancellation)

    def commit(self, cancellation, save, connected):
        with self.lifecycle:
            with cancellation.lock:
                if (
                    self.stop_event.is_set()
                    or cancellation.event.is_set()
                    or not connected()
                ):
                    return False
                save()
                return True

    def process_request(self, request, client_address):
        with self.lifecycle:
            if self.stop_event.is_set() or not self.accepting:
                try:
                    request.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                self.shutdown_request(request)
                return
            self.sockets.add(request)
            self.active_requests += 1
            thread = threading.Thread(
                target=self.process_request_thread,
                args=(request, client_address),
            )
            thread.daemon = self.daemon_threads
            self.threads.add(thread)
            try:
                thread.start()
            except Exception:
                self.threads.discard(thread)
                self.active_requests -= 1
                self.lifecycle.notify_all()
                self.shutdown_request(request)
                raise

    def process_request_thread(self, request, client_address):
        try:
            self.finish_request(request, client_address)
        except Exception:
            self.handle_error(request, client_address)
        finally:
            self.shutdown_request(request)
            with self.lifecycle:
                self.threads.discard(threading.current_thread())
                self.active_requests -= 1
                self.lifecycle.notify_all()

    def shutdown_request(self, request):
        with self.lifecycle:
            self.sockets.discard(request)
        super().shutdown_request(request)

    def _begin_stop(self):
        with self.lifecycle:
            if self.stop_event.is_set():
                return
            self.stop_event.set()
            sockets = list(self.sockets)
            cancellations = list(self.cancellations)
        for request in sockets:
            try:
                request.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
        for cancellation in cancellations:
            cancellation.cancel()

    def shutdown(self):
        self._begin_stop()
        super().shutdown()

    def drain(self):
        with self.lifecycle:
            self.accepting = False
        super().shutdown()
        self.socket.close()
        with self.lifecycle:
            while self.active_requests:
                self.lifecycle.wait()
        self.server_close()

    def server_close(self):
        self._begin_stop()
        super().server_close()
        with self.lifecycle:
            threads = list(self.threads)
        for thread in threads:
            thread.join()
        with self.lifecycle:
            while self.active_requests:
                self.lifecycle.wait()


def handler_for(
    config,
    store,
    logger,
    backend_factory=None,
    token=None,
    config_path=None,
    upstream_key=None,
    callback=None,
):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, format, *args):
            pass

        def allowed(self):
            origin = self.headers.get("Origin")
            if origin and origin != "http://" + self.headers.get("Host", ""):
                return False
            return token is None or secrets.compare_digest(
                self.headers.get("Authorization", ""), "Bearer " + token
            )

        def send_json(self, status, body, headers=()):
            payload = json.dumps(body, ensure_ascii=False).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            for name, value in headers:
                self.send_header(name, value)
            self.close_connection = True
            self.end_headers()
            self.wfile.write(payload)

        def client_gone(self):
            try:
                readable, _, _ = select.select([self.connection], [], [], 0)
                return bool(readable and not self.connection.recv(1, socket.MSG_PEEK))
            except (OSError, ValueError):
                return True

        def stream_write(self, payload, cancellation):
            if cancellation() or self.client_gone():
                cancellation.cancel()
                return False
            try:
                self.wfile.write(payload)
                self.wfile.flush()
                return True
            except (BrokenPipeError, ConnectionResetError, OSError):
                cancellation.cancel()
                return False

        def forward_media(self, payload, cancellation):
            settings = (
                json.loads(config_path.read_bytes())
                if config_path
                else self.server.configuration
            )
            target = urlsplit(settings["upstream"])
            connection_type = (
                http.client.HTTPSConnection
                if target.scheme == "https"
                else http.client.HTTPConnection
            )
            connection = connection_type(target.hostname, target.port, timeout=2)
            if not cancellation.attach(connection):
                return
            self.close_connection = True
            try:
                connection.connect()
                if not cancellation.publish(connection.sock):
                    return
                connection.sock.settimeout(None)
                headers = {
                    key: value
                    for key, value in self.headers.items()
                    if key.lower()
                    not in (
                        "host",
                        "authorization",
                        "x-aero-caller-id",
                        "x-aero-caller-key",
                        "content-length",
                        "transfer-encoding",
                    )
                }
                headers["Authorization"] = "Bearer " + self.headers.get(
                    "X-Aero-Caller-Key", upstream_key or token
                )
                headers["Content-Length"] = str(len(payload))
                if self.headers.get("Upgrade", "").lower() != "websocket":
                    headers["Connection"] = "close"
                connection.request(
                    self.command,
                    target.path.rstrip("/") + self.path.removeprefix("/v1"),
                    body=payload,
                    headers=headers,
                )
                while not cancellation():
                    readable, _, _ = select.select(
                        [connection.sock, self.connection], [], [], 0.05
                    )
                    if self.connection in readable:
                        data = self.connection.recv(65536)
                        if not data:
                            return
                        connection.sock.sendall(data)
                    if connection.sock in readable:
                        data = connection.sock.recv(65536)
                        if not data or not self.stream_write(data, cancellation):
                            return
            finally:
                cancellation.detach(connection)
                connection.close()

        def do_GET(self):
            if callback is not None:
                self.send_json(404, {"error": {"message": "not found"}})
            elif self.path == "/healthz":
                self.send_json(
                    200,
                    {
                        "status": "ok",
                        "models": list(self.server.configuration["models"]),
                    },
                )
            elif (
                self.path.split("?", 1)[0] in ("/v1/models", "/models")
                and self.allowed()
            ):
                self.send_json(
                    200,
                    {
                        "object": "list",
                        "data": [
                            {"id": model, "object": "model", "owned_by": "aero"}
                            for model in self.server.configuration["models"]
                        ],
                    },
                )
            elif self.path.startswith("/v1/live/") and self.allowed():
                cancellation = Cancellation()
                if self.server.register_cancellation(cancellation):
                    try:
                        self.forward_media(b"", cancellation)
                    finally:
                        cancellation.cancel()
                        self.server.unregister_cancellation(cancellation)
            else:
                self.send_json(404, {"error": {"message": "not found"}})

        def do_POST(self):
            streaming = False
            cancellation = Cancellation()
            registered = self.server.register_cancellation(cancellation)
            locked = False
            try:
                if not registered:
                    return
                if not self.allowed():
                    raise AeroError(
                        "local Codex caller authentication is required", 401
                    )
                size = int(self.headers.get("Content-Length", "0"))
                body_limit = 64 * 1024 * 1024
                if size <= 0 or (callback is None and size > body_limit):
                    raise AeroError("request body must be 1..67108864 bytes")
                payload = self.rfile.read(size)
                if callback is None and self.path in (
                    "/v1/images/generations",
                    "/v1/images/edits",
                    "/v1/live",
                ):
                    self.forward_media(payload, cancellation)
                    return
                if self.path not in ("/v1/responses", "/v1/responses/compact"):
                    raise AeroError("Unknown inference endpoint", 404)
                body = json.loads(payload)
                request_id = None
                if callback is None:
                    session = (
                        self.headers.get("session-id")
                        or self.headers.get("session_id")
                        or body.get("prompt_cache_key")
                    )
                    if not isinstance(session, str) or not session:
                        raise AeroError("session_id header or prompt_cache_key is required")
                    caller = (
                        self.headers.get("X-Aero-Caller-Id", "local")
                        if upstream_key
                        else "local"
                    )
                    request_headers = self.headers
                    request_config = (
                        json.loads(config_path.read_bytes())
                        if config_path
                        else self.server.configuration
                    )
                else:
                    context, body = body, body["body"]
                    if size > body_limit and len(
                        json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode()
                    ) > body_limit:
                        raise AeroError("request body must be 1..67108864 bytes")
                    request_headers = context["headers"]
                    session = context["thread_id"]
                    if session is None:
                        session = next(
                            (
                                request_headers[name]
                                for name in ("session-id", "session_id", "x-session-id")
                                if name in request_headers
                            ),
                            body.get("prompt_cache_key"),
                        )
                    if not isinstance(session, str):
                        raise AeroError(
                            "Aero requires a stable session-id header or prompt_cache_key.",
                            code="aero_session_required",
                        )
                    # API2 sent the session as a header; its parser drops leading
                    # blanks and reads the UTF-8 bytes as Latin-1.
                    session = session.lstrip(" \t")
                    session = (
                        session.encode("utf-8").decode("latin-1")
                        if session
                        else body.get("prompt_cache_key")
                    )
                    if not isinstance(session, str) or not session:
                        raise AeroError("session_id header or prompt_cache_key is required")
                    caller = context["caller_id"]
                    request_id = context["request_id"]
                    profile = next(
                        profile
                        for profile in reversed(context["settings"])
                        if any(
                            body["model"] in (route, encoded(route))
                            for route in [route_name(profile["name"]), *profile["route_names"]]
                        )
                    )
                    request_config = {
                        "upstream": callback[0],
                        "models": {body["model"]: profile},
                    }
                scope = [session, body.get("model")]
                if caller != "local":
                    scope.insert(0, caller)
                key = digest(scope)

                def observe(event):
                    fields = {"session": key[:12], **event}
                    if request_id:
                        fields["request_id"] = request_id
                    logger.info(json.dumps(fields, ensure_ascii=False))

                items = body.get("input", [])
                compact = self.path.endswith("/compact") or (
                    isinstance(items, list)
                    and bool(items)
                    and items[-1].get("type") == "compaction_trigger"
                )
                events = (
                    ResponseEvents(body.get("model")) if body.get("stream") else None
                )
                backend = (
                    backend_factory(session)
                    if backend_factory
                    else EmpBackend(
                        request_config["upstream"],
                        callback[1]
                        if callback
                        else self.headers.get("X-Aero-Caller-Key", upstream_key or token),
                        session,
                        events.upstream if events and not compact else None,
                        {
                            key: value
                            for key, value in request_headers.items()
                            if key.lower()
                            in (
                                "x-codex-turn-metadata",
                                "x-codex-thread-id",
                                "x-codex-parent-thread-id",
                                "originator",
                                "version",
                            )
                        },
                        self.headers["x-emp-operation"] if callback else None,
                        key,
                    )
                )
                engine = Engine(
                    request_config, backend, lambda state: None,
                    backend.respond_for_role if callback and not backend_factory else None,
                )
                session_lock = store.session_lock(key)
                while not session_lock.acquire(timeout=0.05):
                    if cancellation() or self.client_gone():
                        cancellation.cancel()
                        raise AeroError("request cancelled", 499)
                locked = True
                try:
                    if cancellation():
                        raise AeroError("request cancelled", 499)
                    previous = store.get(key)
                    original = body
                    body = expand_continuation(body, previous)
                    with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
                        if engine.needs_history(body, previous):
                            if callback is None:
                                self.send_response(409)
                                self.send_header("X-Aero-History", "required")
                                self.send_header("Content-Length", "0")
                                self.send_header("Connection", "close")
                                self.close_connection = True
                                self.end_headers()
                                return
                            history = pool.submit(
                                backend.request, None, cancellation, "/context/materialize"
                            )
                            while not concurrent.futures.wait((history,), timeout=0.05).done:
                                if cancellation() or self.client_gone():
                                    cancellation.cancel()
                                    return
                            visible = history.result()["input"]
                            if len(json.dumps(
                                {**original, "_aero_visible_input": visible},
                                ensure_ascii=False,
                                separators=(",", ":"),
                            ).encode()) > body_limit:
                                raise AeroError("request body must be 1..67108864 bytes")
                            body["_aero_visible_input"] = visible
                        if events:
                            streaming = True
                            self.send_response(200)
                            self.send_header("Content-Type", "text/event-stream")
                            self.send_header("Cache-Control", "no-cache")
                            self.send_header("Connection", "close")
                            self.end_headers()
                            self.close_connection = True
                            if not self.stream_write(b": aero connected\n\n", cancellation):
                                return
                        future = (
                            pool.submit(
                                engine.compact, body, previous, cancellation, observe
                            )
                            if compact
                            else pool.submit(
                                engine.run,
                                body,
                                previous,
                                cancellation,
                                observe,
                                events,
                            )
                        )
                        heartbeat = time.monotonic()
                        while True:
                            if events:
                                frames = events.drain()
                                if frames and not self.stream_write(
                                    frames, cancellation
                                ):
                                    return
                            done, _ = concurrent.futures.wait((future,), timeout=0.05)
                            if done:
                                response, candidate = future.result()
                                break
                            if cancellation() or self.client_gone():
                                cancellation.cancel()
                                observe({"kind": "cancelled"})
                                return
                            if streaming and time.monotonic() - heartbeat >= 1:
                                if not self.stream_write(
                                    b": aero working\n\n", cancellation
                                ):
                                    return
                                heartbeat = time.monotonic()
                    if not self.server.commit(
                        cancellation,
                        lambda: store.put(key, candidate),
                        lambda: not self.client_gone(),
                    ):
                        observe({"kind": "cancelled"})
                        return
                    if streaming:
                        events.finish(response)
                        self.stream_write(events.drain(), cancellation)
                    else:
                        if cancellation() or self.client_gone():
                            cancellation.cancel()
                            return
                        self.send_json(200, response)
                finally:
                    if locked:
                        session_lock.release()
                        locked = False
            except (BrokenPipeError, ConnectionResetError):
                cancellation.cancel()
            except AeroError as error:
                if cancellation():
                    logger.info(json.dumps({"kind": "cancelled"}, ensure_ascii=False))
                    return
                status = error.status
                self.report_error(status, error, streaming)
            except Exception as error:
                cancellation.cancel()
                if not self.client_gone():
                    self.report_error(500, error, streaming)
            finally:
                cancellation.cancel()
                if registered:
                    self.server.unregister_cancellation(cancellation)

        def report_error(self, status, error, streaming):
            logger.error(
                json.dumps(
                    {
                        "kind": "request_failed",
                        "status": status,
                        "error": str(error),
                    },
                    ensure_ascii=False,
                )
            )
            code = error.code if isinstance(error, AeroError) else "aero_error"
            payload = {
                "error": {"type": "aero_error", "code": code, "message": str(error)}
            }
            if isinstance(error, CoreError):
                payload = error.payload
            if self.server.stop_event.is_set():
                return
            try:
                if streaming:
                    event = {
                        "type": "response.failed",
                        "response": {
                            "id": "resp_aero_failed",
                            "status": "failed",
                            "error": (
                                error.payload["error"]
                                if isinstance(error, CoreError)
                                else {"code": code, "message": str(error)}
                            ),
                        },
                    }
                    self.wfile.write(
                        (
                            "event: response.failed\ndata: "
                            + json.dumps(event, ensure_ascii=False)
                            + "\n\n"
                        ).encode()
                    )
                    self.wfile.flush()
                else:
                    headers = ()
                    if code == "history_reconstruction_failed":
                        headers = (("X-Aero-History", payload["error"]["reason"]),)
                    elif code == "aero_session_required":
                        headers = (("X-Aero-Error", code),)
                    self.send_json(status, payload, headers)
            except OSError:
                self.close_connection = True

    return Handler


def create_server(
    config,
    directory,
    port=0,
    backend_factory=None,
    token=None,
    config_path=None,
    upstream_key=None,
    endpoint=None,
    callback=None,
    deferred=False,
):
    store = Store(directory, deferred=deferred)
    logger = logging.getLogger("aero." + str(directory))
    logger.setLevel(logging.INFO)
    logger.propagate = False
    if not logger.handlers:
        handler = logging.handlers.RotatingFileHandler(
            directory / "events.jsonl",
            maxBytes=10_000_000,
            backupCount=9,
            encoding="utf-8",
            delay=deferred,
        )
        handler.setFormatter(logging.Formatter("%(message)s"))
        logger.addHandler(handler)
    server = GatewayServer(
        ("127.0.0.1", port),
        handler_for(
            config, store, logger, backend_factory, token, config_path, upstream_key, callback
        ),
        endpoint=endpoint,
    )
    server.configuration = config
    return server, store


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--config", type=Path, default=ROOT / "profiles.json")
    parser.add_argument("--runtime", type=Path, default=DEFAULT_RUNTIME)
    parser.add_argument("--port", type=int, default=4219)
    parser.add_argument("--managed", action="store_true")
    args = parser.parse_args()
    try:
        settings = load_config(args.config)
        bearer = gateway_key(settings)
    except (OSError, ValueError) as error:
        parser.error(str(error))
    gateway, database = create_server(
        settings,
        args.runtime.expanduser().resolve(),
        args.port,
        token=bearer,
        config_path=args.config.resolve() if args.managed else None,
    )
    if args.managed:

        def parent_closed():
            sys.stdin.buffer.read()
            gateway.shutdown()

        threading.Thread(target=parent_closed, daemon=True).start()
    print(
        json.dumps(
            {
                "url": f"http://127.0.0.1:{gateway.server_port}/v1",
                "models": list(settings["models"]),
            },
        ),
        flush=True,
    )
    try:
        gateway.serve_forever()
    finally:
        gateway.server_close()
        database.close()
