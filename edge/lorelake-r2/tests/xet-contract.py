"""Exercise rejection with real hf_xet-produced v1 shard and xorb requests."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
import threading
import time

import hf_xet
import httpx


class Capture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        if self.path == "/v2/shards" or self.path.startswith("/v1/xorb-grants/"):
            return self.send_error(404)
        data = self.rfile.read(int(self.headers["Content-Length"]))
        if self.path.startswith("/v1/xorbs/") or self.path == "/v1/shards":
            self.server.captured[self.path] = data
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"result":1,"was_inserted":true}')


with tempfile.TemporaryDirectory() as tmp:
    path = Path(tmp)/"test.bin"
    data = hashlib.shake_256(b"xet admission").digest(524297)
    path.write_bytes(data)
    oid = hashlib.sha256(data).hexdigest()
    with http.server.ThreadingHTTPServer(("127.0.0.1",0),Capture) as server:
        server.captured = {}
        threading.Thread(target=server.serve_forever,daemon=True).start()
        receipt, = hf_xet.upload_files([str(path)],f"http://127.0.0.1:{server.server_port}",
                                      ("fixture",int(time.time())+600),None,None,"dataset")
        server.shutdown()
        requests = server.captured
    assert receipt.sha256 == oid
    shard = requests.pop("/v1/shards")
    (route, frame), = requests.items()
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        port = sock.getsockname()[1]
    env = dict(os.environ,PORT=str(port),STATE=tmp,WORKER_XET="datasets",
               READER=secrets.token_hex(32),WRITER=secrets.token_hex(32),LFS_KEY=secrets.token_hex(32))
    worker = subprocess.Popen(["node","tests/artifact-server.mjs"],env=env,text=True,
                              stdin=subprocess.PIPE,stdout=subprocess.PIPE)
    try:
        origin=worker.stdout.readline().strip()
        with httpx.Client(base_url=origin,trust_env=False,timeout=30) as http:
            issuer={"authorization":"Bearer "+"x"*32}
            def issue():
                token=http.post("/token/datasets/demo/large",headers=issuer).raise_for_status().json()
                return {"authorization":"Bearer "+token["accessToken"]}
            lookup="/read/datasets/demo/large/"+oid
            assert http.post(lookup,headers=issuer).status_code==404
            assert http.post(route,content=frame).status_code==403
            auth=issue()
            assert http.post(route,content=frame[:-1],headers=auth).status_code==422
            assert http.post(route[:-64]+"0"*64,content=frame,headers=auth).status_code==422
            http.post(route,content=frame,headers=auth).raise_for_status()
            assert http.post("/v1/shards",content=shard,headers=issue()).status_code>=400
            count=int.from_bytes(shard[84:88],"little")
            for offset in (48,96+96*count):
                altered=bytearray(shard)
                altered[offset]^=1
                assert http.post("/v1/shards",content=bytes(altered),headers=auth).status_code==422
                assert http.post(lookup,headers=issuer).status_code==404
            http.post("/v1/shards",content=shard,headers=auth).raise_for_status()
            grant=http.post(lookup,headers=issuer).raise_for_status().json()
            assert grant["hash"]==receipt.hash
            read={"authorization":"Bearer "+grant["accessToken"]}
            assert http.post(route,content=frame,headers=read).status_code==404
            route="/v2/reconstructions/"+receipt.hash
            assert http.get(route,headers=auth).status_code==404
            plan=http.get(route,headers=read).raise_for_status().json()
            url=next(iter(plan["xorbs"].values()))[0]["url"]
            assert http.get(url,headers={"Range":"bytes=0-1"}).status_code==416
            print("PASS Xet frame truncation, xorb identity, isolated staging, Xet and SHA-256 mismatch, grant scope, ranges")
    finally:
        worker.stdin.close()
        assert worker.wait(timeout=10)==0
