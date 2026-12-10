import queue
import subprocess
import sys
import threading

from peer import Peer, encode, read_frame


def wait(value, cancelled, peer):
    assert peer.call("test.event", value, None) == value
    cancelled.wait()
    peer.call("test.event", "cancelled:" + value, None)


def roundtrip(value, _cancelled, peer):
    return peer.call("test.event", value, None)


def send(worker, **message):
    worker.stdin.write(encode(**message))
    worker.stdin.flush()


def read_replies(stream, replies):
    while (message := read_frame(stream)) is not None:
        replies.put(message)


def run(check):
    with subprocess.Popen(
        [sys.executable, "-B", __file__, "--worker"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as worker:
        replies = queue.Queue()
        reader = threading.Thread(target=read_replies, args=(worker.stdout, replies))
        reader.start()
        try:
            check(worker, lambda: replies.get(timeout=15))
        finally:
            if worker.poll() is None:
                worker.kill()
            reader.join()


def event(reply, value):
    message = reply()
    assert message["method"] == "test.event" and message["params"] == value, message
    return message["id"]


def rejects_reply_without_result_or_error(worker, reply):
    send(worker, id="h:1", method="test.roundtrip", params="held")
    send(worker, id=event(reply, "held"))
    assert worker.wait(timeout=15) != 0
    assert b"invalid reply" in worker.stderr.read()


def correlates_concurrent_requests_and_cancels_the_running_handler(worker, reply):
    send(worker, id="h:1", method="test.roundtrip", params="held")
    held = event(reply, "held")
    send(worker, id="h:2", method="test.roundtrip", params="并发")
    send(worker, id=event(reply, "并发"), result="并发")
    assert reply() == {"jsonrpc": "2.0", "id": "h:2", "result": "并发"}
    send(worker, id=held, result="held")
    assert reply() == {"jsonrpc": "2.0", "id": "h:1", "result": "held"}
    for identifier, value in [("h:3", "first"), ("h:4", "second")]:
        send(worker, id=identifier, method="test.wait", params=value)
        send(worker, id=event(reply, value), result=value)
    for identifier, value in [("h:4", "second"), ("h:3", "first")]:
        send(worker, method="$/cancelRequest", params={"id": identifier})
        send(worker, id=event(reply, "cancelled:" + value), result=None)
        assert reply() == {"jsonrpc": "2.0", "id": identifier, "result": None}
    worker.stdin.close()
    assert worker.wait(timeout=15) == 0, worker.stderr.read()


if sys.argv[1:] == ["--worker"]:
    Peer({"test.wait": wait, "test.roundtrip": roundtrip}).run(
        sys.stdin.buffer, sys.stdout.buffer
    )
else:
    run(rejects_reply_without_result_or_error)
    run(correlates_concurrent_requests_and_cancels_the_running_handler)
