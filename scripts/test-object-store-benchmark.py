"""Test benchmark driver against a loopback fixture, not a real store."""
import http.server
import importlib.util
from pathlib import Path
import threading
import os
import tempfile
import unittest
spec=importlib.util.spec_from_file_location("bench",Path(__file__).with_name("bench-object-store.py"))
bench=importlib.util.module_from_spec(spec);spec.loader.exec_module(bench)
class Test(unittest.TestCase):
    def test_driver(self):
        data={};bad=[False]
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self,*args):pass
            def do_PUT(self):
                data[self.path]=self.rfile.read(int(self.headers["Content-Length"]))
                self.send_response(200);self.end_headers()
            def do_GET(self):
                self.send_response(200);self.end_headers()
                self.wfile.write(b"bad" if bad[0] else data[self.path])
        server=http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
        t=threading.Thread(target=server.serve_forever,daemon=True);t.start()
        try:
            endpoint=f"http://127.0.0.1:{server.server_port}/bench"
            r=bench.workload(endpoint,[b"a",b"a",b"b"],2,"test")
            self.assertEqual(len(data),3)
            with tempfile.TemporaryDirectory() as tmp:
                Path(tmp,"x").write_bytes(b"data")
                tracked=bench.measured(endpoint,[b"x"],1,"metrics",None,os.getpid(),Path(tmp))
                self.assertEqual(tracked["disk"]["after"]["logical_bytes"],4)
                self.assertGreater(tracked["process_tree"]["peak_pss_kib"],0)
            for phase in r.values():self.assertEqual((phase["requests"],phase["payload_bytes"]),(3,3))
            bad[0]=True
            with self.assertRaises(ValueError):bench.workload(endpoint,[b"a"],1,"bad")
            with self.assertRaises(Exception):bench.endpoint("https://example.com/bucket")
        finally:server.shutdown();server.server_close();t.join()
if __name__=="__main__":unittest.main()
