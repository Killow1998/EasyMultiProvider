from __future__ import annotations

import base64
import datetime
import hashlib
import json
import os
from pathlib import Path
from dataclasses import dataclass
from typing import Any

from .common import confined_path, fail, sha256_file
from .constants import (
    CALL_ID, CALL_ITEM_ID, OPAQUE, OPAQUE_ID, OUTPUT_ITEM_ID, SUMMARY,
    TOOL_ARGUMENTS, TOOL_NAME, TOOL_OUTPUT,
)


def find_rollout(codex_home: Path, thread_id: str) -> Path:
    sessions = codex_home / "sessions"
    matches: list[Path] = []
    for path in sessions.rglob("*.jsonl"):
        try:
            with path.open("rb") as stream:
                for raw in stream:
                    try:
                        record = json.loads(raw)
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        continue
                    if record.get("type") == "session_meta":
                        payload = record.get("payload")
                        if isinstance(payload, dict) and payload.get("id") == thread_id:
                            matches.append(path)
                        break
        except OSError:
            continue
    if len(matches) != 1:
        fail(f"expected one rollout for a generated thread id; found {len(matches)}")
    try:
        matches[0].resolve(strict=True).relative_to(codex_home.resolve(strict=True))
    except (OSError, ValueError):
        fail("generated rollout escaped the disposable Codex home")
    return matches[0]


@dataclass(frozen=True)
class FileSnapshot:
    path: Path
    size: int
    sha256: str

    @classmethod
    def capture(cls, path: Path) -> "FileSnapshot":
        return cls(path=path, size=path.stat().st_size, sha256=sha256_file(path))


def append_items(path: Path, items: list[dict[str, Any]], *, kind: str = "response_item") -> None:
    before = FileSnapshot.capture(path)
    largest = -1
    with path.open("rb") as source:
        for line in source:
            try:
                record = json.loads(line)
            except (UnicodeDecodeError, json.JSONDecodeError):
                continue
            ordinal = record.get("ordinal")
            if isinstance(ordinal, int):
                largest = max(largest, ordinal)
    with path.open("ab", buffering=0) as stream:
        for item in items:
            largest += 1
            record = {
                "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z"),
                "ordinal": largest,
                "type": kind,
                "payload": item,
            }
            stream.write(json.dumps(record, separators=(",", ":")).encode("utf-8") + b"\n")
        os.fsync(stream.fileno())
    if not file_prefix_matches(path, before.size, before.sha256):
        fail("fixture append did not preserve its original byte prefix")
    directory_fd = os.open(path.parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    try:
        os.fsync(directory_fd)
    finally:
        os.close(directory_fd)


def append_large_historical_events(
    path: Path,
    minimum_total_bytes: int = 128 * 1024 * 1024 + 1,
) -> dict[str, Any]:
    """Append ignored historical event rows incrementally until the rollout exceeds 128 MiB."""
    start_size = path.stat().st_size
    largest = -1
    with path.open("rb") as source:
        for line in source:
            try:
                record = json.loads(line)
            except (UnicodeDecodeError, json.JSONDecodeError):
                continue
            ordinal = record.get("ordinal")
            if isinstance(ordinal, int):
                largest = max(largest, ordinal)

    padding = "H" * (512 * 1024)
    records = 0
    added = 0
    digest = hashlib.sha256()
    with path.open("ab", buffering=0) as stream:
        while start_size + added <= minimum_total_bytes:
            largest += 1
            record = {
                "timestamp": "2026-01-01T00:00:00Z",
                "ordinal": largest,
                "type": "event_msg",
                "payload": {"type": "token_count", "fixture_padding": padding},
            }
            encoded = json.dumps(record, separators=(",", ":")).encode("utf-8") + b"\n"
            stream.write(encoded)
            digest.update(encoded)
            added += len(encoded)
            records += 1
        os.fsync(stream.fileno())

    if path.stat().st_size <= 128 * 1024 * 1024:
        fail("large historical rollout fixture did not exceed 128 MiB")
    directory_fd = os.open(path.parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
    try:
        os.fsync(directory_fd)
    finally:
        os.close(directory_fd)
    return {
        "minimum_total_bytes": minimum_total_bytes,
        "rollout_bytes": path.stat().st_size,
        "added_bytes": added,
        "record_count": records,
        "appended_sha256": digest.hexdigest(),
        "storage": "disk-backed incrementally appended JSONL",
        "context_padding_type": "event_msg/token_count",
    }


def file_prefix_matches(path: Path, prefix_size: int, expected_sha256: str) -> bool:
    digest = hashlib.sha256()
    remaining = prefix_size
    with path.open("rb") as source:
        while remaining:
            chunk = source.read(min(1024 * 1024, remaining))
            if not chunk:
                return False
            digest.update(chunk)
            remaining -= len(chunk)
    return digest.hexdigest() == expected_sha256


def parent_fixture_items() -> list[dict[str, Any]]:
    encoded = base64.urlsafe_b64encode(SUMMARY.encode("utf-8")).decode("ascii").rstrip("=")
    return [
        {
            "type": "compaction",
            "id": "compaction_emp_acceptance_001",
            "encrypted_content": "emp1:" + encoded,
        },
        {
            "type": "reasoning",
            "id": OPAQUE_ID,
            "summary": [],
            "encrypted_content": OPAQUE,
        },
        {
            "type": "function_call",
            "id": CALL_ITEM_ID,
            "call_id": CALL_ID,
            "name": TOOL_NAME,
            "arguments": TOOL_ARGUMENTS,
        },
        {
            "type": "function_call_output",
            "id": OUTPUT_ITEM_ID,
            "call_id": CALL_ID,
            "name": TOOL_NAME,
            "output": TOOL_OUTPUT,
        },
    ]


def inspect_reports(
    codex_home: Path,
    state_dir: Path,
    original_files: dict[str, FileSnapshot],
) -> dict[str, Any]:
    codex_home = codex_home.resolve(strict=True)
    repair_roots = [
        codex_home / ".emp-history-repair",
        state_dir / "history-repair",
    ]
    for root in repair_roots:
        if not root.exists():
            continue
        if root.is_symlink() or not root.is_dir() or not root.resolve().is_relative_to(codex_home):
            fail("invalid history repair directory")
        if any(root.iterdir()):
            fail("successful restoration left history repair files behind")
    checked = []
    for thread_id, original in original_files.items():
        path = confined_path(codex_home, str(original.path.relative_to(codex_home)), "target")
        if not file_prefix_matches(path, original.size, original.sha256):
            fail("history repair did not preserve the exact original JSONL byte prefix")
        checked.append(thread_id)
    return {
        "transaction_artifacts_retired": True,
        "target_prefix_threads_verified": sorted(checked),
    }
