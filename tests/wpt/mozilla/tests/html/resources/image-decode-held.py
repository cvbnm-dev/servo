from pathlib import Path
from time import monotonic, sleep


def main(request, response):
    key = request.GET.first(b"key")
    signal = request.GET.first(b"signal")
    stash = request.server.stash
    headers = [(b"Cache-Control", b"no-store"), (b"Content-Type", b"image/png")]
    if b"release" in request.GET:
        stash.put(key, True)
        return 204, headers, b""
    started = b"started" in request.GET
    if not started:
        stash.put(signal, True)
    deadline = monotonic() + 14
    while monotonic() < deadline:
        if stash.take(signal if started else key):
            if started:
                return 204, headers, b""
            images = Path(__file__).resolve().parents[4] / "tests" / "images"
            return headers, (images / "green.png").read_bytes()
        sleep(0.01)
    return 500, headers, b"unreleased image test response"
