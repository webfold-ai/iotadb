"""Opt-in transparent local materialization of a pinned ZipNN model/PEFT snapshot.
Canonical HF files and revisions are unchanged. No monkeypatch or remote code.
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import re
import tempfile
import shutil
from contextlib import contextmanager

spec=importlib.util.spec_from_file_location("tensor_archive",Path(__file__).with_name("tensor-archive.py"))
archive=importlib.util.module_from_spec(spec)
spec.loader.exec_module(archive)

MAX_FILES=2048
MAX_DESCRIPTOR=4*1024*1024

def sha(path):
    with path.open("rb") as f:return hashlib.file_digest(f,"sha256").hexdigest()

def name(s):
    if not isinstance(s,str) or not re.fullmatch(r"[A-Za-z0-9_.-]{1,192}",s) or s in (".","..","model-archive.json"):
        raise ValueError("unsafe file name")
    return s

def pack_model(source,destination,*,encoding="zipnn"):
    """Archive a stock save_pretrained directory; uncompressible weights stay raw."""
    if encoding not in ("zipnn","blosc2"):raise ValueError("codec selection")
    destination.mkdir()
    files=[]
    children=sorted(source.iterdir())
    if not 0<len(children)<=MAX_FILES:raise ValueError("file count")
    for i,p in enumerate(children):
        n=name(p.name)
        if not p.is_file() or p.is_symlink():raise ValueError("flat ordinary model files required")
        if n.endswith(".safetensors"):
            folder=destination/f"weights-{i}"
            try:
                digest=archive.pack(p,folder,encoding=encoding)
            except ValueError:
                if folder.exists():shutil.rmtree(folder)
            else:
                if sum(f.stat().st_size for f in folder.iterdir())<p.stat().st_size:
                    files.append(dict(name=n,archive=folder.name,manifest_sha256=digest,sha256=sha(p)))
                    continue
                shutil.rmtree(folder)
        out=destination/f"raw-{i}"
        shutil.copyfile(p,out)
        files.append(dict(name=n,raw=out.name,sha256=sha(p)))
    descriptor=destination/"model-archive.json"
    descriptor.write_text(json.dumps(dict(version=1,files=files),sort_keys=True,separators=(",",":")))
    return sha(descriptor)

@contextmanager
def materialized(fetch,descriptor_digest,*,fetch_range=None,max_output=64*1024**3):
    """fetch(relative path) must retrieve from a single pinned authorized revision."""
    descriptor=Path(fetch("model-archive.json"))
    if descriptor.stat().st_size>MAX_DESCRIPTOR or sha(descriptor)!=descriptor_digest:raise ValueError("descriptor digest")
    m=json.loads(descriptor.read_bytes())
    if m["version"]!=1 or not 0<len(m["files"])<=MAX_FILES:raise ValueError("descriptor format")
    with tempfile.TemporaryDirectory() as tmp:
        root=Path(tmp);seen=set();remaining=max_output
        if type(remaining) is not int or remaining<0:raise ValueError("model output budget")
        for entry in m["files"]:
            n=name(entry["name"])
            if n in seen:raise ValueError("duplicate model file")
            seen.add(n)
            if "raw" in entry:
                p=Path(fetch(name(entry["raw"])))
                if p.stat().st_size>remaining:raise ValueError("model output budget")
                if sha(p)!=entry["sha256"]:raise ValueError("file digest")
                shutil.copyfile(p,root/n)
            else:
                prefix=name(entry["archive"])
                manifest=Path(fetch(prefix+"/manifest.json"))
                with manifest.open("rb") as f:data=f.read(archive.MAX_MANIFEST+1)
                if fetch_range is None:
                    with Path(fetch(prefix+"/payload.znn")).open("rb") as payload:
                        def read(offset,length,total):
                            if payload.seek(0,2)!=total:raise ValueError("payload extent")
                            payload.seek(offset);return payload.read(length)
                        archive.restore_ranges(data,read,root/n,entry["manifest_sha256"],max_output=remaining)
                else:
                    archive.restore_ranges(data,lambda o,l,t:fetch_range(prefix+"/payload.znn",o,l,t),
                                           root/n,entry["manifest_sha256"],max_output=remaining)
                if sha(root/n)!=entry["sha256"]:raise ValueError("restored model digest")
            remaining-=(root/n).stat().st_size
        yield root

def hub_fetch(repo,revision,endpoint,token,cache_dir=None):
    """Use stock Hub client with exact revision; never obtain a descriptor from moving main."""
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}",revision):raise ValueError("pinned revision required")
    from huggingface_hub import hf_hub_download
    return lambda p:hf_hub_download(repo,p,repo_type="model",revision=revision,endpoint=endpoint,token=token,cache_dir=cache_dir)

def hub_range_fetch(repo,revision,endpoint,token):
    """Bounded direct Hub range reads. Redirects fail closed; no credential forwarding."""
    import urllib.request
    from urllib.parse import quote,urlsplit
    if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+",repo) or not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}",revision):
        raise ValueError("pinned repository and revision required")
    origin=urlsplit(endpoint)
    if origin.username or origin.password or origin.query or origin.fragment or not origin.netloc or (
        origin.scheme!="https" and not (origin.scheme=="http" and origin.hostname in ("127.0.0.1","localhost","::1"))):
        raise ValueError("HTTPS or loopback Hub required")
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self,*args,**kwargs):return None
    opener=urllib.request.build_opener(NoRedirect)
    def fetch(path,offset,length,total):
        if not 0<length<=archive.MAX_WINDOW or not 0<=offset<total or offset+length>total:
            raise ValueError("range bound")
        url=endpoint.rstrip("/")+"/"+repo+"/resolve/"+revision+"/"+quote(path,safe="/")
        req=urllib.request.Request(url,headers={"Authorization":"Bearer "+token,
            "Range":f"bytes={offset}-{offset+length-1}","Accept-Encoding":"identity"})
        with opener.open(req,timeout=60) as reply:
            if (reply.status!=206 or reply.headers.get("Content-Range")!=f"bytes {offset}-{offset+length-1}/{total}"
                or reply.headers.get("Content-Encoding","identity")!="identity"
                or reply.headers.get("Content-Length")!=str(length)):
                raise ValueError("invalid range response")
            body=reply.read(length+1)
            if len(body)!=length:raise ValueError("range response length")
            return body
    return fetch

@contextmanager
def fastsafetensors_buffer(fetch,descriptor_digest,device,*,fetch_range=None,max_output=64*1024**3,nogds=True):
    """Optional upstream native loader; keep materialization and buffer alive together.

    GDS is explicitly requested with nogds=False; upstream may fall back.
    Caller owns device synchronization and consumes tensors inside the context.
    """
    from fastsafetensors import SafeTensorsFileLoader,SingleGroup
    with materialized(fetch,descriptor_digest,fetch_range=fetch_range,max_output=max_output) as root:
        files=sorted(str(p) for p in root.glob("*.safetensors"))
        if not files:raise ValueError("no safetensors files")
        loader=SafeTensorsFileLoader(SingleGroup(),device= device,nogds=nogds)
        try:
            loader.add_filenames({0:files})
            buffer=loader.copy_files_to_device()
            try:yield buffer
            finally:buffer.close()
        finally:loader.close()


def tensorizer_load(module,fetch,descriptor_digest,filename,device,*,fetch_range=None,max_output=64*1024**3):
    """Load an explicitly published Tensorizer derivative into a caller-built module.

    Verify the externally pinned descriptor and file bytes before upstream decode.
    This is a local verified load, not unverified remote streaming.
    """
    from tensorizer import TensorDeserializer
    filename=name(filename)
    if not filename.endswith(".tensors"):raise ValueError("Tensorizer derivative required")
    with materialized(fetch,descriptor_digest,fetch_range=fetch_range,max_output=max_output) as root:
        with TensorDeserializer(str(root/filename),device=device,verify_hash=True) as reader:
            reader.load_into_module(module)
    return module


def transformers_load(model_class,fetch,descriptor_digest,*,fetch_range=None,max_output=64*1024**3,**kwargs):
    """Load stock Transformers class from verified original files."""
    if kwargs.get("trust_remote_code") or kwargs.get("device_map") or kwargs.get("offload_folder"):
        raise ValueError("only eager trusted local loading supported")
    with materialized(fetch,descriptor_digest,fetch_range=fetch_range,max_output=max_output) as root:
        return model_class.from_pretrained(root,local_files_only=True,**kwargs)

def peft_load(base,fetch,descriptor_digest,*,fetch_range=None,max_output=64*1024**3,**kwargs):
    """Load stock PEFT adapter onto the caller's independently pinned base."""
    if kwargs.get("device_map") or kwargs.get("offload_folder"):
        raise ValueError("only eager local adapter loading supported")
    from peft import PeftModel
    with materialized(fetch,descriptor_digest,fetch_range=fetch_range,max_output=max_output) as root:
        return PeftModel.from_pretrained(base,root,local_files_only=True,**kwargs)

