"""Local EMP management client. Uses an existing admin session or an application token."""

import argparse
import json
import os
import re
import sys
import time
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPException
from pathlib import Path


MANAGEMENT_BASE = "/api/management/v1"
GRANTS_PATH = "/api/management/grants"
PUBLIC_GET = {"/healthz", "/api/instance"}
APPLICATION_TOKEN_PATTERN = re.compile(r"emp_mgmt_[A-Za-z0-9_-]{43}")


def redact_application_tokens(text):
    return APPLICATION_TOKEN_PATTERN.sub("[redacted]", text)


class CommandParser(argparse.ArgumentParser):
    def error(self, message):
        super().error(redact_application_tokens(message))


def session_path(config=None):
    config = config or os.getenv("EASY_MULTI_PROVIDER_CONFIG")
    if config:
        root = Path(config).expanduser().parent
    elif sys.platform == "win32":
        data = (
            os.getenv("LOCALAPPDATA")
            or os.getenv("APPDATA")
            or Path.home() / "AppData/Local"
        )
        root = Path(data) / "EasyMultiProvider"
    elif sys.platform == "darwin":
        root = Path.home() / "Library/Application Support/EasyMultiProvider"
    else:
        data = os.getenv("XDG_CONFIG_HOME") or Path.home() / ".config"
        root = Path(data).expanduser() / "easy-multi-provider"
    return root / "state/web-session.json"


class ApiError(Exception):
    def __init__(self, status, payload):
        self.status = status
        self.payload = payload
        error = payload.get("error") if isinstance(payload, dict) else None
        code = error.get("code") if isinstance(error, dict) else None
        self.code = (
            code if isinstance(code, str) and re.fullmatch(r"[\w.-]+", code) else None
        )
        super().__init__(f"HTTP {status}" + (f" {self.code}" if self.code else ""))


class Client:
    def __init__(self, config=None, port=4200, timeout=60, *, token=None):
        if not 1 <= port <= 65535 or timeout <= 0:
            raise ValueError("Invalid port or timeout")
        if token is not None and (
            not isinstance(token, str) or not re.fullmatch(r"[!-~]+", token)
        ):
            raise ValueError("Invalid EMP application token")
        self.port = port
        self.timeout = timeout
        self.session = session_path(config) if token is None else None
        self._application_token = token

    def _authentication(self, method, route):
        if method == "GET" and route in PUBLIC_GET:
            return {}
        service_path = f"{MANAGEMENT_BASE}/external-services"
        app_read = method == "GET" and route in (
            f"{MANAGEMENT_BASE}/services",
            f"{MANAGEMENT_BASE}/models",
        )
        app_write = (method == "POST" and route == service_path) or (
            method == "PATCH" and re.fullmatch(rf"{service_path}/[^/]+", route) is not None
        )
        if self._application_token is not None:
            if not (app_read or app_write):
                raise ValueError(
                    "EMP application tokens can only call management v1 routes"
                )
            return {"Authorization": "Bearer " + self._application_token}
        if app_write:
            raise ValueError("Management v1 writes require an EMP application token")
        if not app_read and (
            route == MANAGEMENT_BASE or route.startswith(MANAGEMENT_BASE + "/")
        ):
            raise ValueError("Unsupported EMP management v1 operation")
        if (
            not route.startswith("/api/")
            or route == "/api/session"
            or route.startswith("/api/recovery")
        ):
            raise ValueError(
                "Expected /api/... or GET /healthz; bootstrap and recovery are separate"
            )
        try:
            saved = json.loads(self.session.read_bytes())
            token = saved["token"]
            expired = saved["expires_at"] <= time.time()
        except (OSError, ValueError, KeyError, TypeError) as exc:
            raise ValueError(
                "Cannot read EMP management session; check the configuration location"
            ) from exc
        if expired:
            raise ValueError("EMP management session expired")
        if not isinstance(token, str) or not re.fullmatch(r"[!-~]+", token):
            raise ValueError("Invalid EMP management session")
        return {"X-EMP-Session": token}

    @contextmanager
    def open(self, method, path, body=None, *, accept="application/json"):
        route = path.partition("?")[0]
        headers = {"Origin": f"http://127.0.0.1:{self.port}", "Accept": accept}
        headers.update(self._authentication(method, route))
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body, allow_nan=False).encode()
        connection = HTTPConnection("127.0.0.1", self.port, timeout=self.timeout)
        try:
            connection.request(method, path, body=data, headers=headers)
            with connection.getresponse() as response:
                if not 200 <= response.status < 300:
                    try:
                        error = json.load(response)
                    except ValueError:
                        error = None
                    raise ApiError(response.status, error)
                yield response
        finally:
            connection.close()

    def request(self, method, path, body=None):
        with self.open(method, path, body) as response:
            if response.status == 204:
                return response.status, None
            if response.headers.get_content_type() != "application/json":
                raise ValueError(
                    f"HTTP {response.status}: use Client.open for non-JSON; do not replay a write"
                )
            return response.status, json.load(response)


