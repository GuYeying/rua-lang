//! 对象字段的**内存布局**值多少：同样一条"读每个元素的 `fields[0]`"，
//! 一份把字段放在堆上（现在的 `Object`），一份内联在对象里。
//!
//! 这个基准不跑 VM、不跑字节码，只量"指针追一次"和"顺着走"的差别 ——
//! 目的是判断 ADR-088 剩下那 23–43 ns/元素到底是**指令**贵还是**布局**贵。
//!
//! `cargo run --release --example bench_layout [heap|inline|heap-copy|inline-copy]`

use std::time::Instant;

use rua_core::Value;

const N: usize = 200_000;
const REP: usize = 10;

/// 现在的形状：字段是一块单独的堆缓冲。
struct HeapObj {
    _desc: usize,
    _name: usize,
    fields: Vec<Value>,
}

/// 候选形状：字段内联在对象里，对象本身就在 arena 的连续区里。
struct InlineObj {
    _desc: usize,
    _name: usize,
    len: u8,
    fields: [Value; 4],
}

#[inline]
fn make_fields(i: usize) -> Vec<Value> {
    vec![
        Value::Int(i as i64),
        Value::Int(i as i64 * 2),
        Value::Bool(i % 3 == 0),
        Value::Int(i as i64 % 97),
    ]
}

fn build_heap() -> Vec<HeapObj> {
    (0..N)
        .map(|i| HeapObj {
            _desc: 0,
            _name: 0,
            fields: make_fields(i),
        })
        .collect()
}

fn build_inline() -> Vec<InlineObj> {
    let mut out = Vec::with_capacity(N);
    for i in 0..N {
        let f = make_fields(i);
        let mut buf = [Value::None, Value::None, Value::None, Value::None];
        for (k, v) in f.into_iter().enumerate() {
            buf[k] = v;
        }
        out.push(InlineObj {
            _desc: 0,
            _name: 0,
            len: 4,
            fields: buf,
        });
    }
    out
}

#[inline]
fn as_int(v: &Value) -> i64 {
    match v {
        Value::Int(n) => *n,
        Value::None => 0,
        _ => 1,
    }
}

fn main() {
    let which = std::env::args().nth(1).unwrap_or_else(|| "heap".to_string());
    let heap = build_heap();
    let inline = build_inline();

    let t = Instant::now();
    let mut sink = 0i64;
    for _ in 0..REP {
        match which.as_str() {
            // 只读字段：量"追指针"本身
            "heap" => {
                for o in &heap {
                    sink += as_int(&o.fields[0]);
                }
            }
            "inline" => {
                for o in &inline {
                    sink += as_int(&o.fields[0]);
                }
            }
            // 加上 VM 每批都要做的那件事：元素整体拷出来（融合内核的 `items: Vec<Value>`）
            "heap-copy" => {
                let items: Vec<Value> = heap
                    .iter()
                    .map(|o| Value::Int(as_int(&o.fields[0])))
                    .collect();
                for v in &items {
                    sink += as_int(v);
                }
            }
            "inline-copy" => {
                let items: Vec<Value> = inline
                    .iter()
                    .map(|o| Value::Int(as_int(&o.fields[0])))
                    .collect();
                for v in &items {
                    sink += as_int(v);
                }
            }
            other => {
                eprintln!("usage: bench_layout [heap|inline|heap-copy|inline-copy] (got {other})");
                return;
            }
        }
    }
    let us = t.elapsed().as_micros() / REP as u128;
    println!("{which} {us} us/round  (~{:.1} ns/element)  sink={sink}", us as f64 * 1000.0 / N as f64);
}