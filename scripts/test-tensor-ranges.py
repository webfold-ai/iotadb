#!/usr/bin/env python3
"""Real loopback HTTP range transport for the existing raw-frame archive format."""
import hashlib
import http.server
import importlib.util
import json
from pathlib import Path
import tempfile
import threading
import time
import unittest

spec=importlib.util.spec_from_file_location("model",Path(__file__).with_name("tensor-model.py"))
model=importlib.util.module_from_spec(spec);spec.loader.exec_module(model)
archive=model.archive

class RangeTest(unittest.TestCase):
    def test_ranges(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            frames=[b"header"]+[bytes([i])*1048576 for i in range(12)]
            payload=b"".join(frames);entries=[];offset=0
            for frame in frames:
                entries.append(dict(offset=offset,stored=len(frame),size=len(frame),encoding="raw",
                                    sha256=archive.sha(frame),stored_sha256=archive.sha(frame)))
                offset+=len(frame)
            manifest=json.dumps(dict(version=1,dtype="BF16",source_sha256=archive.sha(payload),
                                      source_bytes=len(payload),frames=entries)).encode()
            folder=root/"weights-0";folder.mkdir()
            (folder/"manifest.json").write_bytes(manifest)
            descriptor=json.dumps(dict(version=1,files=[dict(name="model.safetensors",archive=folder.name,
                                    manifest_sha256=archive.sha(manifest),sha256=archive.sha(payload))])).encode()
            (root/"model-archive.json").write_bytes(descriptor)
            calls=[];mode=["ok"]
            class Handler(http.server.BaseHTTPRequestHandler):
                def log_message(self,*args):pass
                def do_GET(self):
                    assert self.headers["Authorization"]=="Bearer fixture"
                    if mode[0]=="redirect":
                        self.send_response(302);self.send_header("Location","http://127.0.0.1:1/");self.end_headers();return
                    a,b=map(int,self.headers["Range"].removeprefix("bytes=").split("-"))
                    part=payload[a:b+1];calls.append((a,len(part)))
                    if mode[0]=="corrupt":part=bytes([part[0]^1])+part[1:]
                    self.send_response(206 if mode[0]!="whole" else 200)
                    self.send_header("Content-Length",str(len(part)))
                    self.send_header("Content-Range",f"bytes {a}-{b}/{len(payload)+(mode[0]=='extent')}")
                    self.end_headers()
                    try:self.wfile.write(part)
                    except (BrokenPipeError,ConnectionResetError):pass
            server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
            thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
            try:
                remote=model.hub_range_fetch("bench/model","a"*40,f"http://127.0.0.1:{server.server_port}","fixture")
                receipts=[]
                for window in [1048576,archive.MAX_WINDOW]:
                    calls.clear();dst=root/str(window);t=time.perf_counter()
                    archive.restore_ranges(manifest,lambda o,l,t:remote("weights-0/payload.znn",o,l,t),
                                           dst,archive.sha(manifest),window=window)
                    self.assertEqual(model.sha(dst),archive.sha(payload))
                    receipts.append(dict(window=window,gets=len(calls),bytes=sum(n for _,n in calls),
                                         elapsed_ms=(time.perf_counter()-t)*1000))
                self.assertEqual([x["gets"] for x in receipts],[13,2])
                print(json.dumps(receipts))
                def fetch(path):
                    if path.endswith("payload.znn"):raise AssertionError("full staging")
                    return root/path
                with model.materialized(fetch,archive.sha(descriptor),fetch_range=remote) as restored:
                    self.assertEqual(model.sha(restored/"model.safetensors"),archive.sha(payload))
                import urllib.request
                with model.canonical_endpoint({("bench/model","a"*40):(fetch,archive.sha(descriptor),remote)},"x"*32) as endpoint:
                    req=urllib.request.Request(endpoint+"/bench/model/resolve/"+"a"*40+"/model.safetensors",headers={"Authorization":"Bearer "+"x"*32,"Range":"bytes=0-5"})
                    with urllib.request.urlopen(req) as response:self.assertEqual(response.read(),b"header")
                calls.clear()
                with self.assertRaises(ValueError):
                    with model.materialized(fetch,archive.sha(descriptor),fetch_range=remote,max_output=1):pass
                self.assertFalse(calls)
                for bad in ["corrupt","whole","extent","redirect"]:
                    mode[0]=bad;dst=root/bad
                    with self.assertRaises((ValueError,OSError)):
                        archive.restore_ranges(manifest,lambda o,l,t:remote("weights-0/payload.znn",o,l,t),
                                               dst,archive.sha(manifest))
                    self.assertFalse(dst.exists())
                calls.clear()
                with self.assertRaises(ValueError):
                    archive.restore_ranges(manifest,lambda o,l,t:remote("weights-0/payload.znn",o,l,t),root/"wrong","0"*64)
                self.assertFalse(calls)
            finally:server.shutdown();server.server_close();thread.join()

if __name__=="__main__":unittest.main()
