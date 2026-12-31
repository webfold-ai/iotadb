#!/usr/bin/env python3
"""Native dataset publication with a pinned OCI Distribution fixture edge."""
import hashlib
import http.server
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import threading


def load(name,path):
    spec=importlib.util.spec_from_file_location(name,Path(__file__).with_name(path))
    m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m);return m


t=load("test","test-funes-export.py")
x=load("oci","oci-dataset-import.py")
descriptor=lambda data,media:{"digest":"sha256:"+hashlib.sha256(data).hexdigest(),"size":len(data),"mediaType":media}
raw=json.dumps({"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
    "config":descriptor(b"config","application/vnd.oci.image.config.v1+json"),
    "layers":[descriptor(b"layer","application/vnd.oci.image.layer.v1.tar")]}).encode()
digest="sha256:"+hashlib.sha256(raw).hexdigest()


class Registry(http.server.BaseHTTPRequestHandler):
    corrupt=False
    def do_GET(self):
        assert self.headers.get("Authorization")=="Bearer registry-test"
        assert self.path=="/v2/demo/image/manifests/"+digest
        body=raw+b" " if self.corrupt else raw
        self.send_response(200);self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)
    def log_message(self,*args):pass


with tempfile.TemporaryDirectory() as tmp:
    child,origin=t.start(str(Path(sys.argv[1]).resolve()),Path(tmp),True)
    server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Registry)
    threading.Thread(target=server.serve_forever,daemon=True).start()
    registry=f"http://127.0.0.1:{server.server_port}"
    try:
        def store(): return x.export.Store(origin,None,"demo/oci")
        receipt=x.import_manifest(registry,"demo/image",digest,"registry-test",store())
        p=f"/datasets/demo/oci/resolve/{receipt['revision']}/oci/manifest.json"
        assert t.get(origin,p)[0]==raw
        again=x.import_manifest(registry,"demo/image",digest,"registry-test",store())
        assert again["puts"]==0 and again["revision"]==receipt["revision"]
        Registry.corrupt=True
        try:x.import_manifest(registry,"demo/image",digest,"registry-test",store())
        except ValueError:pass
        else:raise AssertionError("tampered OCI bytes accepted")
        assert t.get(origin,p)[0]==raw
        print(json.dumps({"initial":receipt,"replay":again,"corruption_rejected":True}))
    finally:
        server.shutdown();server.server_close();child.kill();child.wait()
