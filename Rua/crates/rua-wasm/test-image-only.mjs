// 只镜像那版（--no-default-features）该有的样子：有 rua_run_image，没有 rua_run。
import { readFile } from 'node:fs/promises';

const [, , wasmPath, ruabPath] = process.argv;
const bytes = await readFile(wasmPath);
const { instance } = await WebAssembly.instantiate(bytes, {});
const ex = instance.exports;
const names = Object.keys(ex).sort();
console.log(`导出：${names.join(', ')}`);
console.log(`有 rua_run_image：${'rua_run_image' in ex}`);
console.log(`有 rua_run      ：${'rua_run' in ex}`);

const img = await readFile(ruabPath);
const p = ex.rua_alloc(img.length);
new Uint8Array(ex.memory.buffer, p, img.length).set(img);
const code = ex.rua_run_image(img.length);
const out = new TextDecoder().decode(
  new Uint8Array(ex.memory.buffer, ex.rua_out_ptr(), ex.rua_out_len()),
);
console.log(`跑镜像：code=${code} out=${JSON.stringify(out)}`);
process.exit('rua_run' in ex ? 1 : 0);
