"""Differential frame corpus. Uses system liblz4 to encode and the shipped Wasm to decode."""
import base64
import ctypes as c
from ctypes.util import find_library
import hashlib
import json
from pathlib import Path
import subprocess

lib = c.CDLL(find_library("lz4") or "liblz4.so.1")
size = c.c_size_t
ptr = c.c_void_p
lib.LZ4F_compressFrameBound.argtypes = [size, ptr]
lib.LZ4F_compressFrameBound.restype = size
lib.LZ4F_compressFrame.argtypes = [ptr, size, ptr, size, ptr]
lib.LZ4F_compressFrame.restype = size
lib.LZ4F_isError.argtypes = [size]
lib.LZ4F_isError.restype = c.c_uint
lib.LZ4_versionString.restype = c.c_char_p


def encode(data):
    cap = lib.LZ4F_compressFrameBound(len(data), None)
    out = c.create_string_buffer(cap)
    n = lib.LZ4F_compressFrame(out, cap, data, len(data), None)
    if lib.LZ4F_isError(n):
        raise RuntimeError("liblz4 frame encoder failed")
    return base64.b64encode(out.raw[:n]).decode()


def frames():
    for n in [1, 4, 14, 15, 16, 18, 19, 270, 4095, 8192, 65535, 65536, 65537, 131071, 131072]:
        for raw in (b"A" * n, (bytes(range(251)) * (1+n//251))[:n],
                    hashlib.shake_256(b"wire").digest(n)):
            for op in (3, 4):
                data = raw if op == 3 else b"".join(raw[i::4] for i in range(4))
                yield [op, n, encode(data), hashlib.sha256(raw).hexdigest()]


driver = """
const fs=require('node:fs'), assert=require('node:assert/strict'), crypto=require('node:crypto');
const wasm=fs.readFileSync('build/iotadb_lorelake_edge.wasm');
const x=new WebAssembly.Instance(new WebAssembly.Module(wasm),{}).exports;
const digest=b=>crypto.createHash('sha256').update(b).digest('hex');
let accepted=0,rejected=0;
for(const [op,n,s,expected] of JSON.parse(fs.readFileSync(0,'utf8'))){
  const wire=Buffer.from(s,'base64');
  function decode(bytes,size){
    const p=x.input_buffer(bytes.length);
    new Uint8Array(x.memory.buffer,p,bytes.length).set(bytes);
    return x.xet_op(op,size);
  }
  assert.equal(decode(wire,n),n);
  assert.equal(digest(new Uint8Array(x.memory.buffer,x.xet_output(),n)),expected);
  accepted++;
  for (const [bad,len] of [[wire,n+1],[wire,n-1],[wire.subarray(0,-1),n],
      [wire.subarray(0,-4),n],[Buffer.concat([wire,Buffer.of(0)]),n]]){
    assert.equal(decode(bad,len),0);
    rejected++;
  }
}
console.log(JSON.stringify({accepted,rejected,wasm:digest(wasm)}));
"""
result = subprocess.run(["node", "-e", driver], input=json.dumps(list(frames())), text=True,
                        cwd=Path(__file__).resolve().parents[1], stdout=subprocess.PIPE, check=True)
print(json.dumps(dict(libLZ4=lib.LZ4_versionString().decode(), **json.loads(result.stdout))))
