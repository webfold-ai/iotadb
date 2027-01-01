"""Exercise real Git HTTP pack negotiation behind both product gateways."""
import http.server
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import threading
import urllib.parse

class Git(http.server.BaseHTTPRequestHandler):
    def log_message(self,*args):
        pass

    def do_GET(self):
        u=urllib.parse.urlsplit(self.path)
        write="git-receive-pack" in self.path
        if self.headers["Authorization"]!="Bearer "+("writer" if write else "reader")+"-fixture":
            return self.send_error(403)
        size=int(self.headers.get("Content-Length",0))
        env=dict(os.environ,GIT_PROJECT_ROOT=str(self.server.root),GIT_HTTP_EXPORT_ALL="1",
                 REMOTE_USER="fixture",REMOTE_ADDR="127.0.0.1",REQUEST_METHOD=self.command,
                 PATH_INFO=u.path,QUERY_STRING=u.query,CONTENT_LENGTH=str(size),
                 CONTENT_TYPE=self.headers.get("Content-Type",""),
                 HTTP_GIT_PROTOCOL=self.headers.get("Git-Protocol",""))
        result=subprocess.run(["git","http-backend"],env=env,input=self.rfile.read(size),
                              stdout=subprocess.PIPE,check=True).stdout
        headers,body=result.split(b"\r\n\r\n",1)
        self.send_response(200)
        for pair in headers.decode().splitlines():
            key,value=pair.split(":",1)
            self.send_header(key,value.strip())
        self.end_headers()
        self.wfile.write(body)
    do_POST=do_GET

with tempfile.TemporaryDirectory() as tmp,http.server.ThreadingHTTPServer(("127.0.0.1",0),Git) as srv:
    srv.root=Path(tmp)
    threading.Thread(target=srv.serve_forever,daemon=True).start()
    for kind,product in [("model","CARETAKER_HUB"),("dataset","NEXUS_HUB")]:
        sub=("datasets/" if kind=="dataset" else "")+"demo/large.git"
        bare=srv.root/sub
        token=secrets.token_hex(32)
        def git(*args,cwd=srv.root,key=token,ok=True):
            env=dict(os.environ,NO_PROXY="127.0.0.1",GIT_TERMINAL_PROMPT="0",
                     GIT_CONFIG_COUNT="1",GIT_CONFIG_KEY_0="http.extraHeader",
                     GIT_CONFIG_VALUE_0="Authorization: Bearer "+key)
            p=subprocess.run(["git","-c","user.email=local@example.invalid","-c","user.name=Test",
                              *args],cwd=cwd,env=env,capture_output=True,timeout=25)
            assert (p.returncode==0)==ok,p.stderr
            return p.stdout
        git("init","--bare","-b","main",str(bare))
        local=srv.root/kind
        git("init","-b","main",str(local))
        (local/"card").write_bytes(secrets.token_bytes(8192))
        git("add","card",cwd=local)
        git("commit","-m","first",cwd=local)
        git("tag","v1",cwd=local)
        env=dict(os.environ,SOURCE=os.environ[product],KIND=kind,CLIENT=token,READER="r",WRITER="w",
                 ORIGIN="http://127.0.0.1",BLOB="http://127.0.0.1",
                 GIT_FIXTURE=f"http://127.0.0.1:{srv.server_port}")
        p=subprocess.Popen(["node","tests/native-product.mjs"],env=env,stdin=subprocess.PIPE,
                           stdout=subprocess.PIPE,text=True)
        try:
            url=p.stdout.readline().strip()+"/"+sub
            git("ls-remote",url,ok=False,key="wrong")
            git("push",url,"main","refs/tags/v1",cwd=local)
            clone=srv.root/(kind+"-clone")
            git("clone",url,str(clone))
            assert (clone/"card").read_bytes()==(local/"card").read_bytes()
            git("switch","-c","work",cwd=local)
            git("commit","--allow-empty","-m","more",cwd=local)
            git("push",url,"work",cwd=local)
            git("fetch","origin",cwd=clone)
            assert git("rev-parse","origin/work",cwd=clone)==git("rev-parse","HEAD",cwd=local)
            assert git("tag",cwd=clone)==b"v1\n"
            git("fsck","--strict",cwd=clone)
            print("PASS",kind,"Git clone, push, branch, tag, fetch, integrity and invalid credential denial")
        finally:
            p.stdin.close()
            p.wait(timeout=10)
    srv.shutdown()
