import assert from "node:assert/strict";
import {gateway} from "../gateway.mjs";

const releases=Array.from({length:1000},(_,i)=>({id:"team/item"+i,sha:"a".repeat(64)}));
const env={PUBLICATIONS:JSON.stringify(releases)};
let checks=0;
const hub=gateway("models", async (_,e)=>{ checks++; return Number(e.id.slice(9))%2===0; });
let url="https://private.invalid/api/models", seen=[], pages=0;
while(url) {
  const response=await hub.fetch(new Request(url,{headers:{authorization:"Bearer test"}}),env);
  assert.equal(response.status,200);
  const page=await response.json();
  assert.ok(page.length<=12);
  seen.push(...page.map(x=>x.id));
  url=response.headers.get("link")?.match(/^<([^>]+)>; rel="next"$/)?.[1];
  pages++;
}
assert.deepEqual(seen,releases.filter((_,i)=>i%2===0).map(e=>e.id));
assert.equal(checks,1000);
console.log({checks,pages,visible:seen.length});
