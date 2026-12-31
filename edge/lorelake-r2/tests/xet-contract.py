"""Exercise rejection with real hf_xet-produced v1 shard and xorb requests."""
import hashlib
import http.server
from http.server import ThreadingHTTPServer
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
    env = dict(os.environ,PORT=str(port),STATE=tmp,WORKER_XET="datasets",DEDUP=os.environ.get("TEST_DEDUP","repository"),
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
            # Corrupt every auxiliary field class independently.
            xorb=192+96*count
            assert http.post("/v1/shards",content=shard[:-48],headers=auth).status_code>=400
            assert http.post("/v1/shards",content=shard+bytes(48),headers=auth).status_code>=400
            for offset in (40,48,88,128,96+48*count,128+48*count,96+96*count,
                           128+96*count,xorb-1,xorb,xorb+32,xorb+36,xorb+40,xorb+44,
                           xorb+48,xorb+80,xorb+84,xorb+88,xorb+92,len(shard)-1):
                altered=bytearray(shard)
                altered[offset]^=1
                assert http.post("/v1/shards",content=bytes(altered),headers=auth).status_code in (400,422),offset
                assert http.post(lookup,headers=issuer).status_code==404
            # Rebuild the upstream MDB serialization around genuine SDK records.
            import struct
            def with_footer(indexed):
                chunk_count=struct.unpack_from("<I",shard,xorb+36)[0]
                out=bytearray(shard)
                struct.pack_into("<Q",out,40,200)
                start=len(out)
                if indexed:
                    for at in (48,xorb):
                        out.extend(shard[at:at+8]+bytes(4))
                    rows=sorted((struct.unpack_from("<Q",shard,xorb+48*(j+1))[0],0,j)
                                for j in range(chunk_count))
                    for row in rows:
                        out.extend(struct.pack("<QII",*row))
                else:
                    out[xorb+48+43]=128
                n=int(indexed)
                out.extend(struct.pack("<25Q",1,48,xorb,start,n,start+12*n,n,start+24*n,
                                       n*chunk_count,*([0]*5),2**64-1,*([0]*6),0,len(data),len(data),len(out)))
                return bytes(out)
            indexed=with_footer(True)
            for offset in [*range(len(shard),len(indexed)-200,4),*range(len(indexed)-200,len(indexed),8)]:
                corrupt=bytearray(indexed)
                corrupt[offset]^=1
                assert http.post("/v2/shards",content=bytes(corrupt),headers=auth).status_code in (400,422),offset
            assert http.post(lookup,headers=issuer).status_code==404
            for wire in (indexed,with_footer(False)):
                reply=http.post("/v2/shards",content=wire,headers=auth).raise_for_status()
                assert reply.json()=={"type":"result"} and reply.content.endswith(b"\n")
            print("PASS indexed and streaming MDB, v2 result, footer and index mutations")
            http.post("/v1/shards",content=shard,headers=auth).raise_for_status()
            # A fresh writer discovers a prior xorb and publishes using only a
            # file section. No xorb transfer occurs in the second session.
            first=shard[xorb+48:xorb+80]
            key="".join(f"{int.from_bytes(first[j:j+8],'little'):016x}" for j in range(0,32,8))
            query="/v1/chunks/default/"+key
            other=issue()
            reduced=shard[:xorb]+shard[-48:]
            assert http.post("/v1/shards",content=reduced,headers=other).status_code==422
            assert http.get(query).status_code==403
            answer=http.get(query,headers=other).raise_for_status().content
            assert answer[96:-248]==shard[xorb:-48]
            assert int.from_bytes(answer[-8:],"little")==len(answer)-200
            http.post("/v1/shards",content=reduced,headers=other).raise_for_status()
            print("PASS auxiliary sections and cross-session Xet reuse without xorb reupload")
            if os.environ.get("XET_MVHT"):
                # Exact paired randomization test of the joint sharp null of
                # no change in request-body bytes or time. Keep paired signs
                # together to preserve dependence between the two outcomes.
                from fractions import Fraction
                from itertools import product
                import random
                rng=random.Random(7271)
                pairs=[]
                for trial in range(12):
                    order=["full","reuse"]
                    rng.shuffle(order)
                    pair={"order":order}
                    for mode in order:
                        who=issue()
                        begin=time.perf_counter_ns()
                        if mode=="full":
                            http.post(route,content=frame,headers=who).raise_for_status()
                            body=shard
                            sent=len(frame)
                        else:
                            http.get(query,headers=who).raise_for_status()
                            body=reduced
                            sent=0
                        http.post("/v1/shards",content=body,headers=who).raise_for_status()
                        pair[mode]=[sent+len(body),time.perf_counter_ns()-begin]
                        assert http.post(lookup,headers=issuer).json()["hash"]==receipt.hash
                    pairs.append(pair)
                diffs=[[p["full"][j]-p["reuse"][j] for p in pairs] for j in range(2)]
                def score(signs):
                    return sum(Fraction(sum(a*b for a,b in zip(signs,col))**2,
                                        sum(x*x for x in col) or 1) for col in diffs)
                observed=score([1]*len(pairs))
                extreme=sum(score(s)>=observed for s in product((-1,1),repeat=len(pairs)))
                Path(os.environ["XET_MVHT"]).write_text(json.dumps(dict(
                    seed=7271,outcomes=["request_body_bytes","elapsed_ns"],pairs=pairs,
                    statistic=float(observed),extreme=extreme,permutations=2**len(pairs),
                    joint_p=extreme/(2**len(pairs))),indent=2)+"\n")
            # A new hf-xet process must discover the previous upload through
            # the network. Observe the actual request bodies, independently of
            # server metadata and the first process's local shard cache.
            import sys
            class Proxy(Capture):
                def log_message(self,*args):
                    pass
                def do_GET(self):
                    body=self.rfile.read(int(self.headers.get("Content-Length",0)))
                    response=http.request(self.command,self.path,content=body,
                                          headers={"Authorization":self.headers.get("Authorization","")})
                    self.server.calls.append((self.command,self.path.split("/")[2],len(body),response.status_code))
                    self.send_response(response.status_code)
                    self.send_header("Content-Length",str(len(response.content)))
                    self.end_headers()
                    self.wfile.write(response.content)
                do_POST=do_GET
            with ThreadingHTTPServer(("127.0.0.1",0),Proxy) as proxy:
                proxy.calls=[]
                threading.Thread(target=proxy.serve_forever,daemon=True).start()
                code="""import hf_xet,os,time,sys
s,=hf_xet.upload_files([sys.argv[1]],sys.argv[2],(os.environ['SESSION'],int(time.time())+600),None,None,'dataset')
print(s.sha256)"""
                proc=subprocess.run([sys.executable,"-c",code,str(path),f"http://127.0.0.1:{proxy.server_port}"],
                    env=dict(os.environ,HF_HOME=tmp+"/fresh",HF_XET_CACHE=tmp+"/fresh/xet",
                             SESSION=issue()["authorization"].split()[1],NO_PROXY="127.0.0.1"),
                    capture_output=True,timeout=45,text=True)
                proxy.shutdown()
                print("dedup traffic",proxy.calls)
                assert proc.returncode==0 and oid in proc.stdout,proc.stderr[-450:]
                assert ("GET","chunks",0,200) in proxy.calls
                assert not any(c[1]=="xorbs" for c in proxy.calls)
            grant=http.post(lookup,headers=issuer).raise_for_status().json()
            assert grant["hash"]==receipt.hash
            read={"authorization":"Bearer "+grant["accessToken"]}
            assert http.get(query,headers=read).status_code==404
            assert http.post(route,content=frame,headers=read).status_code==404
            route="/v2/reconstructions/"+receipt.hash
            assert http.get(route,headers=auth).status_code==404
            plan=http.get(route,headers=read).raise_for_status().json()
            partial=http.get(route,headers={**read,"Range":"bytes=51000-52000"}).raise_for_status().json()
            assert partial["offset_into_first_range"]==51000-int.from_bytes(shard[xorb+128:xorb+132],"little")
            assert partial["terms"][0]["range"]["start"]==1
            assert http.get(route,headers={**read,"Range":f"bytes={len(data)}-"}).status_code==416
            url=next(iter(plan["xorbs"].values()))[0]["url"]
            assert http.get(url,headers={"Range":"bytes=0-1"}).status_code==416
            print("PASS Xet frame truncation, xorb identity, isolated staging, Xet and SHA-256 mismatch, grant scope, ranges")
    finally:
        worker.stdin.close()
        assert worker.wait(timeout=10)==0
    if env["DEDUP"]=="shared":
        # Separate Hub buckets and coordinators. Restart with a different
        # repository in the same pool, then with an isolated pool.
        for pool in ("isolated","trusted"):
            fresh=dict(env,TEST_REPO="demo/second",TEST_POOL=pool)
            other=subprocess.Popen(["node","tests/artifact-server.mjs"],env=fresh,text=True,
                                   stdin=subprocess.PIPE,stdout=subprocess.PIPE)
            try:
                with httpx.Client(base_url=other.stdout.readline().strip(),trust_env=False) as client:
                    token=client.post("/token/datasets/demo/second",headers=issuer).raise_for_status().json()
                    who={"authorization":"Bearer "+token["accessToken"]}
                    probe="/read/datasets/demo/second/"+oid
                    assert client.post(probe,headers=issuer).status_code==404
                    assert client.get(query,headers=auth).status_code==403
                    assert client.post("/v2/shards",content=reduced,headers=who).status_code==422
                    hit=client.get(query,headers=who)
                    if pool=="isolated":
                        assert hit.status_code==404
                    else:
                        hit.raise_for_status()
                        client.post("/v2/shards",content=reduced,headers=who).raise_for_status()
                        assert client.post(probe,headers=issuer).json()["hash"]==receipt.hash
            finally:
                other.stdin.close()
                assert other.wait(timeout=10)==0
        print("PASS shared cross-repo reuse after restart, isolated pool and grant replay controls")
