"""Run the committed SMT-LIB obligations via libz3, including two SAT controls."""
from ctypes import CDLL, c_void_p, c_char_p
from ctypes.util import find_library
from pathlib import Path

lib = CDLL(find_library("z3") or "libz3.so.4")
def bind(name, result, *arguments):
    fn = getattr(lib, name)
    fn.restype = result
    fn.argtypes = list(arguments)
    return fn

cfg = bind("Z3_mk_config", c_void_p)()
ctx = bind("Z3_mk_context", c_void_p, c_void_p)(cfg)
try:
    evaluate = bind("Z3_eval_smtlib2_string", c_char_p, c_void_p, c_char_p)
    results = evaluate(ctx, Path(__file__).with_name("artifact.smt2").read_bytes()).decode().split()
    expected = ["unsat"] * 3 + ["sat"] + ["unsat"] * 3 + ["sat"]
    if results != expected:
        raise SystemExit(f"expected {expected}, received {results}")
    print("6 counterexample queries UNSAT, 2 negative controls SAT")
finally:
    bind("Z3_del_context", None, c_void_p)(ctx)
    bind("Z3_del_config", None, c_void_p)(cfg)
