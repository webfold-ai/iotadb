import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";
import { spawn } from "node:child_process";
import http from "node:http";
const here=path.dirname(fileURLToPath(import.meta.url)),root=path.dirname(here);
const require=createRequire(path.resolve(process.env.MINIFLARE_ROOT||root,"package.json"));
const {Miniflare}=require("miniflare");
const wasm=fs.readFileSync(path.join(root,"build/iotadb_lorelake_edge.wasm"));
const x=new WebAssembly.Instance(new WebAssembly.Module(wasm),{}).exports,enc=new TextEncoder(),dec=new TextDecoder();
function digest(bytes){const p=x.input_buffer(bytes.length);new Uint8Array(x.memory.buffer,p,bytes.length).set(bytes);const ptr=x.chunk_digest();return dec.decode(new Uint8Array(x.memory.buffer,ptr,64));}
const tok="synthetic-operator-test-only-1234567890abcdef",body=s=>enc.encode(s);
const persist=fs.mkdtempSync(path.join(os.tmpdir(),"iotadb-lore-workerd-"));
let mf, checks=0;
function run(active=true){
 const config={name:"lorelake-edge",compatibilityDate:"2026-12-15",
  manifest:{mainModule:"worker.mjs",modulesRoot:root,modules:{"worker.mjs":{type:"esm",contents:fs.readFileSync(path.join(root,"worker.mjs"),"utf8")},"build/iotadb_lorelake_edge.wasm":{type:"wasm",contents:new Uint8Array(wasm)}}},
  env:{IOTADB_MODE:{type:"text",value:active?"single-bucket-v1":"disabled"},IOTADB_BUCKET:{type:"text",value:"lorelake"},IOTADB_OPERATOR_TOKEN:{type:"text",value:tok},CONTENT:{type:"r2",name:"lorelake-fixture"},COORDINATOR:{type:"durable-object",worker:"lorelake-edge",exportName:"LoreCoordinator"}},
  exports:{LoreCoordinator:{type:"durable-object",storage:"sqlite"}}
 };
 return new Miniflare({workers:[{config}],resourcePersistencePath:persist,enableDevRegistry:false,telemetry:{enabled:false}});
}
async function req(method,key,bytes,headers={},auth=tok){
 const opts={method,headers:{"authorization":auth?"Bearer "+auth:"",...headers}};
 if(bytes!==undefined)opts.body=bytes;
 return mf.dispatchFetch("http://localhost/lorelake"+(key?"/"+key:""),opts);
}
async function status(want,p){const r=await p;assert.equal(r.status,want,await r.clone().text());checks++;return r;}
const neq={"if-none-match":"*"};
function prepare(data,parents=[]){
 const ch=digest(body(data)),hash=digest(body(ch+"\n"+parents.join(""))),manifest=body(hash+"\t"+parents.join(",")+"\t"+body(data).length+"\t"+ch+"\t\n");
 return {ch,hash,manifest,data:body(data)};
}
async function put(v){
 await status(200,req("PUT","chunks/"+v.ch,v.data,neq));
 await status(200,req("PUT","manifests/"+v.hash,v.manifest,neq));
}
async function native(binary,mode="publish"){
 if(!binary)return;
 const key=path.join(persist,"operator.key");fs.writeFileSync(key,tok,{mode:0o600});
 const url=await mf.ready;
 let target=url.href.replace(/\/$/,""), proxy, dropped=false;
 if(mode==="publish"){
   // Actual HTTP loss injection: upstream commits the conditional PUT, then the
   // connection is cut before the client receives any response. The retry must
   // retain the original condition, resolve 412 by exact readback and not rebase.
   proxy=http.createServer((req,res)=>{
      const upstream=http.request(new URL(req.url,url),{method:req.method,headers:req.headers},r=>{
        if(!dropped&&req.method==="PUT"&&req.url==="/lorelake/refs/native/proof"&&req.headers["if-match"]&&r.statusCode===200){
          dropped=true;r.resume();r.on("end",()=>req.socket.destroy());return;
        }
        res.writeHead(r.statusCode,r.headers);r.pipe(res);
      });
      upstream.on("error",()=>res.destroy());req.pipe(upstream);
   });
   await new Promise((resolve,reject)=>{proxy.on("error",reject);proxy.listen(0,"127.0.0.1",resolve);});
   target="http://127.0.0.1:"+proxy.address().port;
 }
 try {
  await new Promise((resolve,reject)=>{const p=spawn(binary,[target,key,mode],{stdio:"inherit"});p.on("error",reject);p.on("exit",(code)=>code===0?resolve():reject(new Error("native failed "+code)));});
  if(proxy){assert.ok(dropped,"lost-response control did not fire");checks++;}
 } finally {if(proxy){proxy.closeAllConnections();await new Promise(resolve=>proxy.close(resolve));}}
}
try{
 mf=run(false);await status(503,req("GET","refs/main"));await mf.dispose();
 mf=run();
 await status(401,req("GET","refs/main",undefined,{},"wrong"));
 await status(200,req("PUT","",new Uint8Array()));
 await status(404,req("GET","private/path"));
 await status(404,mf.dispatchFetch("http://localhost/foreign/refs/main",{headers:{authorization:"Bearer "+tok}}));
 const a=prepare("first native format payload");
 await status(422,req("PUT","chunks/"+a.ch,body("not the chunk"),neq));
 await status(428,req("PUT","chunks/"+a.ch,a.data));
 await status(422,req("PUT","manifests/"+a.hash,a.manifest,neq)); // missing chunk
 await status(422,req("PUT","refs/main",body(a.hash),neq)); // missing manifest
 await put(a);
 await status(412,req("PUT","chunks/"+a.ch,a.data,neq));
 await status(412,req("PUT","manifests/"+a.hash,a.manifest,neq));
 await status(422,req("PUT","manifests/"+a.hash,body(dec.decode(a.manifest).replace("\t"+a.data.length+"\t","\t999\t")),neq));
 let first=await status(200,req("PUT","refs/main",body(a.hash),neq));
 const e1=first.headers.get("etag");assert.ok(e1);checks++;
 let head=await status(200,req("HEAD","refs/main"));assert.equal(head.headers.get("etag"),e1);checks++;
 await status(412,req("PUT","refs/main",body(a.hash),neq));
 let range=await status(206,req("GET","chunks/"+a.ch,undefined,{range:"bytes=2-5"}));assert.equal(await range.text(),dec.decode(a.data).slice(2,6));checks++;
 await status(416,req("GET","chunks/"+a.ch,undefined,{range:"bytes=999-"}));
 await status(405,req("DELETE","chunks/"+a.ch));
 let b=prepare("second branch B",[a.hash]),c=prepare("second branch C",[a.hash]);await put(b);await put(c);
 const raced=await Promise.all([req("PUT","refs/main",body(b.hash),{"if-match":e1}),req("PUT","refs/main",body(c.hash),{"if-match":e1})]);
 assert.deepEqual(raced.map(r=>r.status).sort(),[200,412]);checks++;
 let got=await status(200,req("GET","refs/main"));const win=await got.text();assert.ok([b.hash,c.hash].includes(win));checks++;
 let winner=win===b.hash?b:c, loser=win===b.hash?c:b;
 let e2=got.headers.get("etag");
 await status(412,req("PUT","refs/main",body(loser.hash),{"if-match":e1}));
 await status(422,req("PUT","refs/main",body(loser.hash),{"if-match":e2})); // fresh ETag can't silently discard sibling
 await status(200,req("PUT","refs/main",body(win),{"if-match":e2})); // exact idempotent
 const listing=await status(200,req("GET","?list-type=2&prefix=manifests%2F&max-keys=1"));
 const list=await listing.text();assert.ok(list.includes("<IsTruncated>true</IsTruncated>"));checks++;
 const cursor=list.match(/<NextContinuationToken>(.*?)<\/NextContinuationToken>/)?.[1];assert.ok(cursor);checks++;
 await status(200,req("GET","?list-type=2&prefix=manifests%2F&continuation-token="+encodeURIComponent(cursor)));
 await mf.dispose();mf=run(); // genuine DO SQLite and R2 reopen
 got=await status(200,req("GET","refs/main"));assert.equal(await got.text(),win);checks++;
 let d=prepare("third after eviction",[winner.hash]);await put(d);
 await status(200,req("PUT","refs/main",body(d.hash),{"if-match":e2}));
 const dRef=await status(200,req("HEAD","refs/main")),e3=dRef.headers.get("etag");
 const e=prepare("staged parent, not a ref",[d.hash]),f=prepare("staged grandson",[e.hash]);await put(e);await put(f);
 await status(200,req("PUT","refs/main",body(f.hash),{"if-match":e3}));
 const fRef=await status(200,req("GET","refs/main"));assert.equal(await fRef.text(),f.hash);checks++;
 const sibling=prepare("stale branch from d",[d.hash]);await put(sibling);
 await status(422,req("PUT","refs/main",body(sibling.hash),{"if-match":fRef.headers.get("etag")}));
 await status(200,req("GET","chunks/"+a.ch)); // immutable history survived
 // Existing R2 objects are registered in a new receipt catalogue without writes.
 const imported=prepare("pre-existing S3 bytes");
 const existing=await mf.getR2Bucket("CONTENT","lorelake-edge");
 await existing.put("chunks/"+imported.ch,imported.data);
 await existing.put("manifests/"+imported.hash,imported.manifest);
 const beforeImport=await existing.head("manifests/"+imported.hash);
 await status(422,req("POST","manifests/"+imported.hash+"?register=1"));
 await status(200,req("POST","chunks/"+imported.ch+"?register=1"));
 await status(200,req("POST","manifests/"+imported.hash+"?register=1"));
 const afterImport=await existing.head("manifests/"+imported.hash);assert.equal(afterImport.etag,beforeImport.etag);assert.equal(afterImport.version,beforeImport.version);checks++;
 await status(200,req("PUT","refs/imported",body(imported.hash),neq));
 const badChunk="0".repeat(64);await existing.put("chunks/"+badChunk,body("corrupt"));
 await status(422,req("POST","chunks/"+badChunk+"?register=1"));
 await existing.delete("chunks/"+badChunk);
 await native(process.env.NATIVE_ROUNDTRIP);
 await mf.dispose();mf=run();
 await native(process.env.NATIVE_ROUNDTRIP,"reopen");
 console.log("Workerd + R2 + SQLite DO checks:",checks);
}finally{if(mf)await mf.dispose();fs.rmSync(persist,{recursive:true,force:true});}

