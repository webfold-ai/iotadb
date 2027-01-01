"""Seeded bit-exact properties for the independent research CPU codecs."""
import importlib.util
import json
from pathlib import Path
import random
import struct
import unittest
spec=importlib.util.spec_from_file_location("entropy",Path(__file__).with_name("checkpoint-entropy.py"))
e=importlib.util.module_from_spec(spec);spec.loader.exec_module(e)

def header(blob):return json.loads(blob[4:4+struct.unpack_from("<I",blob)[0]])
class Test(unittest.TestCase):
    def test_words_and_frozen_books(self):
        rng=random.Random(42)
        for kind,(w,ex,m) in e.FORMATS.items():
            sign=1<<(w-1);mask=(1<<w)-1
            # Include every category of IEEE bits, not float arithmetic.
            special=[0,sign,mask,((1<<ex)-1)<<m,sign|(((1<<ex)-1)<<m)|1]
            base=e.word_bytes(special+[rng.getrandbits(w) for _ in range(101)],kind)
            target=e.word_bytes(list(reversed(e.words(base,kind))),kind)
            setup=json.loads(e.canonical(e.neural_setup(base,kind)))
            n=e.encode_neural(target,setup);u=e.encode_ul(target,base,kind)
            self.assertEqual(e.restore(n,e.digest(n),e.digest(target),setup=setup),target)
            self.assertEqual(e.restore(u,e.digest(u),e.digest(target),reference=base),target)
            # Dense correlated exponent pairs + bounded training step.
            values=[(((1<<(ex-1))-1+(i%2))<<m)|rng.getrandbits(m) for i in range(40000)]
            base=e.word_bytes(values,kind)
            target=e.word_bytes([v+(i%5==0) for i,v in enumerate(values)],kind)
            setup=json.loads(e.canonical(e.neural_setup(base,kind)))
            n=e.encode_neural(target,setup);u=e.encode_ul(target,base,kind)
            self.assertTrue(any(f["mode"]=="neural" for f in header(n)["frames"]))
            self.assertTrue(any(f["mode"]=="ul" for f in header(u)["frames"]))
            self.assertEqual(e.restore(n,e.digest(n),e.digest(target),setup=setup),target)
            self.assertEqual(e.restore(u,e.digest(u),e.digest(target),reference=base),target)
            wrong=bytes([n[-1]^1]);corrupt=n[:-1]+wrong
            for blob,pin,opts in [(corrupt,e.digest(n),{"setup":setup}),
                                  (n,e.digest(n),{"setup":setup,"budget":1}),
                                  (u,e.digest(u),{"reference":target})]:
                with self.assertRaises(ValueError):e.restore(blob,pin,e.digest(target),**opts)
            for _ in range(5000):
                x=rng.getrandbits(w)
                self.assertEqual(e.unordered(e.ordered(x,w),w),x)
    def test_prefix_rejection(self):
        with self.assertRaises(ValueError):e.Book({0:1,1:1,2:1})
        with self.assertRaises(ValueError):e.Reader(b"\x01",1)
        with self.assertRaises(ValueError):e.Reader(b"",1)
if __name__=="__main__":unittest.main()