def routes(contract, term, detail):
    for path, item in contract["paths"].items():
        for method, op in item.items():
            if not isinstance(op, dict) or "operationId" not in op:
                continue
            title = (
                f"{method.upper()} {path}  {op['operationId']}  {op.get('summary', '')}"
            )
            if term.casefold() in title.casefold():
                print(title)
                if detail:
                    print(json.dumps(op, ensure_ascii=False, indent=2))


def select(payload, pointer):
    if not pointer.startswith("/"):
        raise ValueError("Use a JSON Pointer such as /emp_version")
    for key in pointer[1:].split("/"):
        key = key.replace("~1", "/").replace("~0", "~")
        if isinstance(payload, list) and key.isdecimal():
            payload = payload[int(key)]
        elif isinstance(payload, dict):
            payload = payload[key]
        else:
            raise KeyError(key)
    return payload


def read_application_token(path):
    try:
        with Path(path).expanduser().open("rb") as token_file:
            value = token_file.read(4097)
        if len(value) > 4096:
            raise ValueError("Invalid EMP application token file")
        return value.decode("ascii").strip()
    except (OSError, UnicodeError):
        raise ValueError("Cannot read EMP application token file") from None


def main():
    parser = CommandParser(description=__doc__, allow_abbrev=False)
    parser.add_argument(
        "--config", help="EMP config path (locates the session; does not set the port)"
    )
    parser.add_argument(
        "--port", type=int, default=4200, help="Known EMP loopback port (default 4200)"
    )
    parser.add_argument(
        "--timeout", type=float, default=60, help="Socket timeout in seconds"
    )
    parser.add_argument(
        "--token-file", help="Read an EMP application token from a file, not argv"
    )
    commands = parser.add_subparsers(dest="command", required=True)
    lookup = commands.add_parser(
        "routes", help="Search local OpenAPI paths without contacting EMP"
    )
    lookup.add_argument("term", nargs="?", default="")
    lookup.add_argument("--detail", action="store_true")
    reference = commands.add_parser("spec", help="Read a local OpenAPI reference")
    reference.add_argument("pointer", help="For example #/components/schemas/Provider")
    for method in ("GET", "POST", "PATCH", "DELETE"):
        operation = commands.add_parser(
            method, help="JSON only; POST and PATCH read an object from stdin"
        )
        operation.add_argument("path")
        operation.add_argument(
            "--pick",
            action="append",
            help="Print only this JSON Pointer; repeat as needed",
        )
        if method == "DELETE":
            operation.add_argument(
                "--stdin", action="store_true", help="Read a JSON body"
            )
    args = parser.parse_args()
    if args.command in ("routes", "spec"):
        path = Path(__file__).resolve().parents[1] / "references/openapi.json"
        contract = json.loads(path.read_bytes())
        if args.command == "routes":
            routes(contract, args.term, args.detail)
        else:
            try:
                value = select(contract, args.pointer.removeprefix("#"))
            except (KeyError, IndexError, ValueError):
                parser.error("Unknown OpenAPI pointer")
            print(json.dumps(value, ensure_ascii=False, indent=2))
        return
    issuing_grant = (args.command, args.path.partition("?")[0]) == ("POST", GRANTS_PATH)
    if issuing_grant and any(
        not re.fullmatch(r"/grant(?:/(?:id|name|scopes(?:/[0-9]+)?))?", pointer)
        for pointer in args.pick or ()
    ):
        parser.error("Grant issuance only prints /grant metadata, never its token")
    body = None
    if args.command in ("POST", "PATCH") or getattr(args, "stdin", False):
        body = json.load(sys.stdin.buffer)
        if not isinstance(body, dict):
            parser.error("Expected a JSON object on stdin")
    token = read_application_token(args.token_file) if args.token_file is not None else None
    client = Client(args.config, args.port, args.timeout, token=token)
    status, result = client.request(args.command, args.path, body)
    if issuing_grant and isinstance(result, dict):
        grant = result.get("grant")
        result = {"grant": {}}
        if isinstance(grant, dict):
            result["grant"] = {
                name: grant[name] for name in ("id", "name", "scopes") if name in grant
            }
    summary = {"http": status}
    if args.pick:
        try:
            summary["values"] = {key: select(result, key) for key in args.pick}
        except (KeyError, IndexError, ValueError):
            sys.exit(
                f"HTTP {status}: invalid response pointer; request succeeded, do not repeat a write"
            )
    elif isinstance(result, dict):
        summary["fields"] = list(result)
    elif isinstance(result, list):
        summary["count"] = len(result)
    print(redact_application_tokens(json.dumps(summary, ensure_ascii=False)))


if __name__ == "__main__":
    try:
        main()
    except (ApiError, ValueError) as error:
        sys.exit(redact_application_tokens(str(error)))
    except (OSError, HTTPException) as error:
        sys.exit(
            f"{type(error).__name__}: check EMP and verify state before repeating a write"
        )
