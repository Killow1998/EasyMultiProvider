import sys

from peer import Peer


def wait(value, cancelled, peer):
    assert peer.call("test.event", value, None) == value
    cancelled.wait()
    peer.call("test.event", "cancelled:" + value, None)


def roundtrip(value, _cancelled, peer):
    return peer.call("test.event", value, None)


Peer({"test.wait": wait, "test.roundtrip": roundtrip}).run(
    sys.stdin.buffer, sys.stdout.buffer
)
