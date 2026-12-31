import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import {execFile} from "node:child_process";
import {promisify} from "node:util";
import {randomBytes,createHash} from "node:crypto";
import {Miniflare,Response} from "miniflare";

const root=path.resolve(import.meta.dirname,"..");
const wasm=fs.readFileSync(path.join(root,"build/iotadb_lorelake_edge.wasm"));
const x=new WebAssembly.Instance(new WebAssembly.Module(wasm),{}).exports;
function digest(data){
  const p=x.input_buffer(data.length);
  new Uint8Array(x.memory.buffer,p,data.length).set(data);
  return Buffer.from(x.memory.buffer,x.chunk_digest(),64).toString();
}
const persist=fs.mkdtempSync(path.join(os.tmpdir(),"lake-hub-"));
const token=randomBytes(32).toString("hex"), operator=randomBytes(32).toString("hex");
const text=value=>({type:"text",value});
const remote=process.env.MOTO_URL;
if(remote)assert.match(remote,/^http:\/\/127\.0\.0\.1:\d+$/);
let mf,origin,calls=0,corrupt=false;
function start(mirror=false,cache=false){
  const config={name:"lake",compatibilityDate:"2026-12-15",
    manifest:{mainModule:"worker.mjs",modulesRoot:root,modules:{
      "worker.mjs":{type:"esm",contents:fs.readFileSync(path.join(root,"worker.mjs"),"utf8")},
      "build/iotadb_lorelake_edge.wasm":{type:"wasm",contents:new Uint8Array(wasm)}}},
    env:{IOTADB_MODE:text("single-bucket-v1"),IOTADB_HUB:text("read-v1"),IOTADB_BUCKET:text("lorelake"),
      IOTADB_HUB_TOKEN:text(token),IOTADB_OPERATOR_TOKEN:text(operator),
      CONTENT:{type:"r2",name:"hub-content"},
      COORDINATOR:{type:"durable-object",worker:"lake",exportName:"LoreCoordinator"}},
    exports:{LoreCoordinator:{type:"durable-object",storage:"sqlite"}}};
  if(cache)config.env.IOTADB_HUB_CACHE=text("verified-v1");
  if(mirror)config.env.S3_CHUNKS={type:"fetcher",handler:async req=>{
    assert.match(req.url,/^https:\/\/chunks\.invalid\/chunks\/[a-f0-9]{64}$/);
    assert.equal(req.headers.get("authorization"),null);
    calls++;
    const {stdout}=await promisify(execFile)(process.env.NATIVE_MIRROR,[remote,req.url.split("/").at(-1)],
      {encoding:"buffer",maxBuffer:4*1024*1024,timeout:15000});
    const buf=new Uint8Array(stdout);
    if(corrupt)buf[0]^=1;
    return new Response(buf);
  }};
  return new Miniflare({workers:[{config}],resourcePersistencePath:persist,enableDevRegistry:false,telemetry:{enabled:false}});
}
async function get(url,status=200,headers={},method="GET",auth=token){
  const r=await fetch(origin+url,{method,headers:{authorization:"Bearer "+auth,...headers}});
  assert.equal(r.status,status,url+" got "+r.status);
  return r;
}
async function put(key,data,match){
  const r=await fetch(origin+"/lorelake/"+key,{method:"PUT",headers:{
    authorization:"Bearer "+operator,...(match?{"if-match":match}:{"if-none-match":"*"})},body:data});
  assert.equal(r.status,200,key);
  return r.headers.get("etag");
}
async function version(parts,parent=""){
  const hashes=parts.map(digest);
  for(let i=0;i<parts.length;i++){
    const key="chunks/"+hashes[i];
    await put(key,parts[i]);
    if(remote)assert.equal((await fetch(remote+"/mirror/"+key,{method:"PUT",body:parts[i]})).status,200);
  }
  const h=digest(Buffer.from(hashes.join("\n")+"\n"+parent));
  await put("manifests/"+h,h+"\t"+parent+"\t"+Buffer.concat(parts).length+"\t"+hashes.join(",")+"\t\n");
  return h;
}
const file="/team/tiny/resolve/main/weights/data.bin";
const expected=Buffer.concat([Buffer.alloc(65536,97),Buffer.alloc(65536,98)]);
function memory(){
  const processes=[];
  if (!fs.existsSync("/proc/self/smaps_rollup"))return processes;
  for(const pid of fs.readdirSync("/proc").filter(p=>/^\d+$/.test(p))){
    try {
      const status=fs.readFileSync("/proc/"+pid+"/status","utf8");
      if(!status.includes("PPid:\t"+process.pid+"\n") || !/^Name:\s+workerd/m.test(status))continue;
      const rollup=fs.readFileSync("/proc/"+pid+"/smaps_rollup","utf8");
      const field=key=>Number(rollup.match(new RegExp("^"+key+":\\s+(\\d+)","m"))[1]);
      processes.push({rssKiB:field("Rss"),pssKiB:field("Pss"),anonKiB:field("Pss_Anon")});
    } catch(e) {if(e.code!=="ENOENT")throw e;}
  }
  return processes;
}
async function restart(backend,mirror,cache){
  await mf.dispose();
  const before=calls;
  const t=performance.now();
  mf=start(mirror,cache);
  origin=(await mf.ready).origin;
  const ready=performance.now();
  const r=await get(file,206,{range:"bytes=100-1123"});
  assert.deepEqual(Buffer.from(await r.arrayBuffer()),expected.subarray(100,1124));
  console.log(JSON.stringify({backend,mirrorGets:calls-before,readyMs:+(ready-t).toFixed(3),firstMs:+(performance.now()-ready).toFixed(3),memory:memory()}));
}
async function bench(backend,requests,url=file){
  const times=[];
  const before=calls;
  for(let i=0;i<requests;i++){
    const t=performance.now();
    const r=await get(url,206,{range:"bytes=100-1123"});
    assert.deepEqual(Buffer.from(await r.arrayBuffer()),expected.subarray(100,1124));
    times.push(+(performance.now()-t).toFixed(3));
  }
  const sorted=[...times].sort((a,b)=>a-b);
  const quantile=q=>sorted[Math.ceil(times.length*q)-1];
  console.log(JSON.stringify({backend,memory:memory(),requests,mirrorGets:calls-before,p50:quantile(.5),p95:quantile(.95),ms:times}));
}
try{
  mf=start(); origin=(await mf.ready).origin;
  const ver=await version([expected.subarray(0,65536),expected.subarray(65536)]);
  const catalog=(kind,path="weights/data.bin",parent="")=>version([Buffer.from(JSON.stringify({
    kind,id:"team/tiny",files:[{path,version:ver}] }))],parent);
  const rootHash=await catalog("models");
  const ref="refs/hub/models/team/tiny/main";
  const tag=await put(ref,rootHash);
  const publishPin=hash=>put("refs/hub/models/team/tiny/revisions/"+hash,hash);
  await get(file.replace("main",rootHash),404);
  await publishPin(rootHash);
  const sha256=data=>createHash("sha256").update(data).digest("hex");
  const sha=sha256(expected);
  const dataset=Buffer.from(JSON.stringify({version:1,files:[{path:"weights/data.bin",size:expected.length,sha256:sha}]}));
  const pin=sha256(dataset), base="refs/hf/team/tiny/";
  await put(base+"objects/"+sha,ver);
  const catalogVersion=await version([dataset]);
  await put(base+"revisions/"+pin,catalogVersion);
  await put(base+"main",await version([Buffer.from(pin)]));
  await put(base+"revisions/"+"f".repeat(64),catalogVersion);
  await get("/api/datasets/team/tiny/revision/"+"f".repeat(64),503);
  const ds=await get("/datasets/team/tiny/resolve/"+pin+"/weights/data.bin",206,{range:"bytes=65534-65537"});
  assert.deepEqual(Buffer.from(await ds.arrayBuffer()),expected.subarray(65534,65538));
  assert.equal(ds.headers.get("etag"),'"'+sha+'"');
  await get(file,401,{},"GET",operator);
  await get("/lorelake/refs/hub/models/team/tiny/main",401);
  await get(file,405,{},"POST");
  assert.deepEqual(Buffer.from(await (await get(file,200,{range:"bytes=0-1","if-range":'"stale"'})).arrayBuffer()),expected);
  await get(file+"x",404);
  await get(file.replace("team/","other/").replace("main",rootHash),404);
  const tree = await get("/api/models/team/tiny/tree/"+rootHash+"?recursive=true");
  assert.deepEqual(await tree.json(),[{type:"file",path:"weights/data.bin",size:expected.length,oid:"lore-"+ver}]);
  await get("/api/models/team/tiny/tree/main",400);
  const head=await get(file,200,{},"HEAD");
  assert.equal(head.headers.get("x-repo-commit"),rootHash);
  assert.equal(head.headers.get("content-length"),String(expected.length));
  await get(file,304,{"if-none-match":head.headers.get("etag")});
  await get(file,416,{range:"bytes=999999-"});
  await get(file,416,{range:"bytes=1-2,4-5"});
  for(const [range,a,b] of [["65531-65540",65531,65541],["-32",expected.length-32,expected.length],["32-",32,expected.length]]){
    const r=await get(file,206,{range:"bytes="+range});
    assert.equal(r.headers.get("content-range"),"bytes "+a+"-"+(b-1)+"/"+expected.length);
    assert.deepEqual(Buffer.from(await r.arrayBuffer()),expected.subarray(a,b));
  }
  console.log(JSON.stringify({worker:createHash("sha256").update(fs.readFileSync(path.join(root,"worker.mjs"))).digest("hex"),wasm:createHash("sha256").update(wasm).digest("hex"),node:process.version}));
  await restart("r2",false,false);
  await bench("r2",30);
  await bench("r2-pinned",30,file.replace("main",rootHash));
  await bench("dataset-r2",30,"/datasets"+file);
  await restart("r2-cache",false,true);
  await bench("r2-cache",30);
  await bench("dataset-r2-cache",30,"/datasets"+file);
  await mf.dispose();mf=start();origin=(await mf.ready).origin;
  assert.deepEqual(Buffer.from(await (await get(file)).arrayBuffer()),expected);
  if(process.env.HF_CLIENT){
    const {stdout}=await promisify(execFile)("python",[path.join(root,"tests/hub_client.py"),origin,rootHash],
      {timeout:90000,env:{...process.env,HF_HUB_DISABLE_TELEMETRY:"1",HF_HUB_DISABLE_XET:"1",NO_PROXY:"127.0.0.1",FIXTURE_HUB_TOKEN:token}});
    console.log(stdout.trim());
  }
  if(remote){
    await restart("s3",true,false);
    await get(file,200,{},"HEAD");assert.equal(calls,1);
    await bench("s3-native-moto",30);assert.equal(calls,31);
    assert.deepEqual(Buffer.from(await (await get(file)).arrayBuffer()),expected);
    assert.equal(calls,33);
    corrupt=true;await get(file,503);corrupt=false;
    const initial=calls;
    await restart("s3-cache",true,true);
    await bench("s3-cache",30);
    assert.equal(calls-initial,1);
    const both=await get(file,206,{range:"bytes=65531-65540"});
    assert.deepEqual(Buffer.from(await both.arrayBuffer()),expected.subarray(65531,65541));
    assert.equal(calls-initial,2);
    const hot=await get("/datasets"+file,206,{range:"bytes=3-10"});
    assert.deepEqual(Buffer.from(await hot.arrayBuffer()),expected.subarray(3,11));
    assert.equal(calls-initial,2);
    await get(file,401,{},"GET","wrong-token");
    assert.equal(calls-initial,2);
  }
  for(const count of [1,10,50,100]){
    const files=Array.from({length:count},(_,i)=>({path:"part-"+i,version:ver}));
    const revision=await version([Buffer.from(JSON.stringify({kind:"models",id:"team/tiny",files}))]);
    await publishPin(revision);
    const t=performance.now();
    const response=await get("/api/models/team/tiny/revision/"+revision);
    assert.equal((await response.json()).siblings.length,count);
    const firstMs=performance.now()-t;
    const lat=[];
    for(let i=0;i<12;i++){
      const start=performance.now();
      const resp=await get("/api/models/team/tiny/revision/"+revision);
      assert.equal((await resp.json()).siblings.length,count);
      lat.push(+(performance.now()-start).toFixed(3));
    }
    console.log(JSON.stringify({catalogFiles:count,firstMs:+firstMs.toFixed(3),ms:lat,memory:memory()}));
  }
  const duplicate=await version([Buffer.from(JSON.stringify({id:"team/tiny",kind:"models",
    files:[{path:"x",version:ver},{path:"x",version:ver}]}))]);
  await publishPin(duplicate);
  await get("/api/models/team/tiny/revision/"+duplicate,503);
  const next=await catalog("models","moved.bin",rootHash);
  await publishPin(next);
  await put(ref,next,tag);
  await get(file,404);
  assert.deepEqual(Buffer.from(await (await get(file.replace("main",rootHash))).arrayBuffer()),expected);
  if(process.env.CARETAKER_HUB || process.env.NEXUS_HUB){
    const {product}=await import("./product.mjs");
    if(process.env.CARETAKER_HUB){
      const config=await version([Buffer.from('{"model_type":"bert","hidden_size":128}')]);
      const release=await version([Buffer.from(JSON.stringify({kind:"models",id:"team/tiny",files:[
        {path:"config.json",version:config},{path:"weights/data.bin",version:ver}]}))]);
      await publishPin(release);
      await product(root,origin,token,persist,"model",release,process.env.CARETAKER_HUB);
    }
    if(process.env.NEXUS_HUB)await product(root,origin,token,persist,"dataset",pin,process.env.NEXUS_HUB);
  }
  console.log("Hub checks passed");
}finally{
  await mf?.dispose();fs.rmSync(persist,{recursive:true,force:true});
}
