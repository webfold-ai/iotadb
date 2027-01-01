#!/usr/bin/env python3
"""Train one tiny LoRA step and use real Transformers/PEFT Hub push/load APIs.

Requires torch CPU, transformers, peft and a stock compatible huggingface_hub.
No downloads from public Hub, no user data, and no patching client APIs.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time

def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1",0));return s.getsockname()[1]

def main(binary, tmp):
    ports=[port() for _ in range(4)]
    origin=f"http://127.0.0.1:{ports[0]}"
    env=dict(os.environ,IOTADB_BIND="127.0.0.1",IOTADB_DATA_DIR=str(tmp/"data"),
        IOTADB_LAKE_DIR=str(tmp/"lake"),IOTADB_KLEIS_DIR=str(tmp/"keys"),IOTADB_AUTH_TENANT="tenant",
        IOTADB_BLOB_PORT=str(ports[3]),IOTADB_HUB_ORIGIN=origin,
        IOTADB_HUB_BLOB_ORIGIN=f"http://127.0.0.1:{ports[3]}")
    env.pop("IOTADB_ALLOW_UNAUTHENTICATED",None);env.pop("IOTADB_EPHEMERAL",None)
    def mint(name,scope,repo):
        path=tmp/name
        subprocess.run([str(binary.with_name("iotadb-mint-key")),str(tmp/"keys"),"tenant",name,str(path),scope,repo],check=True,stdout=subprocess.DEVNULL)
        return path.read_text().strip()
    base_writer=mint("base-writer","--model-write","demo/base")
    adapter_writer=mint("adapter-writer","--model-write","demo/adapter")
    # PEFT load here uses pinned local base separately, preserving per-repo read scopes.
    base_reader=mint("base-reader","--model-read","demo/base")
    adapter_reader=mint("adapter-reader","--model-read","demo/adapter")
    child=subprocess.Popen([str(binary),*map(str,ports[:3])],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    try:
        for _ in range(200):
            try:
                with socket.create_connection(("127.0.0.1",ports[3]),timeout=.1): break
            except OSError:
                if child.poll() is not None: raise RuntimeError("server exited")
                time.sleep(.05)
        else: raise RuntimeError("server not ready")
        # HF_ENDPOINT must be set before importing stock clients.
        os.environ.update(HF_ENDPOINT=origin,HF_HOME=str(tmp/"hf"),HF_HUB_DISABLE_XET="1",
                          HF_HUB_DISABLE_TELEMETRY="1",HF_HUB_DISABLE_IMPLICIT_TOKEN="1")
        for key in list(os.environ):
            if key.lower().endswith("_proxy"):os.environ.pop(key)
        import torch, transformers, peft, huggingface_hub
        from transformers import BertConfig, BertForSequenceClassification
        from peft import LoraConfig, get_peft_model, PeftModel
        from huggingface_hub import HfApi
        torch.manual_seed(7);torch.set_num_threads(1)
        cfg=BertConfig(vocab_size=32,hidden_size=16,num_hidden_layers=1,num_attention_heads=2,
                       intermediate_size=32,num_labels=2,max_position_embeddings=32)
        model=BertForSequenceClassification(cfg).eval()
        input_ids=torch.tensor([[1,2,3,4],[5,6,7,8]])
        mask=torch.ones_like(input_ids)
        ref=model(input_ids,attention_mask=mask).logits.detach()
        start=time.monotonic()
        base=model.push_to_hub("demo/base",private=True,token=base_writer,safe_serialization=True)
        base_ms=(time.monotonic()-start)*1000
        base_rev=HfApi(endpoint=origin,token=base_reader).model_info("demo/base").sha
        loaded=BertForSequenceClassification.from_pretrained("demo/base",revision=base_rev,token=base_reader).eval()
        assert torch.equal(ref,loaded(input_ids,attention_mask=mask).logits.detach())
        lora=get_peft_model(loaded,LoraConfig(task_type="SEQ_CLS",r=2,lora_alpha=4,target_modules=["query","value"],lora_dropout=0))
        lora.train()
        optimizer=torch.optim.SGD((p for p in lora.parameters() if p.requires_grad),lr=0.1)
        loss=lora(input_ids,attention_mask=mask,labels=torch.tensor([0,1])).loss
        loss.backward();optimizer.step();optimizer.zero_grad()
        lora.eval()
        expected=lora(input_ids,attention_mask=mask).logits.detach()
        start=time.monotonic()
        lora.push_to_hub("demo/adapter",private=True,token=adapter_writer,safe_serialization=True)
        adapter_ms=(time.monotonic()-start)*1000
        adapter_rev=HfApi(endpoint=origin,token=adapter_reader).model_info("demo/adapter").sha
        fresh=BertForSequenceClassification.from_pretrained("demo/base",revision=base_rev,token=base_reader)
        restored=PeftModel.from_pretrained(fresh,"demo/adapter",revision=adapter_rev,token=adapter_reader).eval()
        actual=restored(input_ids,attention_mask=mask).logits.detach()
        torch.testing.assert_close(actual,expected,rtol=0,atol=0)
        print(json.dumps({"torch":torch.__version__,"transformers":transformers.__version__,
                          "peft":peft.__version__,"hub":huggingface_hub.__version__,
                          "base_revision":base_rev,"adapter_revision":adapter_rev,
                          "base_push_ms":round(base_ms,2),"adapter_push_ms":round(adapter_ms,2),
                          "train_loss":float(loss.detach()),"logits_sha256":hashlib.sha256(actual.numpy().tobytes()).hexdigest()}))
        print("PASS actual Transformers push/load, tiny PEFT training step, adapter push/load, exact logits")
    finally:
        child.kill();child.wait()
if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__);parser.add_argument("binary",type=Path)
    args=parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp: main(args.binary.resolve(),Path(tmp))
