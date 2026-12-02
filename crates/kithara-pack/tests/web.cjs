// Run against wasm-bindgen --target nodejs output from this crate's web feature.
const assert = require('node:assert/strict');
const {createHash} = require('node:crypto');
const {execFileSync} = require('node:child_process');
const {mkdtempSync,writeFileSync,readFileSync,rmSync} = require('node:fs');
const {tmpdir} = require('node:os');
const {join,resolve} = require('node:path');
const [binding,cli] = process.argv.slice(2);
assert.ok(binding && cli,'compiled shared WASM binding and native CLI required');
const {WebDecoder}=require(resolve(binding));
const root=mkdtempSync(join(tmpdir(),'kithara-pack-web-'));
try {
  const source=Buffer.alloc(100_003,7);
  writeFileSync(join(root,'payload'),source);
  execFileSync(resolve(cli),['--root',root,'--output',join(root,'pack.tar'),'payload']);
  const pack=readFileSync(join(root,'pack.tar'));
  const hash=createHash('sha256').update(pack).digest();
  const reader=()=>new WebDecoder(pack.length,hash,1,source.length,source.length);
  const decode=(bytes,emit=()=>{})=>{
    const decoder=reader();
    try { for(let offset=0;offset<bytes.length;offset+=4093) decoder.push(bytes.subarray(offset,offset+4093),emit);decoder.finish(); }
    finally {decoder.free();}
  };
  let length=0,entries=0;
  decode(pack,(path,value,bytes)=>{
    if(path!==null){assert.equal(path,'payload');assert.equal(value,source.length);entries++;}
    else {assert.equal(value,length);assert.deepEqual(Buffer.from(bytes),source.subarray(length,length+bytes.length));length+=bytes.length;}
  });
  assert.equal(entries,1);assert.equal(length,source.length);
  const corrupt=Buffer.from(pack);corrupt[513]^=1;
  assert.throws(()=>decode(corrupt),/SHA-256/);
  assert.throws(()=>decode(pack.subarray(0,pack.length-1)),/incomplete/);
  assert.throws(()=>decode(Buffer.concat([pack,Buffer.from([1])])),/trailing/);
  assert.throws(()=>new WebDecoder(pack.length,new Uint8Array(31),1,source.length,source.length),/32-byte/);
  const guardedBytes=length=>new Proxy(new Uint8Array(),{get(_target,key){
    if(key==='length')return length;throw new Error('payload accessed before size check');
  }});
  assert.throws(()=>new WebDecoder(pack.length,guardedBytes(33),1,source.length,source.length),/32-byte/);
  assert.throws(()=>new WebDecoder(pack.length,hash,1,10,10),/limit/);
  for (const field of [0,2,3,4]) for (const invalid of [pack.length + 2**32, -1, 1024.5, NaN, Infinity]) {
    const args=[pack.length,hash,1,source.length,source.length];args[field]=invalid;
    assert.throws(()=>new WebDecoder(...args),/unsigned 32-bit/);
  }
  const failed=reader();
  assert.throws(()=>failed.push(pack.subarray(0,512),()=>{throw new Error('consumer refused');}),/consumer refused/);
  assert.throws(()=>failed.finish(),/closed/);failed.free();
  const oversized=reader();
  assert.throws(()=>oversized.push(pack,()=>{}),/64 KiB/);
  assert.throws(()=>oversized.finish(),/closed/);oversized.free();
  const guarded=reader();
  assert.throws(()=>guarded.push(guardedBytes(65537),()=>{}),/64 KiB/);
  assert.throws(()=>guarded.finish(),/closed/);guarded.free();
  console.log('Kithara native producer / same Rust WASM reader: exact bytes, pinned bounds, arbitrary chunks, corruption, truncation, trailing data and callback/bridge failure PASS');
} finally {rmSync(root,{recursive:true,force:true});}
