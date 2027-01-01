"""Consumer adapters with actual native destination/source and mocked service edges."""
import importlib.util, pathlib, tempfile, json, hashlib, threading, http.server, argparse
import pyarrow as pa
import pyarrow.parquet as pq

def load(n,p):
 s=importlib.util.spec_from_file_location(n,p);m=importlib.util.module_from_spec(s);s.loader.exec_module(m);return m
parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument("binary",type=pathlib.Path)
parser.add_argument("--telos-export",type=pathlib.Path,required=True)
parser.add_argument("--nexus-import",type=pathlib.Path,required=True)
args=parser.parse_args()
t=load("native",pathlib.Path(__file__).with_name("test-funes-export.py"))
telos=load("telos_export",args.telos_export)
nexus=load("nexus_import",args.nexus_import)
artifact=b"\x00\xffverified binary"
class Handler(http.server.BaseHTTPRequestHandler):
 def send(self,body,status=200):
  self.send_response(status);self.send_header("Content-Length",str(len(body)));self.end_headers();self.wfile.write(body)
 def do_GET(self):
  assert self.headers["Authorization"]=="Bearer telos-test"
  if self.path=="/v1/artifacts/id/versions":
   self.send(json.dumps({"versions":[{"id":"version","artifactId":"id","manifestDigest":"fixture",
     "files":[{"path":"file.bin","sha256":hashlib.sha256(artifact).hexdigest(),"size":len(artifact)}]}]}).encode())
  elif self.path=="/v1/artifacts/id/versions/version/raw?path=file.bin":
   self.send(artifact)
  else:self.send(b"",404)
 def do_POST(self):
  assert self.headers["Authorization"]=="Bearer nexus-test"
  assert self.path=="/api/nx/datasets/imported/import?targetUnitId=unit-a"
  payload=json.loads(self.rfile.read(int(self.headers["Content-Length"])))
  assert payload["csv"].splitlines()==['"id","text"','1,"yes"','2,"no"']
  assert "#sha256=" in payload["sourceUri"]
  self.send(b'{"accepted":true}')
 def log_message(self,*args):pass
with tempfile.TemporaryDirectory() as tmp:
 root=pathlib.Path(tmp);child,hub=t.start(str(args.binary.resolve()),root,True)
 srv=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
 threading.Thread(target=srv.serve_forever,daemon=True).start()
 mock=f"http://127.0.0.1:{srv.server_port}"
 try:
  receipt=telos.export(mock,"telos-test","id","version",hub,"test","demo/artifact")
  from huggingface_hub import hf_hub_download
  restored=pathlib.Path(hf_hub_download("demo/artifact","artifact/file.bin",repo_type="dataset",
   revision=receipt["revision"],endpoint=hub,token=False,cache_dir=root/"cache")).read_bytes()
  assert restored==artifact
  file=root/"table.parquet";pq.write_table(pa.table({"id":[1,2],"text":["yes","no"]}),file)
  content=file.read_bytes();r=t.exporter.publish_files(t.exporter.Store(hub,None,"demo/table"),[("data/train.parquet",content)],True,incremental=True)
  assert nexus.import_dataset(hub,mock,"demo/table",r["revision"],"data/train.parquet",hashlib.sha256(content).hexdigest(),
   "imported","test","MIT","test","nexus-test","unit-a")=={"accepted":True}
  print("PASS Telos verified binary export -> live native Hub -> stock file download; live native Parquet -> Nexus managed import request fixture")
 finally:
  srv.shutdown();srv.server_close();child.kill();child.wait()
