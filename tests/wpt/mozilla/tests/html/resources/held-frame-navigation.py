from time import monotonic, sleep


def main(request, response):
    key = request.GET.first(b"key")
    signal = request.GET.first(b"signal")
    stash = request.server.stash
    headers = [(b"Cache-Control", b"no-store"), (b"Content-Type", b"text/html")]
    if b"release" in request.GET:
        stash.put(key, True)
        return 204, headers, b""
    if b"started" not in request.GET:
        stash.put(signal, True)
        wait = key
    else:
        wait = signal
    deadline = monotonic() + 8
    while monotonic() < deadline:
        if stash.take(wait):
            if b"started" in request.GET:
                return 204, headers, b""
            return headers, b"<!doctype html><script>parent.obsoleteFrameLoaded = true;</script>"
        sleep(0.01)
    return 500, headers, b"unreleased test response"
