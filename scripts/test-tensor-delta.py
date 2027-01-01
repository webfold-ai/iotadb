"""Real upstream Xdelta executable correctness and negative controls."""
import hashlib
import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
spec=importlib.util.spec_from_file_location("delta",Path(__file__).with_name("tensor-delta.py"))
delta=importlib.util.module_from_spec(spec);spec.loader.exec_module(delta)
class Test(unittest.TestCase):
    def test_delta(self):
        exe=Path(os.environ["XDELTA3"]).resolve()
        with tempfile.TemporaryDirectory() as tmp:
            r=Path(tmp);base=r/"base";target=r/"target";folder=r/"delta";out=r/"out"
            old=hashlib.shake_256(b"fixture").digest(2*1024*1024)
            changed=old[:10000]+b"inserted"+old[10000:]
            base.write_bytes(old);target.write_bytes(changed)
            pin=delta.pack(base,target,folder,exe)
            delta.restore(base,folder,out,pin,exe)
            self.assertEqual(out.read_bytes(),changed)
            print("source",len(changed),"delta+manifest",sum(f.stat().st_size for f in folder.iterdir()))
            with self.assertRaises(FileExistsError):delta.restore(base,folder,out,pin,exe)
            for bad in ("wrong-manifest","wrong-base","wrong-delta","budget"):
                if bad=="wrong-base":base.write_bytes(b"wrong")
                if bad=="wrong-delta":
                    payload=(folder/"payload.vcdiff").read_bytes()
                    (folder/"payload.vcdiff").write_bytes(payload+b"x")
                with self.assertRaises(ValueError):
                    delta.restore(base,folder,r/bad,"0"*64 if bad=="wrong-manifest" else pin,exe,1 if bad=="budget" else delta.DEFAULT_LIMIT)
                self.assertFalse((r/bad).exists())
                base.write_bytes(old)
                if bad=="wrong-delta":(folder/"payload.vcdiff").write_bytes(payload)
            target.write_bytes(hashlib.shake_256(b"random other").digest(len(old)))
            with self.assertRaises(ValueError):delta.pack(base,target,r/"uneconomic",exe)
            self.assertFalse((r/"uneconomic").exists())
if __name__=="__main__":unittest.main()
