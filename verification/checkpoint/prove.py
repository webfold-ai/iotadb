#!/usr/bin/env python3
"""Discharge independent SMT formulas through the installed libz3, no Python package.

This verifies bitvector/integer contracts, not extraction from the Python/Rust body,
entropy coding, SHA collision resistance, or filesystem durability.
"""
import ctypes
import ctypes.util
import json

def solve(formula):
    lib=ctypes.CDLL(ctypes.util.find_library("z3") or "libz3.so.4")
    for name,args,ret in [
        ("Z3_mk_config",[],ctypes.c_void_p),
        ("Z3_mk_context",[ctypes.c_void_p],ctypes.c_void_p),
        ("Z3_del_config",[ctypes.c_void_p],None),
        ("Z3_del_context",[ctypes.c_void_p],None),
        ("Z3_eval_smtlib2_string",[ctypes.c_void_p,ctypes.c_char_p],ctypes.c_char_p)]:
        f=getattr(lib,name);f.argtypes=args;f.restype=ret
    cfg=lib.Z3_mk_config();ctx=lib.Z3_mk_context(cfg);lib.Z3_del_config(cfg)
    try:return lib.Z3_eval_smtlib2_string(ctx,formula.encode()).decode().strip()
    finally:lib.Z3_del_context(ctx)

def word_laws(w,e,m):
    high=w-1
    defs=f"""
(set-logic QF_BV)
(declare-fun x () (_ BitVec {w}))
(declare-fun y () (_ BitVec {w}))
(define-fun ord ((v (_ BitVec {w}))) (_ BitVec {w})
 (ite (= ((_ extract {high} {high}) v) #b1) (bvnot v) (bvxor v (_ bv{1<<high} {w}))))
(define-fun inv ((v (_ BitVec {w}))) (_ BitVec {w})
 (ite (= ((_ extract {high} {high}) v) #b1) (bvxor v (_ bv{1<<high} {w})) (bvnot v)))
"""
    return {
        f"order_inverse_{w}":defs+"(assert (not (= (inv (ord x)) x))) (check-sat)",
        f"order_forward_{w}":defs+"(assert (not (= (ord (inv x)) x))) (check-sat)",
        f"residual_exact_{w}":defs+f"""(define-fun d () (_ BitVec {w+1})
 (bvsub ((_ zero_extend 1) (ord y)) ((_ zero_extend 1) (ord x))))
(assert (not (= (inv ((_ extract {high} 0) (bvadd ((_ zero_extend 1) (ord x)) d))) y)))
(check-sat)""",
        f"exponent_recombine_{w}_{e}":defs+f"""
(assert (not (= (concat ((_ extract {high} {high}) x) (concat ((_ extract {m+e-1} {m}) x) ((_ extract {m-1} 0) x))) x)))
(check-sat)""",
        f"mutant_wrong_inverse_{w}":defs+"(assert (not (= (ord (ord x)) x))) (check-sat)",
    }

def main():
    laws={}
    for args in [(16,8,7),(16,5,10),(32,8,23)]:laws.update(word_laws(*args))
    laws["checked_extent"]= """
(set-logic QF_LIA)
(declare-fun size () Int)(declare-fun at () Int)(declare-fun len () Int)
(assert (and (<= 0 at) (<= at size) (<= size 67108864) (< 0 len) (<= len 262144) (<= (+ at len) size)))
(assert (not (and (< at (+ at len)) (<= (+ at len) size) (<= (+ at len) 67108864))))
(check-sat)"""
    laws["mutant_missing_extent"]=laws["checked_extent"].replace("(<= (+ at len) size)))","true))",1)
    result={}
    for name,f in laws.items():
        status=solve(f);expected="sat" if name.startswith("mutant") else "unsat"
        if status!=expected:raise AssertionError((name,status,expected))
        result[name]=status
    print(json.dumps(result,indent=2))
if __name__=="__main__":main()
