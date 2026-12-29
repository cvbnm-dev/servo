from time import monotonic, sleep
from uuid import UUID


def main(request, response):
    key = str(UUID(request.GET.first(b"key").decode("ascii")))
    stash = request.server.stash
    headers = [(b"Cache-Control", b"no-store"), (b"Content-Type", b"text/html")]
    if b"release" in request.GET:
        stash.put(key, True)
        return headers, b"released"

    deadline = monotonic() + 10
    while monotonic() < deadline:
        if stash.take(key):
            return headers, b"<!doctype html><body>released"
        sleep(0.01)
    return 500, headers, b"the test did not release this response"
