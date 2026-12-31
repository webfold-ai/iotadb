// Loopback harness. The product authority is a fixture. Lorelake and LFS are real.
import {Miniflare,Response} from "miniflare";
import {createHash} from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import assert from "node:assert/strict";

const {SOURCE,ORIGIN,BLOB,READER,WRITER,CLIENT,KIND}=process.env;
const root=path.resolve(import.meta.dirname,"..");
const hash=createHash("sha256").update(CLIENT).digest("hex");
const entry={id:"demo/large",native:true,dataset:"large",workspace:"one",head:"v1",manifest:"sha256:"+"a".repeat(64)};
if(KIND==="model" && !process.env.MIRROR) entry.nativeKind="model";
if(process.env.MIRROR) entry.upstream="1".repeat(40);
const text=data=>({type:"text",value:JSON.stringify(data)});
const config={name:"gateway",compatibilityDate:"2026-12-15",
  manifest:{mainModule:"worker.mjs",modulesRoot:root,modules:{
    "worker.mjs":{type:"esm",contents:fs.readFileSync(SOURCE,"utf8")},
    "gateway.mjs":{type:"esm",contents:fs.readFileSync(path.join(root,"gateway.mjs"),"utf8")}}},
  env:{XET_NATIVE_KIND:{type:"text",value:KIND},XET_KEY:{type:"text",value:"x".repeat(32)},XET_ORIGIN:{type:"text",value:process.env.XET||""},
    XET_ISSUER:{type:"fetcher",handler:async req=>{
      const r=await fetch(process.env.XET+new URL(req.url).pathname,
        {method:"POST",headers:{authorization:req.headers.get("authorization")}});
      return new Response(await r.text(),{status:r.status});
    }},MIRROR_KEY:{type:"text",value:"m".repeat(32)},MIRROR:{type:"fetcher",handler:async req=>{
        const r=await fetch(process.env.MIRROR+new URL(req.url).pathname,
          {method:"POST",headers:{authorization:req.headers.get("authorization")}});
        return new Response(await r.text(),{status:r.status});
    }},PUBLICATIONS:text([entry]),BLOB_ORIGIN:{type:"text",value:BLOB},
    MODEL_GRANTS:text({"demo/large@native":[hash]}),
    NATIVE_GRANTS:text({"demo/large":{reader:READER,writers:{[hash]:WRITER}}}),
    [KIND==="model"?"FREIGHTER":"NEXUS"]:{type:"fetcher",handler:async req=>{
      if(req.headers.get("authorization")!=="Bearer "+CLIENT)return new Response(null,{status:403});
      return KIND==="model"?new Response(null,{headers:{"docker-content-digest":entry.manifest}}):Response.json({...entry,access:req.url.endsWith("?write=1")?"write":"read"});
    }},
    NATIVE_HUB:{type:"fetcher",handler:async req=>{
      const u=new URL(req.url);
      const headers=Object.fromEntries(req.headers);
      const body=req.body?await req.arrayBuffer():null;
      const download=u.pathname.endsWith("/batch") && JSON.parse(new TextDecoder().decode(body)).operation==="download";
      assert.equal(headers.authorization,"Bearer "+(req.method==="POST"&&!download?WRITER:READER));
      delete headers.host;
      const r=await fetch(ORIGIN+u.pathname+u.search,{method:req.method,headers,redirect:"manual",
        body});
      return new Response(r.body?await r.arrayBuffer():null,{status:r.status,headers:Object.fromEntries(r.headers)});
    }}}};
if(process.env.GIT_FIXTURE){
  const gitReader="reader-fixture",gitWriter="writer-fixture";
  config.env.GIT_GRANTS=text({"demo/large":{reader:gitReader,writers:{[hash]:gitWriter}}});
  config.env.GIT_TRANSPORT={type:"fetcher",handler:async req=>{
    const u=new URL(req.url);
    const write=u.href.includes("git-receive-pack");
    assert.equal(req.headers.get("authorization"),"Bearer "+(write?gitWriter:gitReader));
    const r=await fetch(process.env.GIT_FIXTURE+u.pathname+u.search,{method:req.method,
      headers:req.headers,body:req.body?await req.arrayBuffer():null,redirect:"manual"});
    return new Response(await r.arrayBuffer(),{status:r.status,headers:Object.fromEntries(r.headers)});
  }};
}
const mf=new Miniflare({workers:[{config}],enableDevRegistry:false,telemetry:{enabled:false}});
console.log((await mf.ready).origin);
process.stdin.resume();
process.stdin.on("end",async()=>{await mf.dispose();process.exit()});
