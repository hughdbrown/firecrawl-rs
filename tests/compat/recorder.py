"""Recording stub server for capturing official-client wire traffic (PROMPT.md §2.0, M0a).

Usage: python3 -I recorder.py <output.jsonl> <port-file>

Binds 127.0.0.1 on an ephemeral port (written to <port-file>), records every request as one
JSON line (method, path, query, selected headers, parsed JSON body), and answers with a minimal
contract-shaped stub so that SDK calls complete. The stub responses are NOT a reference for
ferrocrawl behavior; only the recorded *requests* are fixtures.
"""

import json
import re
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlsplit

JOB_ID = "019a0000-0000-7000-8000-000000000001"
DOC = {
    "markdown": "# stub",
    "metadata": {"sourceURL": "https://example.com", "url": "https://example.com/", "statusCode": 200},
}
KEEP_HEADERS = {"content-type", "user-agent", "idempotency-key", "x-origin", "x-integration"}


def status_body(base):
    return {
        "success": True,
        "status": "completed",
        "total": 1,
        "completed": 1,
        "creditsUsed": 0,
        "expiresAt": "2030-01-01T00:00:00.000Z",
        "next": None,
        "data": [DOC],
    }


def stub(method, path, base):
    p = re.sub(r"^/v[12]", "", path)
    if p == "/scrape" and method == "POST":
        return {"success": True, "data": DOC}
    if p in ("/crawl", "/batch/scrape") and method == "POST":
        kind = "crawl" if p == "/crawl" else "batch/scrape"
        return {"success": True, "id": JOB_ID, "url": f"{base}/v2/{kind}/{JOB_ID}", "invalidURLs": []}
    if re.fullmatch(r"/(crawl|batch/scrape)/[^/]+/errors", p):
        return {"errors": [], "robotsBlocked": []}
    if p == "/crawl/active":
        return {"success": True, "crawls": []}
    if p == "/crawl/params-preview":
        return {"success": True, "data": {"url": "https://example.com", "limit": 10}}
    if re.fullmatch(r"/(crawl|batch/scrape)/[^/]+", p):
        return {"success": True, "status": "cancelled"} if method == "DELETE" else status_body(base)
    if p == "/map":
        return {"success": True, "links": [{"url": "https://example.com/"}]}
    if p == "/search":
        return {"success": True, "data": {"web": [{"url": "https://example.com", "title": "t", "description": "d"}]}}
    if p in ("/extract", "/agent") and method == "POST":
        return {"success": True, "id": JOB_ID}
    if re.fullmatch(r"/(extract|agent)/[^/]+", p):
        return {"success": True, "status": "completed", "data": {"answer": "stub"}, "expiresAt": "2030-01-01T00:00:00.000Z"}
    if p.startswith("/team/"):
        return {"success": True, "data": {"remainingCredits": 0, "remainingTokens": 0, "planCredits": 0}}
    return {"success": True, "data": {}}


class Handler(BaseHTTPRequestHandler):
    out = None
    lock = threading.Lock()

    def log_message(self, *args):  # silence default stderr logging
        pass

    def _handle(self):
        split = urlsplit(self.path)
        length = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw) if raw else None
        except ValueError:
            body = {"_non_json_bytes": len(raw)}
        headers = {k.lower(): v for k, v in self.headers.items() if k.lower() in KEEP_HEADERS}
        headers["authorization"] = "present" if self.headers.get("authorization") else "absent"
        record = {
            "method": self.command,
            "path": split.path,
            "query": parse_qs(split.query),
            "headers": headers,
            "body": body,
        }
        with Handler.lock:
            Handler.out.write(json.dumps(record, sort_keys=True) + "\n")
            Handler.out.flush()
        base = f"http://{self.headers.get('host')}"
        payload = json.dumps(stub(self.command, split.path, base)).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = _handle


def main():
    out_path, port_file = sys.argv[1], sys.argv[2]
    Handler.out = open(out_path, "w", encoding="utf-8")
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    with open(port_file, "w", encoding="utf-8") as f:
        f.write(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    main()
