"""Opt-in Xet ingestion. One isolated process, staging volume and Kleis key per repository."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import hashlib
import hmac
import json
import os
import re
import secrets
import struct
import tempfile
import threading
import time

import hf_xet
import httpx

MAX = 512 << 20
MAGIC = bytes.fromhex("48465265706f4d6574614461746100556967456a7b815783a5bdd95ccdd14aa9")


def identity(record):
    return "".join(f"{word:016x}" for word in struct.unpack("<4Q",record[:32]))


def files(shard):
    """Streaming MDB file table. Require both verification entries and SHA-256."""
    if shard[:32]!=MAGIC or shard[32:40]!=struct.pack("<Q",2) or len(shard)%48:
        raise ValueError("shard header")
    pos = 48
    total = 0
    for _ in range(257):
        head = shard[pos:pos+48]
        pos += 48
        if head[:32]==b"\xff"*32:
            return
        flags,count = struct.unpack_from("<II",head,32)
        if flags!=0xc0000000 or not 1<=count<=4096:
            raise ValueError("unsupported file entry")
        terms = []
        size = 0
        for _ in range(count):
            segment = shard[pos:pos+48]
            pos += 48
            length,start,end = struct.unpack_from("<III",segment,36)
            size += length
            if not length or not start<end<=65536:
                raise ValueError("invalid segment")
            terms.append(dict(hash=identity(segment),unpacked_length=length,range=dict(start=start,end=end)))
        pos += 48*count
        total += size
        if total>MAX:
            raise ValueError("shard limit")
        yield identity(head),identity(shard[pos:pos+48]),size,terms
        pos += 48
    raise ValueError("file count")


def index(path):
    offsets=[0]
    with path.open("rb") as stream:
        while header:=stream.read(8):
            if len(header)!=8 or header[0]!=0 or len(offsets)>65536:
                raise ValueError("chunk header")
            length=int.from_bytes(header[1:4],"little")
            if not 0<length<=1<<20:
                raise ValueError("chunk length")
            offsets.append(stream.seek(length,1))
    if offsets[-1]!=path.stat().st_size:
        raise ValueError("truncated xorb")
    return offsets


class Handler(BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass  # Do not log transfer capabilities.

    def respond(self,status,value):
        data=json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type","application/json")
        self.send_header("Cache-Control","no-store")
        self.send_header("Content-Length",str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def plan(directory,terms,origin,secret):
    xorbs, routes, offsets = {}, {}, {}
    for i,term in enumerate(terms):
        key=term["hash"]
        path=directory/key
        if key not in offsets:
            offsets[key]=index(path)
        span=term["range"]
        start=offsets[key][span["start"]]
        end=offsets[key][span["end"]]-1
        route=f"/{secret}/{i}"
        routes[route]=(path,start,end)
        xorbs.setdefault(key,[]).append(dict(url=origin+route,ranges=[
            dict(chunks=span,bytes=dict(start=start,end=end))]))
    return xorbs,routes


def reconstruct(directory, file_hash, size, terms, output):
    # Delegate decompression, grouping and range assembly to the reference client.
    secret=secrets.token_hex(32)
    class Local(Handler):
        def do_GET(self):
            if self.path=="/v2/reconstructions/"+file_hash:
                return self.respond(200,dict(offset_into_first_range=0,terms=terms,xorbs=xorbs))
            if self.path not in routes:
                return self.send_error(404)
            path,first,last=routes[self.path]
            if self.headers.get("Range")!=f"bytes={first}-{last}":
                return self.send_error(416)
            self.send_response(206)
            self.send_header("Content-Range",f"bytes {first}-{last}/{path.stat().st_size}")
            self.send_header("Content-Length",str(last-first+1))
            self.end_headers()
            with path.open("rb") as source:
                source.seek(first)
                remaining=last-first+1
                while remaining:
                    data=source.read(min(remaining,262144))
                    if not data:
                        raise ValueError("short xorb")
                    self.wfile.write(data)
                    remaining-=len(data)
    with ThreadingHTTPServer(("127.0.0.1",0),Local) as server:
        origin="http://127.0.0.1:"+str(server.server_port)
        xorbs,routes=plan(directory,terms,origin,secret)
        threading.Thread(target=server.serve_forever,args=(0.05,),daemon=True).start()
        try:
            hf_xet.download_files([hf_xet.PyXetDownloadInfo(str(output),file_hash,size)],
                                  origin,(secret,int(time.time())+600),None,None)
        finally:
            server.shutdown()


def store(config, output, oid, size):
    with httpx.Client(trust_env=False,timeout=120) as client:
        response=client.post(config["destination"]+("/" if config.get("nativeKind")=="model" else "/datasets/")+config["id"]+".git/info/lfs/objects/batch",
            headers={"Authorization":"Bearer "+config["writer"]},
            json={"operation":"upload","transfers":["basic"],"objects":[{"oid":oid,"size":size}]})
        item=response.raise_for_status().json()["objects"][0]
        if item.get("error") or item["oid"]!=oid or item["size"]!=size:
            raise ValueError("LFS refused")
        if "actions" in item:
            url=item["actions"]["upload"]["href"]
            if not url.startswith(config["blob"]+"/hub-lfs/"):
                raise ValueError("wrong blob origin")
            with output.open("rb") as stream:
                client.put(url,content=stream,headers={"Content-Length":str(size)}).raise_for_status()


def serve(config,address):
    sessions={}
    published={}
    reads={}
    routes={}
    def sweep():
        now=time.time()
        for mapping in (sessions,published,reads,routes):
            for key in list(mapping):
                if mapping[key][0]<=now:
                    item=mapping.pop(key)
                    if mapping is sessions:
                        item[1].cleanup()

    class Server(ThreadingHTTPServer):
        def service_actions(self):
            if lock.acquire(blocking=False):
                try:
                    sweep()
                finally:
                    lock.release()
    lock=threading.Lock()
    if len(config["issuer"])<32:
        raise ValueError("missing issuer key")

    class Ingest(Handler):
        def do_POST(self):
            self.connection.settimeout(60)
            auth=self.headers.get("Authorization","")
            with lock:
                sweep()
                prefix="/read/"+config["kind"]+"/"+config["id"]+"/"
                if self.path.startswith(prefix):
                    if not hmac.compare_digest(auth,"Bearer "+config["issuer"]):
                        return self.send_error(403)
                    oid=self.path[len(prefix):]
                    if oid not in published or published[oid][0]<time.time()+60:
                        return self.send_error(404)
                    expiry,directory,file_hash,terms=published[oid]
                    # Only issue a reader scoped to this exact validated file.
                    token=hmac.digest(config["issuer"].encode(),(oid+":"+str(expiry)).encode(),"sha256").hex()
                    reads["Bearer "+token]=(expiry,directory,file_hash,terms)
                    return self.respond(200,dict(accessToken=token,exp=expiry,casUrl=config["origin"],hash=file_hash))
                if self.path=="/token/"+config["kind"]+"/"+config["id"]:
                    if not hmac.compare_digest(auth,"Bearer "+config["issuer"]):
                        return self.send_error(403)
                    if len(sessions)>=8:
                        return self.send_error(429)
                    token=secrets.token_hex(32)
                    expires=int(time.time())+900
                    sessions["Bearer "+token]=(expires,tempfile.TemporaryDirectory())
                    return self.respond(200,dict(accessToken=token,exp=expires,casUrl=config["origin"]))
                if auth not in sessions:
                    return self.send_error(403)
                directory=Path(sessions[auth][1].name)
                try:
                    length=int(self.headers.get("Content-Length","0"))
                    match=re.fullmatch("/v1/xorbs/default/([a-f0-9]{64})",self.path)
                    if match:
                        if (not 0<length<=72<<20 or len(list(directory.iterdir()))>=128
                                or sum(f.stat().st_size for f in directory.iterdir())+length>MAX):
                            return self.send_error(413)
                        with tempfile.NamedTemporaryFile(dir=directory,delete=False) as tmp:
                            while length:
                                data=self.rfile.read(min(262144,length))
                                if not data:
                                    raise ValueError("short input")
                                tmp.write(data)
                                length-=len(data)
                        target=directory/match[1]
                        if target.exists():
                            os.unlink(tmp.name)
                            return self.send_error(409)
                        os.replace(tmp.name,target)
                    elif self.path=="/v1/shards":
                        if not 0<length<=8<<20:
                            return self.send_error(413)
                        shard=self.rfile.read(length)
                        records=list(files(shard))
                        if len(shard)!=length or not records or len(published)+len(records)>512:
                            raise ValueError("invalid shard")
                        for file_hash,oid,size,terms in records:
                            with tempfile.TemporaryDirectory() as tmp:
                                output=Path(tmp)/"file"
                                reconstruct(directory,file_hash,size,terms,output)
                                with output.open("rb") as f:
                                    if (output.stat().st_size!=size or hashlib.file_digest(f,"sha256").hexdigest()!=oid
                                            or hf_xet.hash_files([str(output)])[0].hash!=file_hash):
                                        raise ValueError("identity mismatch")
                                store(config,output,oid,size)
                                published[oid]=(sessions[auth][0],directory,file_hash,terms)
                    else:
                        # No global dedup, direct upload grants or v2 shard progress.
                        return self.send_error(404)
                    return self.respond(200,dict(result=1,was_inserted=True))
                except Exception:
                    return self.send_error(400)

        def do_GET(self):
            auth=self.headers.get("Authorization","")
            with lock:
                sweep()
                if self.path.startswith("/v2/reconstructions/") and auth in reads:
                    expiry,directory,file_hash,terms=reads[auth]
                    if self.path!="/v2/reconstructions/"+file_hash:
                        return self.send_error(403)
                    secret=hmac.digest(config["issuer"].encode(),auth.encode(),"sha256").hex()
                    xorbs,parts=plan(directory,terms,config["origin"],secret)
                    if len(routes)+len(parts)>16384:
                        return self.send_error(429)
                    for route,part in parts.items():
                        routes[route]=(expiry,part)
                    return self.respond(200,dict(offset_into_first_range=0,terms=terms,xorbs=xorbs))
                if self.path not in routes:
                    return self.send_error(404)
                path,first,last=routes[self.path][1]
                if self.headers.get("Range")!=f"bytes={first}-{last}":
                    return self.send_error(416)
                stream=path.open("rb")
                total=path.stat().st_size
            with stream:
                self.send_response(206)
                self.send_header("Content-Range",f"bytes {first}-{last}/{total}")
                self.send_header("Content-Length",str(last-first+1))
                self.end_headers()
                stream.seek(first)
                remaining=last-first+1
                while remaining:
                    data=stream.read(min(remaining,262144))
                    if not data:
                        return
                    self.wfile.write(data)
                    remaining-=len(data)
    return Server(address,Ingest)


if __name__=="__main__":
    serve(json.loads(os.environ["XET_CONFIG"]),("127.0.0.1",int(os.environ.get("PORT","8755")))).serve_forever()
