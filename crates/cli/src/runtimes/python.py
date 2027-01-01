"""Serves handler(event) from a file over HTTP. The result can be text, bytes, anything that fits in
JSON, or what AWS Lambda uses: {"statusCode": 200, "headers": {...}, "body": "..."}."""
import base64, importlib.util, json, os, socket, sys, traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qsl, urlsplit

path = sys.argv[1]
sys.path.insert(0, os.path.dirname(path))
spec = importlib.util.spec_from_file_location("function", path)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
handler = module.handler


def answer(result):
    status, headers = 200, {}
    if isinstance(result, dict) and "statusCode" in result:
        status, headers = int(result["statusCode"]), dict(result.get("headers") or {})
        body = result.get("body") or ""
        if result.get("isBase64Encoded"):
            body = base64.b64decode(body)
    else:
        body = result
    kind = "text/plain; charset=utf-8"
    if body is None:
        body = b""
    elif isinstance(body, bytes):
        kind = "application/octet-stream"
    elif not isinstance(body, str):
        body, kind = json.dumps(body), "application/json"
    if isinstance(body, str):
        body = body.encode()
    if not any(key.lower() == "content-type" for key in headers):
        headers["Content-Type"] = kind
    return status, headers, body


try:
    from sitecustomize import reseed
except ImportError:
    reseed = lambda: None
name = socket.gethostname()


class Server(BaseHTTPRequestHandler):
    def handle_request(self):
        global name
        # Every VM has a name of its own, so this one just woke up as a copy.
        if name != socket.gethostname():
            name = socket.gethostname()
            reseed()
        url = urlsplit(self.path)
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        event = {
            "method": self.command,
            "path": url.path,
            "query": dict(parse_qsl(url.query, keep_blank_values=True)),
            "headers": {key.lower(): value for key, value in self.headers.items()},
            "body": body.decode("utf-8", "replace"),
        }
        try:
            # Sent while deploying, to see which memory an answer takes.
            rehearsal = "x-fire-rehearsal" in event["headers"]
            status, headers, data = answer(None if rehearsal else handler(event))
        except Exception:
            traceback.print_exc()
            status, headers, data = 500, {"Content-Type": "text/plain"}, b"the function failed\n"
        self.send_response(status)
        for key, value in headers.items():
            self.send_header(key, str(value))
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    do_GET = do_HEAD = do_POST = do_PUT = do_PATCH = do_DELETE = do_OPTIONS = handle_request

    def log_message(self, *_):
        pass


ThreadingHTTPServer(("", int(os.environ["PORT"])), Server).serve_forever()
