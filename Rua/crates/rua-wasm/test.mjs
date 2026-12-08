// wasm 宿主自测：同一批脚本分别跑 wasm 与原生 CLI，逐条比退出码和标准输出。
// 用法：node test.mjs <rua_wasm.wasm> <rua.exe>
import { readFile, writeFile, mkdir } from 'node:fs/promises';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';

const [, , wasmPath, ruaExe] = process.argv;
const bytes = await readFile(wasmPath);
const ex = (await WebAssembly.instantiate(bytes, {})).instance.exports;
const memory = ex.memory;

function feed(buf) {
  const p = ex.rua_alloc(buf.length);
  new Uint8Array(memory.buffer, p, buf.length).set(buf);
  return p;
}

function collect(code) {
  const out = new TextDecoder().decode(
    new Uint8Array(memory.buffer, ex.rua_out_ptr(), ex.rua_out_len()),
  );
  return { code, out };
}

const runSrc = (src) => {
  const b = new TextEncoder().encode(src);
  const n = b.length;
  feed(b);
  return collect(ex.rua_run(n));
};

const runImage = (img) => {
  feed(img);
  return collect(ex.rua_run_image(img.length));
};

const cases = [
  ['hello', `fn main() {\n  print("hello from wasm");\n  print(1 + 2);\n}\n`],
  ['loop', `fn main() {\n  let s = 0;\n  let i = 0;\n  while i < 100000 {\n    s = s + i;\n    i = i + 1;\n  }\n  print(s);\n}\n`],
  ['stdlib', `use std::math;\nfn main() {\n  print(math::sqrt(16.0));\n  print("a,b,c".count(","));\n}\n`],
  ['containers', `fn main() {\n  let a = [3, 1, 2];\n  a.sort_by(|x| x);\n  print(a);\n  let d = #{ "k": 1 };\n  d.merge(#{ "j": 2 });\n  print(d.entries());\n  print([1, 2, 3].reduce(0, |acc, x| acc + x));\n  print([1, 2].flat_map(|x| [x, x * 10]));\n}\n`],
  ['struct', `struct P {\n  x: int,\n  y: int,\n}\n\nfn main() {\n  let p = P { x: 3, y: 4 };\n  print(p.x * p.x + p.y * p.y);\n}\n`],
  ['recursion', `fn fib(n: int) -> int {\n  if n < 2 { return n; }\n  return fib(n - 1) + fib(n - 2);\n}\n\nfn main() {\n  print(fib(20));\n}\n`],
  ['exit-code', `fn main() -> int {\n  return 7;\n}\n`],
  ['syntax-error', `fn main() {\n  let = ;\n}\n`],
  ['runtime-error', `fn main() {\n  let a = [1];\n  print(a[5]);\n}\n`],
];

const dir = join(process.env.TEMP, 'rua-wasm-cases');
await mkdir(dir, { recursive: true });

let bad = 0;
const report = (ok, name, note) => {
  console.log(`${ok ? 'ok  ' : 'FAIL'}  ${name}${note ? `  ${note}` : ''}`);
  if (!ok) bad++;
};

for (const [name, src] of cases) {
  const path = join(dir, `${name}.rua`);
  await writeFile(path, src);

  const w = runSrc(src);
  const n = spawnSync(ruaExe, ['run', path], { encoding: 'utf8' });
  const nat = { code: n.status ?? -1, out: (n.stdout ?? '') + (n.stderr ?? '') };

  // 出错路径两侧的退出码和措辞本来就不同（wasm 侧加了"错误："前缀），
  // 只要求"都失败"。
  const ok = name.endsWith('error')
    ? w.code !== 0 && nat.code !== 0
    : w.code === nat.code && w.out === nat.out;

  report(ok, name, `wasm(${w.code}) native(${nat.code})`);
  if (!ok) {
    console.log(`  wasm  : ${JSON.stringify(w.out)}`);
    console.log(`  native: ${JSON.stringify(nat.out)}`);
  }
}

// 多模块：源码路径做不到（没有文件系统），必须走 .ruab 镜像。
{
  const mainSrc = `mod util;\n\nfn main() {\n  print(util::double(21));\n}\n`;
  await writeFile(join(dir, 'multi.rua'), mainSrc);
  await writeFile(join(dir, 'util.rua'), `pub fn double(x: int) -> int {\n  return x * 2;\n}\n`);

  const img = join(dir, 'multi.ruab');
  const e = spawnSync(ruaExe, ['export', join(dir, 'multi.rua'), '-o', img], { encoding: 'utf8' });
  if (e.status !== 0) {
    report(false, 'multi-module', `export 失败：${e.stdout}${e.stderr}`);
  } else {
    const w = runImage(await readFile(img));
    const n = spawnSync(ruaExe, ['run', img], { encoding: 'utf8' });
    const ok = w.code === (n.status ?? -1) && w.out === (n.stdout ?? '');
    report(ok, 'multi-module (image)', `wasm(${w.code}) native(${n.status})`);
    if (!ok) {
      console.log(`  wasm  : ${JSON.stringify(w.out)}`);
      console.log(`  native: ${JSON.stringify(n.stdout)}`);
    }
  }
}

// 连续两次调用：第二次不能残留第一次的输出。
runSrc('fn main() { print("first"); }');
const second = runSrc('fn main() { print("second"); }');
report(second.out === 'second\n', 'isolation', JSON.stringify(second.out));

console.log(bad === 0 ? '\n全部一致' : `\n${bad} 条不一致`);
process.exit(bad === 0 ? 0 : 1);
