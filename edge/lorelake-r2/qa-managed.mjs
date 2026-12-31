import artifact,{LoreCoordinator} from "./worker.mjs"; export {LoreCoordinator};
import {gateway} from "./gateway.mjs";
const repository="qa/model";
const product=gateway("models",async(env,entry,auth)=>entry.id===repository && auth==="Bearer "+env.QA_KEY);
export default {async fetch(req,env){
 const url=new URL(req.url);
 if(url.pathname==="/qa/plain"){
  if(req.headers.get("authorization")!=="Bearer "+env.QA_KEY)return new Response(null,{status:403});
  if(req.method==="PUT"){const n=Number(req.headers.get("content-length"));if(!Number.isSafeInteger(n)||n<1||n>8388608)return new Response(null,{status:413});const bytes=await req.arrayBuffer();if(bytes.byteLength!==n)return new Response(null,{status:400});await env.CONTENT.put("qa-plain/fixture",bytes);return new Response(null,{status:201});}
  if(req.method==="GET"){const object=await env.CONTENT.get("qa-plain/fixture");return object?new Response(object.body,{headers:{"content-length":String(object.size),"cache-control":"no-store"}}):new Response(null,{status:404});}
  return new Response(null,{status:405});
 }
 if(/^\/(hub-lfs|v1|v2|xet-parts)\//.test(url.pathname))return artifact.fetch(req,env);
 const hash=Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256",new TextEncoder().encode(env.QA_KEY))),b=>b.toString(16).padStart(2,"0")).join("");
 const internal={fetch:(url,opts)=>artifact.fetch(new Request(url,opts),env)};
 return product.fetch(req,{...env,NATIVE_HUB:internal,XET_ISSUER:internal,XET_KEY:env.IOTADB_XET_KEY,XET_NATIVE_KIND:"model",XET_ORIGIN:env.IOTADB_HUB_ORIGIN,BLOB_ORIGIN:env.IOTADB_HUB_ORIGIN,PUBLICATIONS:JSON.stringify([{id:repository,native:true,nativeKind:"model"}]),NATIVE_GRANTS:JSON.stringify({[repository]:{reader:env.IOTADB_HUB_TOKEN,writers:{[hash]:env.IOTADB_HUB_WRITER}}})});
}};