import { readFileSync } from 'node:fs';
const st = JSON.parse(readFileSync(process.argv[2]));
async function probe(s){
  const t0=Date.now(); const ac=new AbortController(); const to=setTimeout(()=>ac.abort(),10000);
  const r={name:s.name, kind:'?', title:null, bytes:0, ms:0};
  try{
    if(/\.m3u8(\?|$)/i.test(s.url_resolved)){ r.kind='hls'; return r; }
    const res=await fetch(s.url_resolved,{headers:{'Icy-MetaData':'1','User-Agent':'feasibility-probe/0.1'},signal:ac.signal});
    const mi=+res.headers.get('icy-metaint')||0;
    r.http=res.status; r.metaint=mi; r.icyname=res.headers.get('icy-name'); r.ctype=res.headers.get('content-type');
    if(!mi){ r.kind='no-icy'; ac.abort(); return r; }
    r.kind='icy';
    const rd=res.body.getReader(); let buf=new Uint8Array(0);
    while(true){ const {value,done}=await rd.read(); if(done)break;
      const n=new Uint8Array(buf.length+value.length); n.set(buf); n.set(value,buf.length); buf=n;
      if(buf.length>mi){ const L=buf[mi]*16; if(buf.length>=mi+1+L){ const m=new TextDecoder().decode(buf.slice(mi+1,mi+1+L)); r.title=(m.match(/StreamTitle='(.*?)';/)||[])[1]??''; break; } } }
    r.bytes=buf.length; ac.abort();
  }catch(e){ r.kind=r.kind==='?'?'error':r.kind; r.err=String(e.cause?.code||e.name); }
  finally{ clearTimeout(to); r.ms=Date.now()-t0; }
  return r;
}
const out=await Promise.all(st.map(probe));
const c={}; for(const o of out){c[o.kind]=(c[o.kind]||0)+1}
console.log(c);
const icy=out.filter(o=>o.kind==='icy');
console.log('icy with non-empty title:', icy.filter(o=>o.title).length, '/', icy.length);
console.log('avg bytes per icy probe:', Math.round(icy.reduce((a,o)=>a+o.bytes,0)/icy.length), 'avg ms:', Math.round(icy.reduce((a,o)=>a+o.ms,0)/icy.length));
for(const o of out.slice(0,25)) console.log(o.kind.padEnd(7), String(o.ms).padStart(5), (o.title??o.err??'').slice(0,60), '|', o.name.slice(0,30));
