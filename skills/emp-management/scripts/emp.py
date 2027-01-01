"""Use the local EMP CLI session or an explicit EMP Key on loopback."""

import argparse
import json
import re
import subprocess
import sys
import time
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPException
from pathlib import Path

KEYS_PATH = "/api/keys"
PUBLIC_GET = {"/healthz", "/api/instance"}
KEY_PATTERN = re.compile(r"emp_(?:key|mgmt)_[A-Za-z0-9_-]+")


def redact_keys(text):
    return KEY_PATTERN.sub("[redacted]", text)


class CommandParser(argparse.ArgumentParser):
    def error(self, message):
        super().error(redact_keys(message))


def local_session(binary, config, port, timeout):
    args = [binary, "session", "--json"]
    if config is not None:
        args.extend(["--config", str(Path(config).expanduser())])
    if port is not None:
        args.extend(["--port", str(port)])
    try:
        result = subprocess.run(
            args,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=timeout,
            check=True,
        )
    except (OSError, subprocess.SubprocessError):
        raise ValueError(
            "Cannot open the local EMP session; check --emp-bin, config and port"
        ) from None
    try:
        data = json.loads(result.stdout)
        match = re.fullmatch(r"http://127[.]0[.]0[.]1:([0-9]{1,5})", data["origin"])
        actual = int(match[1]) if match else 0
        session = data["session"]
        lifetime = data["expires_in"]
        if (
            not 1 <= actual <= 65535
            or (port is not None and actual != port)
            or not re.fullmatch(r"[!-~]+", session)
            or not lifetime > 0
        ):
            raise ValueError
    except (ValueError, KeyError, TypeError):
        raise ValueError("Invalid local EMP session reply") from None
    return actual, session, time.monotonic() + lifetime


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
    def __init__(
        self, config=None, port=None, timeout=60, *, token=None, emp_bin="EMP"
    ):
        if (port is not None and not 1 <= port <= 65535) or timeout <= 0:
            raise ValueError("Invalid port or timeout")
        if token is not None and (
            not isinstance(token, str) or not re.fullmatch(r"[!-~]+", token)
        ):
            raise ValueError("Invalid EMP Key")
        self.port = port
        self.timeout = timeout
        self._config = config
        self._emp_bin = emp_bin
        self._key = token
        self._session = None

    def _connection(self, method, route):
        if method == "GET" and route in PUBLIC_GET:
            return self.port or 4200, {}
        if (
            not route.startswith(("/api/", "/v1/"))
            or route == "/api/session"
            or route.startswith("/api/recovery")
        ):
            raise ValueError(
                "Expected /api/..., /v1/... or GET /healthz; bootstrap and recovery are separate"
            )
        if self._key is not None:
            return self.port or 4200, {"Authorization": "Bearer " + self._key}
        if self._session is None or self._session[2] <= time.monotonic():
            self._session = local_session(
                self._emp_bin, self._config, self.port, self.timeout
            )
        port, token, _ = self._session
        return port, {"X-EMP-Session": token}

    @contextmanager
    def open(self, method, path, body=None, *, accept="application/json"):
        port, headers = self._connection(method, path.partition("?")[0])
        headers["Accept"] = accept
        data = None
        if body is not None:
            headers["Content-Type"] = "application/json"
            data = json.dumps(body, allow_nan=False).encode()
        connection = HTTPConnection("127.0.0.1", port, timeout=self.timeout)
        try:
            connection.request(method, path, body=data, headers=headers)
            with connection.getresponse() as response:
                if response.status == 401:
                    self._session = None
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


def read_key(path):
    try:
        with Path(path).expanduser().open("rb") as token_file:
            value = token_file.read(4097)
        if len(value) > 4096:
            raise ValueError("Invalid EMP Key file")
        return value.decode("ascii").strip()
    except (OSError, UnicodeError):
        raise ValueError("Cannot read EMP Key file") from None


def main():
    parser = CommandParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--config", help="Config path for the local EMP CLI")
    parser.add_argument(
        "--emp-bin", default="EMP", help="Trusted EMP executable for local sessions"
    )
    parser.add_argument(
        "--port", type=int, help="Loopback port (CLI setting locally, otherwise 4200)"
    )
    parser.add_argument(
        "--timeout", type=float, default=60, help="Socket timeout in seconds"
    )
    parser.add_argument(
        "--key-file", "--token-file", help="Read an EMP Key from a private file"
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
    issuing_key = (args.command, args.path.partition("?")[0]) == ("POST", KEYS_PATH)
    if issuing_key and any(
        not re.fullmatch(r"/key(?:/(?:id|name|permission))?", pointer)
        for pointer in args.pick or ()
    ):
        parser.error("Key creation only prints /key metadata, never the secret")
    body = None
    if args.command in ("POST", "PATCH") or getattr(args, "stdin", False):
        body = json.load(sys.stdin.buffer)
        if not isinstance(body, dict):
            parser.error("Expected a JSON object on stdin")
    token = read_key(args.key_file) if args.key_file is not None else None
    client = Client(
        args.config, args.port, args.timeout, token=token, emp_bin=args.emp_bin
    )
    status, result = client.request(args.command, args.path, body)
    if issuing_key and isinstance(result, dict):
        key = result.get("key")
        result = {"key": {}}
        if isinstance(key, dict):
            result["key"] = {
                name: key[name] for name in ("id", "name", "permission") if name in key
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
    print(redact_keys(json.dumps(summary, ensure_ascii=False)))


if __name__ == "__main__":
    try:
        main()
    except (ApiError, ValueError) as error:
        sys.exit(redact_keys(str(error)))
    except (OSError, HTTPException) as error:
        sys.exit(
            f"{type(error).__name__}: check EMP and verify state before repeating a write"
        )
