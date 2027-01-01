// Exercise the actual SQLite transaction through local DO RPC. This entry point
// and its synthetic receipts exist only inside this Miniflare instance.
import assert from "node:assert/strict";
import fs from "node:fs";
import {Miniflare} from "miniflare";

const driver = `
export {LoreCoordinator} from "./worker.mjs";
export default {async fetch(req, env) {
  const store = env.COORDINATOR.getByName("aba");
  const a = "a".repeat(64), b = "b".repeat(64);
  await store.recordArtifact(a,a,1,null);
  await store.recordArtifact(b,b,1,null);
  await store.publishArtifact(0,a,a);
  const captured = await store.revision("main");
  await store.publishArtifact(1,b,b);
  await store.publishArtifact(2,a,a);
  const stale = await store.publishArtifact(captured.generation,b,b);
  const current = await store.revision("main");
  const pinned = await store.revision(b);
  return Response.json([captured.generation, stale, current.generation,
    captured.pin === current.pin, pinned.version === b]);
}};
`;
const config = {name:"test",compatibilityDate:"2026-12-15",
  manifest:{mainModule:"driver.mjs",modulesRoot:process.cwd(),modules:{
    "driver.mjs":{type:"esm",contents:driver},
    "worker.mjs":{type:"esm",contents:fs.readFileSync("worker.mjs","utf8")},
    "build/iotadb_lorelake_edge.wasm":{type:"wasm",contents:new Uint8Array(fs.readFileSync("build/iotadb_lorelake_edge.wasm"))}}},
  env:{IOTADB_HUB:{type:"text",value:"artifact-v1"},
    COORDINATOR:{type:"durable-object",worker:"test",exportName:"LoreCoordinator"}},
  exports:{LoreCoordinator:{type:"durable-object",storage:"sqlite"}}};
const mf = new Miniflare({workers:[{config}],enableDevRegistry:false,telemetry:{enabled:false}});
try {
  const response = await mf.dispatchFetch("http://localhost/");
  assert.equal(response.status,200);
  assert.deepEqual(await response.json(),[1,false,3,true,true]);
  console.log("PASS SQLite DO rejects a generation-1 writer after A → B → A");
} finally { await mf.dispose(); }
