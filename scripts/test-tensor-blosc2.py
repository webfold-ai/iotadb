"""Execute with already installed upstream Blosc2, Safetensors and Torch."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
import torch
from safetensors.torch import save_file
spec=importlib.util.spec_from_file_location("archive",Path(__file__).with_name("tensor-archive.py"))
a=importlib.util.module_from_spec(spec);spec.loader.exec_module(a)
class Test(unittest.TestCase):
    def test_blosc2(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp);source=root/"weights.safetensors";folder=root/"packed"
            save_file({"weights":torch.zeros(2*1024*1024,dtype=torch.float32)},source)
            pin=a.pack(source,folder,encoding="blosc2")
            manifest=json.loads((folder/"manifest.json").read_bytes())
            self.assertEqual(manifest["version"],2)
            self.assertTrue(any(f["encoding"]=="blosc2" for f in manifest["frames"]))
            out=root/"restored";a.restore(folder,out,pin)
            self.assertEqual(source.read_bytes(),out.read_bytes())
            payload=folder/"payload.znn"
            with payload.open("r+b") as f:
                first=f.read(1);f.seek(0);f.write(bytes([first[0]^1]))
            with self.assertRaises(ValueError):a.restore(folder,root/"bad",pin)
            self.assertFalse((root/"bad").exists())
if __name__=="__main__":unittest.main()
