import io
import socket
import threading
from pathlib import Path

from gateway import StoreUnavailable, configure_worker_diagnostics, create_server
from peer import FrameError, Peer, RpcError
from profiles import project, settings_normalize
from settings import ROOT

VERSION = "0.10.23-beta"
PANEL_ENTRY = "panel.js"


class Runtime:
    def __init__(self):
        self.lock = threading.Lock()
        self.state_dir = None
        self.endpoint = None
        self.server = None
        self.closed = False

    def initialize(self, params, cancelled, _peer):
        with self.lock:
            if self.closed or cancelled.is_set() or self.endpoint is not None:
                raise RpcError(-32602, "Aero cannot initialize")
            if params["host_api"]["major"] != 3:
                raise RpcError(-32602, "unsupported host API")
            self.state_dir = Path(params["state_dir"])
            self.token = params["module_bearer"]
            self.callback = (
                f'http://127.0.0.1:{params["callback_port"]}/v1',
                params["core_bearer"],
            )
            with socket.socket() as endpoint:
                endpoint.bind(("127.0.0.1", 0))
                endpoint.listen()
                port = endpoint.getsockname()[1]
                self.endpoint = endpoint.dup()
            return {
                "manifest": {
                    "id": "aero",
                    "module_version": VERSION,
                    "host_api": {"major": 3, "min_minor": 0},
                    "capabilities": {
                        "lifecycle": 1,
                        "diagnostics": 1,
                        "state_check": 1,
                        "aero_catalog": 1,
                        "aero_history": 1,
                    },
                    "contributions": [
                        {
                            "type": "inference_backend",
                            "id": "aero",
                            "responses": "/v1/responses",
                            "compact": "/v1/responses/compact",
                        },
                        {"type": "claude_cli_callbacks"},
                        {"type": "catalog"},
                        {"type": "hook", "phase": "project_catalog"},
                        {"type": "settings_section", "section": "aero_profiles"},
                        {
                            "type": "panel",
                            "id": "settings",
                            "entry": PANEL_ENTRY,
                            "revision": "1",
                            "format": "esm",
                            "uses": {"settings": True, "catalog_edit": True, "toolbar": "model-routes"},
                            "requests": [
                                {"kind": "settings.read"},
                                {"kind": "settings.write"},
                                {"kind": "notification.show"},
                            ],
                        },
                    ],
                },
                "data_port": port,
            }

    def activate(self, state_dir, cancelled, _peer):
        with self.lock:
            if self.closed or cancelled.is_set() or self.endpoint is None or self.server is not None:
                raise RpcError(-32602, "Aero cannot activate")
            directory = self.state_dir if state_dir is None else Path(state_dir)
            try:
                self.server, self.store = create_server(
                    None, directory, token=self.token, endpoint=self.endpoint, callback=self.callback,
                    deferred=True,
                )
            except StoreUnavailable as error:
                raise RpcError(-32010 if error.corrupt else -32011, "Aero state unavailable") from error
            self.endpoint = None
            self.thread = threading.Thread(target=self.server.serve_forever)
            self.thread.start()

    def drain(self, timeout_ms, _cancelled, _peer):
        server = self.server
        if server is None:
            return True
        with server.lifecycle:
            return server.lifecycle.wait_for(lambda: not server.active_requests, timeout_ms / 1000)

    def close(self):
        with self.lock:
            self.closed = True
            if self.endpoint is not None:
                self.endpoint.close()
            if self.server is not None:
                self.server.drain()
                self.thread.join()
                self.store.close()


def read_panel(params, _cancelled, _peer):
    if params["entry"] != PANEL_ENTRY:
        raise RpcError(404, "Aero panel unavailable")
    return (ROOT / "web-api3" / PANEL_ENTRY).read_text(encoding="utf-8")


def main():
    configure_worker_diagnostics()
    runtime = Runtime()
    peer = Peer({
        "module.initialize": runtime.initialize,
        "aero.activate": runtime.activate,
        "aero.drain": runtime.drain,
        "module.catalog.project": project,
        "module.panel.read": read_panel,
        "module.settings.normalize": settings_normalize,
    })
    try:
        peer.run(io.BufferedReader(io.FileIO(0, "rb", closefd=False)), io.FileIO(1, "wb", closefd=False))
    except FrameError as error:
        raise SystemExit(str(error)) from None
    finally:
        runtime.close()


if __name__ == "__main__":
    main()
