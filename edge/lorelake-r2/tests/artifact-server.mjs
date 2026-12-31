import fs from "node:fs";
import path from "node:path";
import {Miniflare} from "miniflare";
const root=path.resolve(import.meta.dirname,"..");
const text=value=>({type:"text",value});
const {PORT,STATE,READER,WRITER,LFS_KEY}=process.env;
const config={name:"lake",compatibilityDate:"2026-12-15",
  manifest:{mainModule:"worker.mjs",modulesRoot:root,modules:{
    "worker.mjs":{type:"esm",contents:fs.readFileSync("worker.mjs","utf8")},
    "build/iotadb_lorelake_edge.wasm":{type:"wasm",contents:new Uint8Array(fs.readFileSync("build/iotadb_lorelake_edge.wasm"))}}},
  env:{IOTADB_MODE:text("single-bucket-v1"),IOTADB_HUB:text("artifact-v1"),IOTADB_BUCKET:text("lorelake"),
    IOTADB_HUB_KIND:text(process.env.REGISTRY||"datasets"),IOTADB_HUB_REPO:text(process.env.TEST_REPO||"demo/large"),IOTADB_HUB_ORIGIN:text("http://127.0.0.1:"+PORT),
    IOTADB_HUB_TOKEN:text(READER),IOTADB_HUB_WRITER:text(WRITER),IOTADB_LFS_KEY:text(LFS_KEY),
    CONTENT:{type:"r2",name:"hub-content"},
    COORDINATOR:{type:"durable-object",worker:"lake",exportName:"LoreCoordinator"}},
  exports:{LoreCoordinator:{type:"durable-object",storage:"sqlite"}}};
if(process.env.WORKER_XET){
  config.env.IOTADB_XET_KIND=text(process.env.WORKER_XET);
  config.env.IOTADB_XET_DEDUP=text(process.env.DEDUP||"off");
  config.env.IOTADB_XET_KEY=text("x".repeat(32));
}
if(process.env.DEDUP==="shared"){
  config.env.XET_POOL={type:"r2",name:process.env.TEST_POOL||"trusted"};
  config.env.CONTENT.name="hub-"+(process.env.TEST_REPO||"demo/large").replace("/","-");
  config.name=config.env.COORDINATOR.worker=config.env.CONTENT.name;
}
const mf=new Miniflare({port:Number(PORT),workers:[{config}],resourcePersistencePath:STATE,enableDevRegistry:false,telemetry:{enabled:false}});
console.log((await mf.ready).origin);
process.stdin.resume();
process.stdin.on("end",async()=>{await mf.dispose();process.exit()});
