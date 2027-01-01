import importlib.util
from pathlib import Path
import unittest
spec=importlib.util.spec_from_file_location("billing",Path(__file__).with_name("cloudflare-workload-billing.py"))
b=importlib.util.module_from_spec(spec);spec.loader.exec_module(b)
class Tests(unittest.TestCase):
    def test_overlap(self):
        run=dict(name="a",start="2026-12-31T00:00:00Z",end="2026-12-31T00:02:00Z",bucket="shared",exclusive_resources=True,successful=1)
        b.validate([run])
        with self.assertRaises(ValueError): b.validate([run,dict(run,name="b")])
        b.validate([run,dict(run,name="b",start=run["end"],end="2026-12-31T00:03:00Z")])
    def test_no_zero_inferred(self):
        got=b.attribute(dict(name="a",successful=1),{},{"r2_class_a":"0.0000045"})
        self.assertIsNone(got["metrics"]["r2_class_a"])
        self.assertIn("r2_class_a",got["unpriced_or_missing"])
    def test_price(self):
        rows={"r2OperationsAdaptiveGroups":[{"dimensions":{"actionType":"PutObject"},"sum":{"requests":9}},{"dimensions":{"actionType":"GetObject"},"sum":{"requests":30}}]}
        got=b.attribute(dict(name="a",successful=3),rows,{"r2_class_a":"0.0000045","r2_class_b":"0.00000036"})
        self.assertEqual(got["priced_subtotal_usd"],"0.00005130")
        self.assertEqual(got["priced_subtotal_per_million_successes_usd"],"17.10000000")
if __name__=="__main__":unittest.main()
