import io
import socket
import threading
from pathlib import Path

from gateway import Store
from peer import Peer, RpcError
from profiles import project, settings_normalize
from worker import VERSION, panel


class Runtime:
    def __init__(self):
        self.lock = threading.Lock()
        self.state_dir = None
        self.endpoint = None
        self.store = None
        self.closed = False

    def initialize(self, params, cancelled, _peer):
        with self.lock:
            if self.closed or cancelled.is_set() or self.endpoint is not None:
                raise RpcError(-32602, "Aero cannot initialize")
            if params["host_api"]["major"] != 3:
                raise RpcError(-32602, "unsupported host API")
            self.state_dir = Path(params["state_dir"])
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
                    "contributions": [
                        {"type": "catalog"},
                        {"type": "hook", "phase": "project_catalog"},
                        {"type": "settings_section", "section": "aero_profiles"},
                        {"type": "panel", "id": "settings", "entry": "aero-settings.js", "revision": VERSION},
                    ],
                },
                "data_port": port,
            }

    def activate(self, _params, cancelled, _peer):
        with self.lock:
            if self.closed or cancelled.is_set() or self.endpoint is None or self.store is not None:
                raise RpcError(-32602, "Aero cannot activate")
            self.store = Store(self.state_dir)

    def close(self):
        with self.lock:
            self.closed = True
            if self.endpoint is not None:
                self.endpoint.close()
            if self.store is not None:
                self.store.close()


def read_panel(params, _cancelled, _peer):
    if params["entry"] != "aero-settings.js":
        raise RpcError(404, "Aero panel unavailable")
    return panel()


def main():
    runtime = Runtime()
    peer = Peer({
        "module.initialize": runtime.initialize,
        "aero.activate": runtime.activate,
        "module.catalog.project": project,
        "module.panel.read": read_panel,
        "module.settings.normalize": settings_normalize,
    })
    try:
        peer.run(io.BufferedReader(io.FileIO(0, "rb", closefd=False)), io.FileIO(1, "wb", closefd=False))
    finally:
        runtime.close()


if __name__ == "__main__":
    main()
