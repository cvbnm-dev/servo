def main(request, response):
    key = request.GET.first(b"key").decode("ascii")
    part = request.GET.first(b"part", b"document")
    headers = [(b"Cache-Control", b"no-store")]
    stash = request.server.stash

    if part == b"script":
        with stash.lock:
            count = stash.take(key) or 0
            stash.put(key, count + 1)
        return headers + [(b"Content-Type", b"application/javascript")], b'events.push("deferred");'

    if part == b"count":
        return headers + [(b"Content-Type", b"text/plain")], str(stash.take(key) or 0)

    document = f"""<!doctype html>
    <script>
    const events = ["inline"];
    addEventListener("DOMContentLoaded", () => events.push("DOMContentLoaded"));
    addEventListener("load", () => {{
      events.push("load");
      parent.postMessage(events, location.origin);
    }});
    </script>
    <script defer src="?part=script&amp;key={key}"></script>
    """
    return headers + [(b"Content-Type", b"text/html")], document
