import json
import socket
import threading
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from harness.client import ControlClient
from harness.config import ALL_PERMISSIONS, ClientConfig, ServerConfig
from harness.control import make_server
from harness.runtime import init_runtime


def free_port() -> int:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def build_runtime(
    root: Path,
    *,
    permissions: list[str] | None = None,
    egress: dict | None = None,
    session_ttl_s: int | None = None,
) -> tuple[Path, int]:
    init_runtime(root)
    port = free_port()
    server_path = root / "server.json"
    config = json.loads(server_path.read_text())
    config["control"]["port"] = port
    operator = next(iter(config["operators"]))
    config["operators"][operator]["permissions"] = permissions or ALL_PERMISSIONS
    if egress:
        config["egress"].update(egress)
    if session_ttl_s is not None:
        config["session_ttl_s"] = session_ttl_s
    server_path.write_text(json.dumps(config, indent=2, sort_keys=True))
    client_path = root / "client.json"
    client_config = json.loads(client_path.read_text())
    client_config["control_url"] = f"https://127.0.0.1:{port}"
    client_path.write_text(json.dumps(client_config, indent=2, sort_keys=True))
    return root, port


@contextmanager
def running_server(root: Path):
    config = ServerConfig.load(root / "server.json")
    server = make_server(config)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield server
    finally:
        server.shutdown()
        server.app.close()
        server.server_close()
        thread.join(timeout=5)


def client_for(root: Path) -> ControlClient:
    return ControlClient(ClientConfig.load(root / "client.json"))


@contextmanager
def local_http(status: int = 200, body: bytes = b"<html>ok</html>", headers: dict | None = None):
    response_headers = {"Content-Type": "text/html; charset=utf-8", **(headers or {})}

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(status)
            for key, value in response_headers.items():
                self.send_header(key, value)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


@contextmanager
def stub_model_server():
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            payload = json.loads(self.rfile.read(length) or b"{}")
            messages = payload.get("messages", [])
            user = next((m.get("content", "") for m in reversed(messages) if m.get("role") == "user"), "")
            if "boom" in user:
                self.send_response(500)
                self.end_headers()
                return
            if "badjson" in user:
                content = "to nie jest json"
            else:
                probability = 0.95 if "high" in user else 0.05 if "low" in user else 0.5
                content = json.dumps({"probability": probability, "reason": "stub"})
            body = json.dumps({"choices": [{"message": {"content": content}}]}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args):
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}/v1"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
