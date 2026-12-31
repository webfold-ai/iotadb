import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import {createHash,randomBytes} from "node:crypto";
import {execFile} from "node:child_process";
import {promisify} from "node:util";
import {Miniflare,Response} from "miniflare";

export async function product(root,origin,reader,persist,kind,sha,source) {
  const model=kind==="model", token=randomBytes(32).toString("hex");
  const entry={id:"team/tiny",sha,manifest:"sha256:"+"d".repeat(64),dataset:"tiny",workspace:"one",head:"v1"};
  const text=value=>({type:"text",value});
  let stale=false, reads=0, checks=0;
  const config={name:"gateway",compatibilityDate:"2026-12-15",
    manifest:{mainModule:"adapter.mjs",modulesRoot:root,modules:{
      "adapter.mjs":{type:"esm",contents:fs.readFileSync(source,"utf8")},
      "gateway.mjs":{type:"esm",contents:fs.readFileSync(path.join(root,"gateway.mjs"),"utf8")}}},
    env:{MODEL_GRANTS:text(JSON.stringify({["team/tiny@"+sha]:[createHash("sha256").update(token).digest("hex")]})),
      HUB_READER:text(reader),PUBLICATIONS:text(JSON.stringify([entry])),
      [model?"FREIGHTER":"NEXUS"]:{type:"fetcher",handler:async req=>{
        checks++;
        assert.equal(req.method,model?"HEAD":"GET");
        assert.equal(req.url,model?"https://freighter.internal/v2/team/tiny/manifests/"+entry.manifest:
          "https://nexus.internal/datasets/tiny/hub-access");
        if(req.headers.get("authorization")!=="Bearer "+token)return new Response(null,{status:403});
        return model?new Response(null,{headers:{"docker-content-digest":stale?"wrong":entry.manifest}}):
          Response.json({...entry,workspace:stale?"two":"one"});
      }},
      LORELAKE:{type:"fetcher",handler:async req=>{
        reads++;
        assert.equal(req.headers.get("authorization"),"Bearer "+reader);
        assert.equal(req.headers.get("cookie"),null);
        const u=new URL(req.url);
        assert.ok(u.pathname.includes(sha));
        const r=await fetch(origin+u.pathname+u.search,{method:req.method,headers:Object.fromEntries(req.headers)});
        return new Response(r.body?await r.arrayBuffer():null,{status:r.status,headers:Object.fromEntries(r.headers)});
      }}}};
  const mf=new Miniflare({workers:[{config}],enableDevRegistry:false,telemetry:{enabled:false}});
  try{
    const endpoint=(await mf.ready).origin;
    const file=(model?"":"/datasets")+"/team/tiny/resolve/main/weights/data.bin";
    const get=(url,auth=token,method="GET")=>fetch(endpoint+url,{method,headers:{
      authorization:"Bearer "+auth,range:"bytes=65534-65537",cookie:"private=yes"}});
    assert.equal((await get(file,"invalid")).status,404);
    if(model)assert.equal(checks,0);
    assert.equal((await get(file,reader)).status,403);
    assert.equal((await get(file.replace("main","0".repeat(64)))).status,404);
    assert.equal((await get(file.replace("team","someone"))).status,404);
    assert.equal((await get(file,token,"PUT")).status,405);
    assert.equal((await get("/lorelake/refs/hub")).status,404);
    stale=true;
    assert.equal((await get(file)).status,404);
    assert.deepEqual(await (await get("/api/"+kind+"s")).json(),[]);
    assert.equal(reads,0);
    stale=false;
    const r=await get(file);
    assert.equal(r.status,206);
    assert.equal(await r.text(),"aabb");
    const {stdout}=await promisify(execFile)("python",[path.join(root,"tests/product.py"),kind,sha],
      {timeout:60000,env:{TEST_TRANSFORMERS:process.env.TEST_TRANSFORMERS,PATH:process.env.PATH,PYTHONPATH:process.env.PYTHONPATH,HF_HOME:path.join(persist,kind),
        HF_ENDPOINT:endpoint,HF_TOKEN:token,HF_HUB_DISABLE_TELEMETRY:"1",HF_HUB_DISABLE_XET:"1",NO_PROXY:"127.0.0.1"}});
    console.log(stdout.trim(),{checks,reads});
  }finally{await mf.dispose();}
}
