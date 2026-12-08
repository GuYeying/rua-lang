// `rua-wasm` 的导出面。`WebAssembly.instantiate` 之后就是这份形状。
//
// 典型用法：
//
// ```ts
// const { instance } = await WebAssembly.instantiate(bytes, {});
// const ex = instance.exports as unknown as RuaExports;
//
// function runSource(src: string): { code: number; out: string } {
//   const b = new TextEncoder().encode(src);
//   const p = ex.rua_alloc(b.length);
//   new Uint8Array(ex.memory.buffer, p, b.length).set(b);
//   const code = ex.rua_run(b.length);
//   // 必须立刻 decode：下一次 run 会清空缓冲，指针也会失效。
//   const out = new TextDecoder().decode(
//     new Uint8Array(ex.memory.buffer, ex.rua_out_ptr(), ex.rua_out_len()),
//   );
//   return { code, out };
// }
// ```
export interface RuaExports {
  readonly memory: WebAssembly.Memory;

  /**
   * 要一块 `len` 字节的输入缓冲，返回它在 wasm 线性内存里的地址。
   *
   * 每次调用都会清空并重设长度。**拿到地址后立刻写**，中间不要再调本函数
   * （扩容会让旧地址失效）。
   */
  rua_alloc(len: number): number;

  /**
   * 把缓冲里前 `len` 字节当**源码**跑（单文件，`mod x;` 找不到别的文件）。
   *
   * 只在 `source` feature（默认开）下存在；`--no-default-features` 编出来的
   * 镜像里没有这个函数。
   */
  rua_run(len: number): number;

  /** 把缓冲里前 `len` 字节当 `.ruab` 镜像跑。多模块请走这个。 */
  rua_run_image(len: number): number;

  /** 输出的起始地址。下一次 `rua_run*` 之后失效。 */
  rua_out_ptr(): number;

  /** 输出的字节数（UTF-8）。 */
  rua_out_len(): number;
}
