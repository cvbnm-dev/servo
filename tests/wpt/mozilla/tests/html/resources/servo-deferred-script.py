from uuid import UUID


def main(request, response):
    key = str(UUID(request.GET.first(b"key").decode("ascii")))
    part = request.GET.first(b"part", b"document")
    headers = [(b"Cache-Control", b"no-store")]
    stash = request.server.stash

    if part in (b"script", b"stylesheet"):
        with stash.lock:
            count = stash.take(key) or 0
            stash.put(key, count + 1)
        if part == b"stylesheet":
            return headers + [(b"Content-Type", b"text/css")], b'body { color: rgb(12, 34, 56); }'
        return headers + [(b"Content-Type", b"application/javascript")], b'events.push("deferred");'

    if part == b"count":
        return headers + [(b"Content-Type", b"text/plain")], str(stash.take(key) or 0)

    if part == b"style-document":
        document = f"""<!doctype html>
        <script>
        addEventListener("load", () => {{
          parent.postMessage([getComputedStyle(document.body).color], location.origin);
        }});
        </script>
        <link rel="stylesheet" href="?part=stylesheet&amp;key={key}">
        <body>Owned stylesheet fixture</body>
        """
        return headers + [(b"Content-Type", b"text/html")], document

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
