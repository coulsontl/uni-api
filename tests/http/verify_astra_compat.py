"""Offline Astra effort and Images -> Responses contracts, using only loopback."""
import base64
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from verify_dispatch_timing import free_port

ASTRA = "gpt-6.3-astra"
GENERATE = "/v1/images/generations"
EDIT = "/v1/images/edits"
RESPONSES = "/v1/responses"
PNG = base64.b64encode(b"\x89PNG\r\n\x1a\n" + bytes(3300000)).decode()
USAGE = {"input_tokens": 4, "output_tokens": 5, "total_tokens": 9}


class Mock(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        body = json.loads(raw) if self.headers["Content-Type"].startswith("application/json") else {}
        self.server.hits.append((self.path, body))
        mime, status = "application/json", 200
        response = {"object": "response", "id": "resp_fixture", "created_at": 12345,
                    "status": "completed", "usage": USAGE, "output": []}
        if self.path.startswith("/fail/"):
            status, raw = 503, b'{"error":{"message":"service unavailable"}}'
        elif not self.path.endswith(RESPONSES):
            raw = b'{"data":[{"b64_json":"native"}]}'
        else:
            mode = self.server.mode
            if body.get("tool_choice") == {"type": "image_generation"}:
                item = {"type": "image_generation_call", "status": "completed", "id": "ig_1",
                        "result": PNG if mode != "invalid" else "ZmFrZQ==", "revised_prompt": "revised"}
                response["output"] = [item]
                if mode == "missing":
                    response["output"] = []
                elif mode == "incomplete":
                    response["status"] = "incomplete"
            else:
                response["output"] = [{"type": "message", "role": "assistant", "status": "completed",
                                       "content": [{"type": "output_text", "text": "ok"}]}]
            if body.get("stream"):
                mime = "text/event-stream"
                event = "response." + response["status"]
                if mode == "disconnect":
                    event, obj = "response.output_item.done", {"item": response["output"][0]}
                else:
                    obj = {"response": response}
                raw = (f"event: {event}\ndata: " + json.dumps({"type": event, **obj}) + "\n\n").encode()
            else:
                raw = json.dumps(response).encode()
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def form(images, fields):
    buf = bytearray()
    for name, value in list(fields.items()) + images:
        buf.extend(f'--fixture\r\nContent-Disposition: form-data; name="{name}"'.encode())
        if isinstance(value, bytes):
            buf.extend(b'; filename="input.jpg"\r\nContent-Type: image/jpeg')
        buf.extend(b'\r\n\r\n' + (value if isinstance(value, bytes) else value.encode()) + b'\r\n')
    return bytes(buf) + b'--fixture--\r\n'


def main(binary):
    upstream = ThreadingHTTPServer(("127.0.0.1", 0), Mock)
    upstream.hits, upstream.mode = [], "normal"
    threading.Thread(target=upstream.serve_forever, daemon=True).start()
    with tempfile.TemporaryDirectory() as directory:
        root, port = Path(directory), free_port()
        providers = []
        enabled = {"astra_minimal_to_low": True, "astra_images_via_responses": True}
        for name, prefs in [
            ("raw", {}), ("bridge", {**enabled, "upstream_stream_mode": "stream_only"}),
            ("codex", enabled), ("fail", enabled), ("blocked", {**enabled, "allow_tool_use": False}),
            ("denied", {"allow_persistent": False}),
        ]:
            providers.append({"provider": name, "engine": "codex" if name == "codex" else "gpt", "api": "fixture",
                              "base_url": f"http://127.0.0.1:{upstream.server_port}/{name}/v1/responses",
                              "model": [{ASTRA: "alias"}, "gpt-6.3-astra-custom"], "preferences": prefs})
        keys = {p["provider"]: [p["provider"]] for p in providers}
        keys.update(mixed=["raw", "bridge"], retry=["fail", "raw"])
        cfg = {"providers": providers, "api_keys": [
            {"api": "key-" + k, "model": [name + "/*" for name in names],
             "preferences": {"SCHEDULING_ALGORITHM": "fixed_priority", "AUTO_RETRY": len(names) > 1}}
            for k, names in keys.items()]}
        (root / "config.json").write_text(json.dumps(cfg))
        env = {k: v for k, v in os.environ.items() if k in ("PATH", "TMPDIR", "LANG", "DYLD_LIBRARY_PATH")}
        env.update(PORT=str(port), DISABLE_DATABASE="true", UNI_API_CONFIG_PATH=str(root/"config.json"),
                   RUST_RESPONSES_CONFIG_SNAPSHOT_PATH=str(root/"snapshot"), NO_PROXY="127.0.0.1,localhost",
                   UNI_API_SHARED_MEMORY_RESERVATION_PATH=str(root/"ledger"), RUST_REQUEST_SPOOL_DIRECTORY=str(root/"spool"),
                   RUST_REQUEST_SPOOL_DISK_RESERVE_BPS="0", RUST_REQUEST_SPOOL_INODE_RESERVE_BPS="0")

        def call(path, body, key="bridge"):
            upstream.hits.clear()
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=20)
            try:
                mime = "application/json"
                if isinstance(body, bytes):
                    mime = "multipart/form-data; boundary=fixture"
                elif body is not None:
                    body = json.dumps(body)
                conn.request("GET" if body is None else "POST", path, body,
                             {"Content-Type": mime, "Authorization": "Bearer key-" + key})
                res = conn.getresponse()
                raw = res.read()
                return res.status, json.loads(raw)
            finally:
                conn.close()

        with (root/"log").open("w+") as log:
            proc = subprocess.Popen([str(Path(binary).resolve())], cwd=root, env=env, stdout=log, stderr=log)
            try:
                for _ in range(150):
                    try:
                        if call("/readyz", None)[0] == 200:
                            break
                    except OSError:
                        time.sleep(.05)
                for key, model, level, expected in [
                    ("bridge", "alias", "minimal", "low"), ("raw", "alias", "minimal", "minimal"),
                    ("bridge", "alias", "persistent", "disabled"), ("bridge", "alias", "high", "high"),
                    ("bridge", "gpt-6.3-astra-custom", "persistent", "persistent"),
                    ("retry", "alias", "minimal", "minimal"),
                ]:
                    status, result = call(RESPONSES, {"model": model, "input": "ok", "max_output_tokens": 128,
                                                      "reasoning": {"effort": level, "summary": "auto"}}, key)
                    assert status == 200 and result["status"] == "completed", (status, key, str(result)[:180])
                    wire = upstream.hits[-1][1]
                    assert wire["reasoning"] == {"effort": expected, "summary": "auto"} and wire["max_output_tokens"] == 128
                    if key == "retry":
                        assert len(upstream.hits) == 2 and upstream.hits[0][1]["reasoning"]["effort"] == "low"
                status, _ = call(RESPONSES, {"model": "alias", "input": "ok", "reasoning_effort": "persistent"}, "denied")
                assert status == 404 and not upstream.hits
                sample = {"model": "alias", "prompt": "example", "n": 1}
                for key in ["bridge", "mixed", "codex"]:
                    status, result = call(GENERATE, {**sample, "quality": "high", "response_format": "b64_json"}, key)
                    assert status == 200 and result["data"][0]["b64_json"] == PNG, (status, str(result)[:160], upstream.hits)
                    assert result["created"] == 12345 and result["data"][0]["revised_prompt"] == "revised"
                    assert result["usage"]["total_tokens"] == 9
                    (path, wire), = upstream.hits
                    assert path == ("/codex" if key == "codex" else "/bridge") + RESPONSES and wire["model"] == ASTRA and wire["stream"] and not wire["store"]
                    assert wire["tools"] == [{"type":"image_generation", "quality":"high"}]
                    assert wire["input"] == [{"role":"user", "content":[{"type":"input_text","text":"example"}]}]
                images = [("image[]", b"\xff\xd8\xff" + bytes([i]) + b"\xff\xd9") for i in range(2)]
                fields = {"model":"alias", "prompt":"edit", "group":"local", "n":"1"}
                status, result = call(EDIT, form(images, fields))
                assert status == 200 and result["data"][0]["b64_json"] == PNG, (status, str(result)[:150])
                (_, wire), = upstream.hits
                assert "group" not in wire and "n" not in wire
                content = wire["input"][0]["content"]
                assert content[0]["text"] == "edit"
                assert [base64.b64decode(i["image_url"].split(",")[1]) for i in content[1:]] == [b for _, b in images]
                for key, path, body in [
                    ("blocked", GENERATE, sample), ("bridge", EDIT, form(images, {**fields,"mask":"x"})),
                    ("bridge", EDIT, form([("image", b"bad")], fields)), ("bridge", EDIT, form([], fields)),
                    *[("bridge", GENERATE, {**sample, **option}) for option in
                      ({"n":2}, {"stream":True}, {"response_format":"url"}, {"unknown":1})],
                ]:
                    status, _ = call(path, body, key)
                    assert status == 400 and not upstream.hits, (key, path, status)
                for mode in ["missing","invalid","incomplete","disconnect"]:
                    upstream.mode = mode
                    status, result = call(GENERATE, sample, "mixed")
                    assert status == 502 and len(upstream.hits) == 1, (mode, status, str(result)[:160], len(upstream.hits))
                for key, body in [("mixed", {**sample, "n":2}), ("raw", sample),
                                  ("bridge", {**sample, "model":"gpt-6.3-astra-custom"})]:
                    status, result = call(GENERATE, body, key)
                    assert status == 200 and result["data"][0]["b64_json"] == "native"
                    assert upstream.hits[0][0].endswith(GENERATE)
                print("PASS Astra alias, retry isolation, stream aggregation, Images generation/edit and failure boundaries")
            finally:
                proc.terminate()
                proc.wait(timeout=10)
                upstream.shutdown()


if __name__ == "__main__":
    main(sys.argv[1])
