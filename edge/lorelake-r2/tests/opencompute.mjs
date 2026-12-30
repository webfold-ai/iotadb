/* Loopback-only acceptance of the exact Lorelake worker in an owned, disposable
 * OpenCompute portable instance. No hosted credentials, no production state.
 * Run after npm run build: OCD=/absolute/path/to/ocd node tests/opencompute.mjs
 */
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import http from "node:http";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { createHash } from "node:crypto";
const root=path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const exe=process.env.OCD;
assert.ok(exe&&path.isAbsolute(exe),"OCD must point to the verified absolute ocd binary");
const dir=fs.mkdtempSync(path.join(os.tmpdir(),"lore-oc-"));
const wasm=fs.readFileSync(path.join(root,"build/iotadb_lorelake_edge.wasm"));
const x=new WebAssembly.Instance(new WebAssembly.Module(wasm),{}).exports;
const enc=new TextEncoder(),dec=new TextDecoder();
const tok="synthetic-lorelake-opencompute-test-token-v1", worker="lorelake-test", bucket="lorelake-fixture";
const neq={"if-none-match":"*"};
let proc, instance, checks=0;
function check(v,msg){assert.ok(v,msg);checks++;}
function equal(a,b){assert.deepEqual(a,b);checks++;}
function digest(bytes){const p=x.input_buffer(bytes.length);new Uint8Array(x.memory.buffer,p,bytes.length).set(bytes);return dec.decode(new Uint8Array(x.memory.buffer,x.chunk_digest(),64));}
function version(data,parents=[]){const ch=digest(data),hash=digest(enc.encode(ch+"\n"+parents.join("")));return {ch,hash,data,manifest:enc.encode(hash+"\t"+parents.join(",")+"\t"+data.length+"\t"+ch+"\t\n")};}
async function launch(allowSmallDisk=process.env.OCD_TEST_SMALL_DISK==="1"){
  let diagnostics="";
  proc=spawn(exe,["portable","--data-dir",dir],{stdio:["ignore","pipe","pipe"]});
  proc.stderr.on("data",b=>{diagnostics+=b.toString();if(diagnostics.length>4096)diagnostics=diagnostics.slice(-4096);});
  const lines=createInterface({input:proc.stdout});
  let timer;
  try {
    const event=await Promise.race([
      once(lines,"line").then(([line])=>JSON.parse(line)),
      once(proc,"exit").then(([code])=>{throw Error("ocd exited "+code+": "+diagnostics);}),
      new Promise((_,reject)=>{timer=setTimeout(()=>reject(Error("ocd readiness timeout: "+diagnostics)),90000);})
    ]);
    assert.equal(event.event,"ready");
    const origin=new URL(event.origin);
    assert.equal(origin.hostname,"127.0.0.1","portable must be loopback");
    instance={origin,id:event.instanceId,token:fs.readFileSync(path.join(dir,"run/keys/deployer.token"),"utf8").trim()};
    check(instance.id&&instance.token,"ready/credential");
  } catch(error) {
    if(allowSmallDisk&&proc.exitCode!==null&&diagnostics.includes("disk_degraded_free_bytes exceeds the data filesystem capacity")) {
      // Only our freshly generated disposable root. Actual instance defaults
      // remain untouched; this permits a small-disk test fixture, not deployment.
      const config=path.join(dir,"compute.toml");
      const before=fs.readFileSync(config,"utf8");
      const after=before.replace("disk_degraded_free_bytes = 10737418240","disk_degraded_free_bytes = 1073741824")
        .replace("disk_stop_writes_free_bytes = 2147483648","disk_stop_writes_free_bytes = 268435456");
      assert.notEqual(before,after,"expected portable defaults changed");
      fs.writeFileSync(config,after,{mode:0o600});
      proc=undefined;
      return launch(false);
    }
    throw error;
  } finally {clearTimeout(timer);lines.close();}
}
async function stop(){
  if(!proc)return;
  if(proc.exitCode===null&&proc.signalCode===null){
    const exited=once(proc,"exit");
    proc.kill("SIGTERM");
    const timer=setTimeout(()=>proc.kill("SIGKILL"),15000);
    try{const [code]=await exited;assert.equal(code,0,"clean stop");}finally{clearTimeout(timer);}
  }
  proc=undefined;
}
function request(method,pathname,headers={},body){
  return new Promise((resolve,reject)=>{
    const headers2={...headers};
    if(body!==undefined)headers2["content-length"]=Buffer.byteLength(body);
    const req=http.request(new URL(pathname,instance.origin),{method,headers:headers2,timeout:30000},resp=>{
      const parts=[];resp.on("data",b=>parts.push(b));
      resp.on("end",()=>resolve({status:resp.statusCode,headers:resp.headers,body:Buffer.concat(parts)}));
      resp.on("error",reject);
    });
    req.on("timeout",()=>req.destroy(Error("HTTP timeout")));req.on("error",reject);req.end(body);
  });
}
function admin(method,pathname,body,headers={}){
  return request(method,"/client/v4/accounts/"+instance.id+pathname,{authorization:"Bearer "+instance.token,...headers},body);
}
function app(method,key,body,headers={},token=tok){
  return request(method,"/lorelake"+(key?"/"+key:""),{host:worker+"."+instance.id+".localhost",authorization:"Bearer "+token,...headers},body);
}
async function status(code,p){const r=await p;assert.equal(r.status,code,r.body.toString().slice(0,1000));checks++;return r;}
async function publish(v){await status(200,app("PUT","chunks/"+v.ch,v.data,neq));await status(200,app("PUT","manifests/"+v.hash,v.manifest,neq));}
async function deploy(){
 const meta={main_module:"worker.mjs",compatibility_date:"2026-12-15",bindings:[
  {name:"CONTENT",type:"r2_bucket",bucket_name:bucket},
  {name:"COORDINATOR",type:"durable_object_namespace",class_name:"LoreCoordinator",script_name:worker},
  {name:"IOTADB_MODE",type:"plain_text",text:"single-bucket-v1"},
  {name:"IOTADB_BUCKET",type:"plain_text",text:"lorelake"},
  {name:"IOTADB_OPERATOR_TOKEN",type:"secret_text",text:tok}
 ],migrations:{new_tag:"v1",steps:[{new_sqlite_classes:["LoreCoordinator"]}]}};
 const boundary="lorelake-oc-test-boundary";
 const parts=[];
 function part(name,type,body,filename){parts.push(Buffer.from("--"+boundary+"\r\nContent-Disposition: form-data; name=\""+name+"\""+(filename?"; filename=\""+filename+"\"":"")+"\r\nContent-Type: "+type+"\r\n\r\n"),Buffer.from(body),Buffer.from("\r\n"));}
 part("metadata","application/json",JSON.stringify(meta));
 part("worker.mjs","application/javascript+module",fs.readFileSync(path.join(root,"worker.mjs")),"worker.mjs");
 part("build/iotadb_lorelake_edge.wasm","application/wasm",wasm,"build/iotadb_lorelake_edge.wasm");
 parts.push(Buffer.from("--"+boundary+"--\r\n"));
 await status(200,admin("POST","/r2/buckets",JSON.stringify({name:bucket}),{"content-type":"application/json"}));
 await status(200,admin("PUT","/workers/scripts/"+worker,Buffer.concat(parts),{"content-type":"multipart/form-data; boundary="+boundary}));
}
function objects(key){return "/r2/buckets/"+bucket+"/objects/"+key;}
try{
 await launch();await deploy();
 const original=instance.id, oldToken=instance.token;
 await status(401,app("GET","refs/main",undefined,{},"invalid"));
 const a=version(Uint8Array.from([0,255,128,10,13,42,255,0,1,2,3]));
 await status(422,app("PUT","manifests/"+a.hash,a.manifest,neq));
 await status(422,app("PUT","chunks/"+a.ch,enc.encode("wrong"),neq));
 await status(428,app("PUT","chunks/"+a.ch,a.data));
 await publish(a);
 equal((await status(200,app("GET","chunks/"+a.ch))).body,Buffer.from(a.data));
 equal((await status(200,admin("GET",objects("chunks/"+a.ch)))).body,Buffer.from(a.data));
 equal((await status(206,app("GET","chunks/"+a.ch,undefined,{range:"bytes=1-4"}))).body,Buffer.from(a.data.slice(1,5)));
 await status(412,app("PUT","chunks/"+a.ch,a.data,neq));
 await status(412,app("PUT","manifests/"+a.hash,a.manifest,neq));
 const e1=(await status(200,app("PUT","refs/main",enc.encode(a.hash),neq))).headers.etag;
 check(e1,"etag");
 const b=version(enc.encode("second B"),[a.hash]),c=version(enc.encode("second C"),[a.hash]);
 await publish(b);await publish(c);
 const raced=await Promise.all([app("PUT","refs/main",enc.encode(b.hash),{"if-match":e1}),app("PUT","refs/main",enc.encode(c.hash),{"if-match":e1})]);
 equal(raced.map(r=>r.status).sort(),[200,412]);
 const winner=raced[0].status===200?b:c,loser=winner===b?c:b;
 const read=await status(200,app("GET","refs/main"));
 equal(read.body.toString(),winner.hash);
 const e2=read.headers.etag;
 await status(412,app("PUT","refs/main",enc.encode(loser.hash),{"if-match":e1}));
 await status(422,app("PUT","refs/main",enc.encode(loser.hash),{"if-match":e2}));
 const raw=await status(200,admin("GET",objects("manifests/"+winner.hash)));
 equal(raw.body,Buffer.from(winner.manifest));
 await stop();await launch();
 equal(instance.id,original);
 check(instance.token!==oldToken,"deployer credential rotation");
 await status(401,request("GET","/client/v4/accounts/"+instance.id,{authorization:"Bearer "+oldToken}));
 const restored=await status(200,app("GET","refs/main"));
 equal(restored.body.toString(),winner.hash);equal(restored.headers.etag,e2);
 equal((await status(200,app("GET","chunks/"+a.ch))).body,Buffer.from(a.data));
 // DO receipt catalogue must have survived as well as R2 bytes: no re-register old parents.
 const d=version(enc.encode("after restart"),[winner.hash]);await publish(d);
 await status(200,app("PUT","refs/main",enc.encode(d.hash),{"if-match":e2}));
 equal((await status(200,app("GET","refs/main"))).body.toString(),d.hash);
 // Raw provider import only in this disposable instance.
 const added=version(enc.encode("portable-import"));
 await status(200,admin("PUT",objects("chunks/"+added.ch),added.data));
 await status(200,admin("PUT",objects("manifests/"+added.hash),added.manifest));
 const before=await status(200,admin("GET",objects("manifests/"+added.hash)));
 await status(422,app("POST","manifests/"+added.hash+"?register=1"));
 await status(200,app("POST","chunks/"+added.ch+"?register=1"));
 await status(200,app("POST","manifests/"+added.hash+"?register=1"));
 const after=await status(200,admin("GET",objects("manifests/"+added.hash)));
 equal(after.body,before.body);equal(after.headers.etag,before.headers.etag);
 await status(200,app("PUT","refs/imported",enc.encode(added.hash),neq));
 console.log(JSON.stringify({checks,wasmSha256:createHash("sha256").update(wasm).digest("hex"),runtime:"OpenCompute portable",backend:"local",result:"pass"}));
}finally{try{await stop()}finally{fs.rmSync(dir,{recursive:true,force:true})}}
