"""Local OAuth, webhook and admin isolation test. No provider accounts required."""

from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
import json
from urllib.parse import urlparse, parse_qs, urlencode
import os, secrets, socket, subprocess, tempfile, threading, time
from pathlib import Path
from urllib.request import Request, urlopen
from urllib.error import HTTPError

hooks = []
grants = []


class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def send(self, body, status=200, headers={}):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        for k, v in headers.items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(json.dumps(body).encode())

    def do_GET(self):
        path = urlparse(self.path).path

        if path == "/authorize":
            q = parse_qs(urlparse(self.path).query)
            return self.send(
                {},
                302,
                {
                    "Location": q["redirect_uri"][0]
                    + "?"
                    + urlencode({"code": "mock-code", "state": q["state"][0]})
                },
            )
        if "oauth-protected-resource" in path:
            return self.send(dict(resource=base + "/mcp", authorization_servers=[base]))
        if "oauth-authorization-server" in path:
            return self.send(
                dict(
                    issuer=base,
                    authorization_endpoint=base + "/authorize",
                    token_endpoint=base + "/token",
                    registration_endpoint=base + "/register",
                    response_types_supported=["code"],
                    code_challenge_methods_supported=["S256"],
                    token_endpoint_auth_methods_supported=["none"],
                )
            )
        self.send({}, 404)

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))

        if self.path == "/register":
            return self.send(
                dict(
                    client_id="example", redirect_uris=json.loads(raw)["redirect_uris"]
                ),
                201,
            )
        if self.path == "/token":
            grants.extend(parse_qs(raw.decode())["grant_type"])
            return self.send(
                dict(
                    access_token="mock-access",
                    token_type="Bearer",
                    refresh_token="mock-refresh",
                    expires_in=3600 if b"refresh_token" in raw else 1,
                )
            )
        if self.path == "/hook":
            hooks.append(json.loads(raw))
            return self.send({})
        if self.headers.get("Authorization") != "Bearer mock-access":
            return self.send(
                {},
                401,
                {
                    "WWW-Authenticate": 'Bearer resource_metadata="'
                    + base
                    + '/.well-known/oauth-protected-resource/mcp"'
                },
            )
        q = json.loads(raw)
        if "id" not in q:
            return self.send({}, 202)
        result = {
            "initialize": dict(
                protocolVersion="2025-11-25",
                capabilities={"tools": {}},
                serverInfo=dict(name="mock", version="1"),
            ),
            "tools/list": {
                "tools": [{"name": "ping", "inputSchema": {"type": "object"}}]
            },
        }.get(q["method"], {})
        self.send(dict(jsonrpc="2.0", id=q["id"], result=result))


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def api(method, params=None, key=None, origin=None):
    r = Request(
        admin + "/api/" + method,
        json.dumps(params or {}).encode(),
        {
            "Content-Type": "application/json",
            "Authorization": "Bearer " + (key or token),
            "Origin": origin or admin,
        },
    )
    with urlopen(r, timeout=8) as response:
        return json.load(response)


def wait_for(test, timeout=12):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        try:
            if test():
                return
        except OSError:
            pass
        time.sleep(0.25)
    raise AssertionError("timed out")


def inbound():
    import hashlib, base64

    gateway = f"http://127.0.0.1:{gateway_port}"
    redirect = base + "/return"
    payload = dict(
        client_name="Headless smoke",
        redirect_uris=[redirect],
        grant_types=["authorization_code", "refresh_token"],
        response_types=["code"],
        token_endpoint_auth_method="none",
    )
    with urlopen(
        Request(
            gateway + "/oauth/register",
            json.dumps(payload).encode(),
            {"Content-Type": "application/json"},
        ),
        timeout=8,
    ) as r:
        client = json.load(r)["client_id"]
    verifier = secrets.token_urlsafe(48)
    challenge = (
        base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest())
        .decode()
        .rstrip("=")
    )
    params = dict(
        response_type="code",
        client_id=client,
        redirect_uri=redirect,
        state="check",
        scope="mcp",
        code_challenge=challenge,
        code_challenge_method="S256",
    )
    with urlopen(gateway + "/oauth/authorize?" + urlencode(params), timeout=8) as r:
        page = r.read()
    (item,) = api("manage.approvals")["consents"]
    assert item["id"].encode() in page and b"Approvals" in page
    assert "consent_token" not in item
    answer = api("manage.consent", {"id": item["id"], "approve": True})
    assert not api("manage.approvals")["consents"]
    query = parse_qs(urlparse(answer["redirect"]).query)
    assert query["state"] == ["check"]
    form = dict(
        grant_type="authorization_code",
        code=query["code"][0],
        client_id=client,
        redirect_uri=redirect,
        code_verifier=verifier,
    )
    with urlopen(gateway + "/oauth/token", urlencode(form).encode(), timeout=8) as r:
        assert json.load(r)["access_token"]
    print("Incoming client consent and PKCE exchange passed")


with (
    ThreadingHTTPServer(("127.0.0.1", 0), H) as mock,
    tempfile.TemporaryDirectory() as tmp,
):
    base = f"http://127.0.0.1:{mock.server_port}"
    threading.Thread(target=mock.serve_forever, daemon=True).start()
    p = port()
    admin = f"http://127.0.0.1:{p}"
    root = Path(tmp)
    token = secrets.token_hex(32)
    (root / "token").write_text(token)
    env = dict(
        os.environ,
        MCPMUX_ADMIN_TOKEN_FILE=str(root / "token"),
        MCPMUX_ADMIN_PORT=str(p),
        MCPMUX_WEB_CALLBACK="1",
        MCPMUX_AUTH_WEBHOOK=base + "/hook",
    )
    gateway_port = port()
    proc = subprocess.Popen(
        [
            Path(os.getenv("BIN_DIR", "target/release")) / "mcpmuxd",
            "--data-dir",
            tmp,
            "--registry-url",
            base,
            "--port",
            str(gateway_port),
            "--key-provider",
            "file",
        ],
        env=env,
    )
    try:
        wait_for(lambda: api("servers.list") == [])
        inbound()
        space = api("spaces.list")[0]["id"]
        preview = api(
            "manage.import",
            dict(
                space_id=space,
                dry_run=True,
                document={"mcpServers": {"preview": {"command": "test"}}},
            ),
        )
        assert preview["dry_run"] and not api("servers.list")
        for args in [{"key": "incorrect"}, {"origin": "https://wrong.example"}]:
            try:
                api("ping", **args)
            except HTTPError as e:
                assert e.code == 401
            else:
                raise AssertionError("unauthorized access")
        api(
            "servers.create",
            dict(space_id=space, server_id="demo", url=base + "/mcp", enable=True),
        )
        wait_for(lambda: hooks, 35)
        assert hooks[0]["url"].startswith(admin + "/auth/demo?space=")
        assert token not in str(hooks)
        time.sleep(16)
        assert len(hooks) == 1
        link = api("servers.authenticate", {"server_id": "demo"})["authorization_url"]
        assert parse_qs(urlparse(link).query)["redirect_uri"] == [
            admin + "/oauth2redirect"
        ]
        with urlopen(link, timeout=10) as res:
            assert res.status == 200
        wait_for(lambda: any(r["status"] == "connected" for r in api("servers.list")))
        assert grants == ["authorization_code", "refresh_token"], grants
        api("servers.remove", dict(space_id=space, server_id="demo"))
        wait_for(lambda: api("servers.list") == [])
        print(
            "Admin isolation, webhook deduplication, OAuth callback, refresh and reconnect passed"
        )
    finally:
        proc.terminate()
        proc.wait(timeout=15)
        mock.shutdown()
