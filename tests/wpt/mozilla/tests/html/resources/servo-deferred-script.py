from time import monotonic, sleep
from uuid import UUID


def wait_for_stylesheet(stash, key):
    # A request for the stylesheet releases the script. The deadline only
    # lets the harness report a failure if the browser never sends that request.
    deadline = monotonic() + 5
    while monotonic() < deadline:
        with stash.lock:
            count = stash.take(key)
            if count:
                stash.put(key, count)
                return True
        sleep(0.01)
    return False


def main(request, response):
    key = str(UUID(request.GET.first(b"key").decode("ascii")))
    part = request.GET.first(b"part", b"document")
    headers = [(b"Cache-Control", b"no-store")]
    stash = request.server.stash
    variant = request.GET.first(b"variant", b"")

    if part in (b"script", b"stylesheet"):
        with stash.lock:
            count = stash.take(key) or 0
            stash.put(key, count + 1)
        if part == b"stylesheet":
            if variant == b"retry" and count == 0:
                return 503, headers + [(b"Content-Type", b"text/css")], b'body { color: red; }'
            if variant == b"decompress" and count == 0:
                return headers + [(b"Content-Type", b"text/css"), (b"Content-Encoding", b"gzip")], b'invalid gzip'
            if variant == b"referrer" and request.headers.get(b"Referer"):
                return headers + [(b"Content-Type", b"text/css")], b'body { color: red; }'
            if variant == b"redirect":
                location = f"?part=redirect-target&key={key}&request={count}".encode("ascii")
                return 302, headers + [(b"Location", location), (b"Content-Type", b"text/plain")], b'redirect'
            return headers + [(b"Content-Type", b"text/css")], b'body { color: rgb(12, 34, 56); }'
        return headers + [(b"Content-Type", b"application/javascript")], b'events.push("deferred");'

    if part == b"blocker":
        body = f"window.overlapped = {str(wait_for_stylesheet(stash, key)).lower()};"
        if variant == b"referrer":
            body += """
            const meta = document.createElement("meta");
            meta.name = "referrer";
            meta.content = "no-referrer";
            document.head.append(meta);
            """
        return headers + [(b"Content-Type", b"application/javascript")], body

    if part == b"count":
        return headers + [(b"Content-Type", b"text/plain")], str(stash.take(key) or 0)

    if part == b"redirect-target":
        css = (
            b'body { color: red; }'
            if request.GET.first(b"request") == b"0"
            else b'body { color: rgb(12, 34, 56); }'
        )
        return headers + [(b"Content-Type", b"text/css")], css

    variants = {
        b"retry-style": "retry",
        b"decompress-style": "decompress",
        b"referrer-style": "referrer",
        b"redirect-style": "redirect",
    }
    if part in (b"style-document", b"blocking-style", b"relation-style") or part in variants:
        suffix = f"&amp;variant={variants[part]}" if part in variants else ""
        relations = "help&#9;StYlEsHeEt" if part == b"relation-style" else "stylesheet"
        near_matches = (
            f'<link rel="not-stylesheet" href="?part=stylesheet&amp;key={key}&amp;near=1">'
            f'<link rel="help&nbsp;stylesheet" href="?part=stylesheet&amp;key={key}&amp;near=2">'
            if part == b"relation-style" else ""
        )
        blocker = (
            f'<script src="?part=blocker&amp;key={key}{suffix}"></script>'
            if part != b"style-document"
            else ""
        )
        document = f"""<!doctype html>
        {blocker}
        <script>
        addEventListener("load", () => {{
          const style = [getComputedStyle(document.body).color];
          if (typeof window.overlapped === "boolean") style.push(window.overlapped);
          parent.postMessage(style, location.origin);
        }});
        </script>
        {near_matches}
        <link rel="{relations}" href="?part=stylesheet&amp;key={key}{suffix}">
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
