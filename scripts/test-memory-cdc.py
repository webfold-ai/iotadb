#!/usr/bin/env python3
"""Native durable destination, actual HTTP source contract fixture, synthetic records."""
import hashlib
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

def load(name):
    spec=importlib.util.spec_from_file_location(name,Path(__file__).with_name(name+".py"))
    m=importlib.util.module_from_spec(spec);spec.loader.exec_module(m);return m

fixture=load("test-publish-memory")
cdc=load("memory-cdc")
def row(i,body):
    return cdc.p.canonical({"memory_id":str(i),"body":body,"body_hash":hashlib.sha256(body.encode()).hexdigest(),"status":"active"})

def main(binary,root):
    t=fixture.mint(binary,root,"telos","demo/telos-cdc")
    n=fixture.mint(binary,root,"nexus","demo/nexus-cdc")
    child,hub=fixture.start(binary,root)
    log=root/"memory.jsonl"
    head="a"*64
    samples=[{"id":str(i),"fields":{"memory":"x"*1024}} for i in range(256)]
    source_calls=[]
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            source_calls.append(self.path)
            if self.headers.get("Authorization")!="Bearer nexus":
                self.send_error(403);return
            if self.path=="/datasets/memory/hub-access?write=1":
                body=cdc.p.canonical({"head":head,"workspace":"w","dataset":"memory","access":"write"})
            elif self.path=="/datasets/memory/export/"+head:
                body=cdc.p.canonical({"schema":"nexus.corpus.manifest","schema_version":1,"dataset_id":"memory","samples":samples})
            else:
                self.send_error(409);return
            self.send_response(200);self.send_header("x-nexus-revision",head);self.end_headers();self.wfile.write(body)
        def log_message(self,*_):pass
    with ThreadingHTTPServer(("127.0.0.1",0),Handler) as source:
        thread=threading.Thread(target=source.serve_forever);thread.start()
        try:
            endpoint="http://127.0.0.1:"+str(source.server_port)
            tb={"kind":"telos","source_id":"fixture","identity":"test"}
            nb={"kind":"nexus","source_id":"fixture","identity":"test"}
            def telos():return cdc.cycle(hub,t,"demo/telos-cdc",tb,lambda old:cdc.telos(log,old))
            def nexus():return cdc.cycle(hub,n,"demo/nexus-cdc",nb,lambda old:cdc.nexus(endpoint,"memory","w","nexus",old))
            original=b"".join(row(i,"x"*1024) for i in range(256))
            log.write_bytes(original)
            initial=telos();assert initial["changed"]
            replay=telos();assert not replay["changed"] and replay["payload_bytes"]==0
            addition=row(500,"new");log.write_bytes(original+addition+b'{"torn":')
            delta=telos();assert delta["payload_bytes"]==len(addition) and delta["new_rows"]==1
            assert not telos()["changed"]
            log.write_bytes(original.replace(b"x",b"y",1)+addition)
            try:telos()
            except ValueError as exc:assert "prefix" in str(exc)
            else:raise AssertionError("rewritten prefix accepted")
            log.write_bytes(original+addition)
            first=nexus();assert first["changed"]
            unchanged=nexus();assert not unchanged["changed"] and unchanged["source_gets"]==1
            head="b"*64;samples[10]["fields"]["memory"]="changed";samples.pop(20)
            changed=nexus();assert changed["changed"] and 0<changed["payload_bytes"]<first["payload_bytes"]
            head="c"*64;samples.clear();empty=nexus();assert empty["changed"] and empty["segments_removed"]>0
            child.kill();child.wait();child,hub=fixture.start(binary,root)
            assert not telos()["changed"] and not nexus()["changed"]
            # A larger append is drained in bounded commits, never emitting a
            # 128 MiB inline request that exceeds the Worker transport ceiling.
            large=b"".join(row(1000+i,"z"*100000) for i in range(40))
            log.write_bytes(original+addition+large)
            part1=telos();part2=telos()
            assert 0<part1["payload_bytes"]<=cdc.MAX_CYCLE_BYTES
            assert part1["payload_bytes"]+part2["payload_bytes"]==len(large)
            assert not telos()["changed"]
            api=fixture.HfApi(endpoint=hub,token=t)
            assert api.dataset_info("demo/telos-cdc",revision=initial["revision"]).sha==initial["revision"]
            for label,receipt in [("telos_initial",initial),("telos_replay",replay),("telos_append",delta),("nexus_initial",first),("nexus_replay",unchanged),("nexus_delta",changed),("nexus_delete_all",empty),("telos_large_part1",part1),("telos_large_part2",part2)]:
                print(json.dumps({"case":label,**receipt}))
            print("PASS append-only cursor, torn tail, prefix integrity, Nexus changed/deleted samples, replay, restart")
        finally:
            child.kill();child.wait();source.shutdown();thread.join()
if __name__=="__main__":
    with tempfile.TemporaryDirectory() as tmp: main(str(Path(sys.argv[1]).resolve()),Path(tmp))