@contextmanager
def canonical_endpoint(snapshots, access_token):
    """Loopback-only stock HF resolve surface for explicitly pinned archives.

    Each mapping key is (repo_id, revision); value is (authorized fetch, SHA256)
    or (authorized fetch, SHA256, authorized range callback).
    The caller owns the short-lived local token. No upstream credentials are
    forwarded to clients, and no moving revisions or remote-code loading.
    """
    import hmac
    import http.server
    import threading
    from contextlib import ExitStack
    from urllib.parse import urlsplit,unquote
    if not access_token or len(access_token)<32:raise ValueError("local token must be unguessable")
    with ExitStack() as stack:
        files={}
        for (repo,revision),source in snapshots.items():
            if len(source)==2:fetch,pin=source;fetch_range=None
            elif len(source)==3:fetch,pin,fetch_range=source
            else:raise ValueError("snapshot descriptor")
            if not re.fullmatch(r"[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+",repo) or not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}",revision):
                raise ValueError("explicit repository revision required")
            root=stack.enter_context(materialized(fetch,pin,fetch_range=fetch_range))
            for item in root.iterdir():
                files[f"/{repo}/resolve/{revision}/{item.name}"]=(item,sha(item),revision)
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self,*args):pass
            def do_HEAD(self):self.resolve(False)
            def do_GET(self):self.resolve(True)
            def resolve(self,body):
                supplied=self.headers.get("Authorization","")
                if not hmac.compare_digest(supplied,"Bearer "+access_token):
                    self.send_error(401);return
                entry=files.get(unquote(urlsplit(self.path).path))
                if not entry:
                    self.send_response(404);self.send_header("X-Error-Code","EntryNotFound");self.send_header("Content-Length","0");self.end_headers();return
                path,etag,revision=entry;size=path.stat().st_size
                start,end=0,size-1
                r=self.headers.get("Range") if body else None
                if r:
                    match=re.fullmatch(r"bytes=([0-9]+)-([0-9]*)",r)
                    if not match:
                        self.send_error(416);return
                    start=int(match[1]);end=min(end,int(match[2])) if match[2] else end
                    if start>end:
                        self.send_error(416);return
                self.send_response(206 if r else 200)
                self.send_header("Content-Length",str(end-start+1))
                self.send_header("Content-Type","application/octet-stream")
                self.send_header("ETag",'"'+etag+'"')
                self.send_header("X-Repo-Commit",revision)
                self.send_header("Accept-Ranges","bytes")
                if r:self.send_header("Content-Range",f"bytes {start}-{end}/{size}")
                self.end_headers()
                if body:
                    with path.open("rb") as f:
                        f.seek(start);remaining=end-start+1
                        while remaining:
                            chunk=f.read(min(1024*1024,remaining))
                            if not chunk:break
                            self.wfile.write(chunk);remaining-=len(chunk)
        server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
        thread=threading.Thread(target=server.serve_forever,daemon=True);thread.start()
        try:yield f"http://127.0.0.1:{server.server_port}"
        finally:server.shutdown();server.server_close();thread.join()

if __name__=="__main__":
    import argparse,os
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--endpoint",required=True)
    parser.add_argument("--snapshot",action="append",nargs=3,metavar=("REPO","REVISION","ARCHIVE_SHA256"),required=True)
    parser.add_argument("--direct-ranges",action="store_true",help="Use exact pinned direct Hub ranges; redirects rejected")
    args=parser.parse_args()
    # Explicit upstream origin, exact pins, credentials only from environment.
    upstream=os.environ["HUB_TOKEN"];local=os.environ["LOCAL_HF_TOKEN"]
    snapshots={}
    for repo,revision,pin in args.snapshot:
        if (repo,revision) in snapshots:raise ValueError("duplicate snapshot")
        fetch=hub_fetch(repo,revision,args.endpoint,upstream)
        snapshots[(repo,revision)]=(fetch,pin,hub_range_fetch(repo,revision,args.endpoint,upstream)) if args.direct_ranges else (fetch,pin)
    with canonical_endpoint(snapshots,local) as url:
        print(url,flush=True)
        try:
            import threading
            threading.Event().wait()
        except KeyboardInterrupt:pass

