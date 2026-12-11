//! 把宿主导出的接口渲染成一份 `.ruai` 清单，打到 stdout。
//!
//! ```text
//! cargo run -p rua --example gen_api > docs/api.ruai
//! ```
//!
//! 这是**产物**，不是输入：编译器从不读它，删了照样能编译。它的用途只有
//! 三个 —— 人看、review 接口变更的 diff、喂给编辑器做参数提示。
//!
//! 换成你自己的宿主时，把 `__rua_ty_*` / `__RUA_DECL_*` 那几行换成你的
//! `declare(ext)` 就行：全量信息只在宿主进程里存在，所以导出也必须在
//! 宿主进程里做，`rua` CLI 看不到你的类型。

use rua::ExternalSymbols;

#[rua::ty]
struct Point {
    x: f64,
    y: f64,
    tag: String,
}

#[rua::func(name = "midpoint")]
fn midpoint(a: Point, b: Point) -> Point {
    Point {
        x: (a.x + b.x) / 2.0,
        y: (a.y + b.y) / 2.0,
        tag: format!("{}|{}", a.tag, b.tag),
    }
}

struct Conn {
    id: i64,
}

#[rua::handle]
impl Conn {
    fn id(&self) -> i64 {
        self.id
    }
}

fn main() {
    // ① 标准库：不装的话 `std.*` 在清单里全是未知名字
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);

    // ② 宿主自己的类型与函数 —— 这些就是编译期真实注册的那些调用
    __rua_ty_Point(&mut ext);
    let (name, params, ret) = __RUA_DECL_MIDPOINT;
    ext.declare_host_fn_full(name, params, ret);
    __rua_methods_Conn_declare(&mut ext);

    // ③ 声明完了，宿主知道自己接口的全貌
    ext.assume_complete = true;

    // ④ 渲染：纯字符串，不碰文件系统。写盘是调用方的事（重定向或 fs::write）
    print!("{}", ext.render_rua());
}
