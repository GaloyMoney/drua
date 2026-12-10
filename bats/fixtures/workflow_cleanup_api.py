"""Minimal Kubernetes API for workflow-cleanup.bats. Run in the test's temp dir."""

import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit


sandbox = "sb-" + sys.argv[1]
claim = "workspace-" + sandbox
claims_path = "/api/v1/namespaces/test/persistentvolumeclaims"
sandbox_path = "/apis/agents.x-k8s.io/v1alpha1/namespaces/test/sandboxes/" + sandbox


class Handler(BaseHTTPRequestHandler):
    def respond(self, code, body):
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def status(self, code):
        self.respond(code, {
            "apiVersion": "v1", "kind": "Status", "code": code,
            "status": "Failure" if code >= 400 else "Success",
            "reason": self.responses[code][0],
        })

    def do_DELETE(self):
        path = urlsplit(self.path).path
        if path == sandbox_path:
            if not Path("recovered").exists():
                return self.status(503)
            if Path("sandbox-deleted").exists():
                return self.status(404)
            Path("sandbox-deleted").touch()
        elif path == claims_path + "/" + claim and Path("sandbox-deleted").exists():
            Path("claim-deleted").touch()
        else:
            return self.status(404)
        self.status(200)

    def do_GET(self):
        url = urlsplit(self.path)
        if url.path != claims_path or parse_qs(url.query) != {"labelSelector": ["sandbox-name=" + sandbox]}:
            return self.status(404)
        # Fail once after removing the Sandbox. Its next DELETE returns 404.
        if not Path("list-attempted").exists():
            Path("list-attempted").touch()
            return self.status(503)
        self.respond(200, {
            "apiVersion": "v1", "kind": "PersistentVolumeClaimList",
            "items": [{"metadata": {"name": claim}}],
        })


with HTTPServer(("127.0.0.1", 0), Handler) as server:
    Path("port").write_text(str(server.server_port))
    server.serve_forever()
