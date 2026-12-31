#!/usr/bin/env python3
"""Native sequential durable PUT baseline versus bounded dataset sharding."""
import importlib.util, tempfile, pathlib, json, sys, time
p=pathlib.Path(__file__).with_name("test-funes-export.py")
spec=importlib.util.spec_from_file_location("tester",p)
t=importlib.util.module_from_spec(spec);spec.loader.exec_module(t)
binary=str(pathlib.Path(sys.argv[1]).resolve())
for n in (100,1000):
  for mode in ("per-file","sharded"):
    with tempfile.TemporaryDirectory() as tmp:
      root=pathlib.Path(tmp)
      src=root/"input";src.mkdir()
      # Identical synthetic sessions and logical data, no actual session logs.
      for i in range(n):
        (src/f"{i:05}.json").write_text(json.dumps({"schema_version":"ATIF-v1.7","session_id":str(i),"agent":{"name":"synthetic"},"steps":[{"message":"x"*160}]}))
      child,origin=t.start(binary,root,True)
      try:
        store=t.exporter.Store(origin,None,"bench/memory")
        started=time.perf_counter()
        if mode=="per-file":
          for path in sorted(src.glob("*.json")):
            store.put("raw/"+path.name,path.read_bytes())
          # An equivalent last publication pointer is not included: conservative baseline.
        else:t.exporter.publish(store,src,True)
        elapsed=time.perf_counter()-started
        print(json.dumps({"sessions":n,"mode":mode,"puts":store.puts,"gets":store.gets,"upload_bytes":store.uploaded_bytes,"elapsed_ms":round(elapsed*1000,2),"lake_bytes":sum(x.stat().st_size for x in (root/"lake").rglob("*") if x.is_file())}),flush=True)
      finally:
        child.kill();child.wait()
