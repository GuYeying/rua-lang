//! 编译期建"名字表 + 类型描述表"。
//!
//! 这两张表都是**全程序**的，和函数表一样是跨模块联合编译的产物：
//! 指令里只能放 32 位下标，名字与布局必须在编译期定死。
//!
//! descriptor 的寿命是进程级（`Box::leak`，设计文档 §6.5）：模块卸载不释放它，
//! 旧对象才能一直解释自己的字段布局。代价是每次编译泄漏几十字节 × 类型数，
//! 换来的是"热重载时旧对象不会读错字段"。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};

use rua_bytecode::CompileError;
use rua_core::descriptor::{
    ClassDescriptor, FieldDesc, GcLayout, MethodDesc, TypeKind,
};
use rua_core::span::{ModuleId, SymbolId};
use rua_core::value::{FuncRef, Kind, TypeId};

use rua_analysis::types::qualify_name;
use rua_analysis::KnownTypes;

const NO_REF_SLOTS: &[u32] = &[];
const NO_FINALIZER: Option<FuncRef> = None;

/// 名字表：字符串 → `SymbolId`。
///
/// 一次编译一张，全程序共用。`SymbolId` 是纯下标，所以这张表的顺序
/// 就是 `Unit.symbols` 的顺序 —— 两者必须一起产出。
#[derive(Default)]
pub struct Names {
    list: Vec<&'static str>,
    index: HashMap<String, u32>,
}

impl Names {
    /// 同名复用同一下标；新名字泄漏进进程（见模块文档）。
    pub fn intern(&mut self, name: &str) -> SymbolId {
        if let Some(&i) = self.index.get(name) {
            return SymbolId(i);
        }
        let leaked: &'static str = Box::leak(name.to_string().into_boxed_str());
        let i = self.list.len() as u32;
        self.list.push(leaked);
        self.index.insert(name.to_string(), i);
        SymbolId(i)
    }

    pub fn get(&self, name: &str) -> Option<SymbolId> {
        self.index.get(name).map(|&i| SymbolId(i))
    }

    pub fn name_of(&self, id: SymbolId) -> Option<&'static str> {
        self.list.get(id.0 as usize).copied()
    }

    pub fn into_vec(self) -> Vec<&'static str> {
        self.list
    }
}

/// 类型表：`模块::类型` 与裸类型名都能查到描述。
pub struct Types {
    pub descs: Vec<&'static ClassDescriptor>,
    /// key 有两种：`"game::entity::Player"` 与 `"Player"`。
    /// 裸名在跨模块重名时以后到者覆盖 —— v1 允许（重名本来就该避免）。
    index: HashMap<String, usize>,
    /// `(类型全名, 方法名)` → 首参类型全名（不含 `self`）。
    ///
    /// 只给运算符重载做静态检查：`p + q` 里 `q` 的类型要和 `add` 的
    /// `params[0]` 对得上。对不上时还会走进函数体，靠字段名撞上就静默算出
    /// 错的值 —— descriptor 里没有参数类型，只能在这里留一份。
    op_param: HashMap<(String, String), String>,
    /// `(enum 名, 变体名)` → `(类型下标, tag)`。
    ///
    /// **单独一张表，不塞进 `index`**：`Suit::Hearts` 是值不是类型，进了
    /// `index` 就等于让 `by_name("Suit::Hearts")` 命中一个"类型"，
    /// 那么 `as Suit::Hearts`、`let x: Suit::Hearts = ...` 都会被误放行。
    /// enum 名同时登记全名与末段（和 `index` 一致的规则）。
    enum_variant: HashMap<(String, String), (usize, u32)>,
    /// enum 的完整表（全名与末段各一份），给 emit 判断变体形状与写报错文案。
    ///
    /// `enum_variant` 只够定位 `(类型, tag)`；"这个变体是单元 / 元组 / 结构、
    /// 要几个载荷"必须回到声明本身。跨模块（`std.result` 的 `Result`）尤其
    /// 必要 —— 那些变体不在本模块的 `Symbols` 里。
    enum_infos: HashMap<String, rua_analysis::EnumInfo>,
}

impl Types {
    pub fn resolve(&self, path: &[String]) -> Option<usize> {
        self.index.get(&path.join("::")).copied().or_else(|| {
            (path.len() == 1)
                .then(|| self.index.get(&path[0]).copied())
                .flatten()
        })
    }

    pub fn by_name(&self, name: &str) -> Option<usize> {
        self.index.get(name).copied()
    }

    /// `Suit::Hearts` → `(类型下标, tag)`。`enum_name` 可写全名或末段。
    ///
    /// 先按 `(全名, 变体)` 查，再按 `(末段, 变体)` 查 —— 和 `index` 的双登记
    /// 对应，`mod a { enum Suit }` 里写 `Suit::Hearts` 只有后者能命中。
    pub fn enum_variant_of(&self, enum_name: &str, variant: &str) -> Option<(usize, u32)> {
        self.enum_variant
            .get(&(enum_name.to_string(), variant.to_string()))
            .copied()
            .or_else(|| {
                let short = enum_name.rsplit("::").next().unwrap_or(enum_name);
                self.enum_variant
                    .get(&(short.to_string(), variant.to_string()))
                    .copied()
            })
    }

    /// 变体的完整信息：`(类型下标, tag, 变体)`。
    ///
    /// `enum_variant_of` 只给 `(ti, tag)`，判断"单元 / 元组 / 结构、要几个载荷"
    /// 得回到声明。跨模块（`std.result` 的 `Result`）时本模块 `Symbols` 里
    /// 根本没有这个 enum，只能走这张全程序表。
    pub fn enum_variant_info(
        &self,
        enum_name: &str,
        variant: &str,
    ) -> Option<(usize, u32, &rua_analysis::VariantInfo)> {
        let (ti, tag) = self.enum_variant_of(enum_name, variant)?;
        let short = enum_name.rsplit("::").next().unwrap_or(enum_name);
        let info = self
            .enum_infos
            .get(enum_name)
            .or_else(|| self.enum_infos.get(short))?;
        info.variant(variant).map(|v| (ti, tag, v))
    }

    /// 这个类型下标是不是 enum。
    pub fn is_enum(&self, ti: usize) -> bool {
        self.descs
            .get(ti)
            .is_some_and(|d| d.kind == TypeKind::Enum)
    }

    /// `Ok` / `Err` 这种**裸变体名**：只认 `Result`。
    ///
    /// 它们是 prelude 里的名字（不写 `use` 也能用），所以 `symbols` / 模块
    /// 路径都指不到。限定在 `Result` 上是有意的：`match` 里的 `Ok` 不该
    /// 指到用户别的 enum 上去。
    pub fn result_variant(&self, variant: &str) -> Option<(usize, u32, &rua_analysis::VariantInfo)> {
        self.enum_variant_info("Result", variant)
    }

    pub fn len(&self) -> usize {
        self.descs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.descs.is_empty()
    }

    /// 运算符方法的第二个形参类型（不含 `self`）。没有标注时返回 `None`。
    pub fn op_param_of(&self, ty: &str, method: &str) -> Option<&str> {
        if let Some(s) = self.op_param.get(&(ty.to_string(), method.to_string())) {
            return Some(s.as_str());
        }
        // `ty` 可能是裸名（`Ty::Named("Vec2")`），而这张表的键是全名。
        // 退回末段匹配：同一个类型两种写法都要能查到，否则 `p + q` 的
        // 形参检查会静默跳过 —— 那正是它存在的理由。
        let short = ty.rsplit("::").next().unwrap_or(ty);
        self.op_param
            .iter()
            .find(|((t, m), _)| m == method && t.rsplit("::").next() == Some(short))
            .map(|(_, s)| s.as_str())
    }

    /// 两个类型名是否指同一个类型。
    ///
    /// 同一个类型在编译器里有两种写法：
    ///
    /// - 全名 `游戏::Vec2`：`qualify_name` 把签名里的标注拼成模块前缀；
    /// - 裸名 `Vec2`：`Ty::Named` 里字面量表达式的类型就是写下的那个名字。
    ///
    /// `impl Add for Vec2 { fn add(self, o: Vec2) }` 的形参走前者，`p + q` 的
    /// 右操作数走后者。直接比字符串会把两个完全相同的类型判成不匹配 ——
    /// 这不是类型错误，纯粹是同一根手指的两种叫法。
    ///
    /// 先按 `index` 解析成下标比（表里全名与末段都登记了），解析不出来才退回
    /// 末段比较：跨模块重名时末段可能撞车，但那时两边都不可解析，比字符串
    /// 至少不会凭空报错。
    pub fn same_type(&self, a: &str, b: &str) -> bool {
        if a == b {
            return true;
        }
        if let (Some(x), Some(y)) = (self.index.get(a), self.index.get(b)) {
            return x == y;
        }
        a.rsplit("::").next() == b.rsplit("::").next()
    }
}

/// 用户类型的 `type_id` 起点。`0x100` 段是内建（见 [`rua_analysis::Ty::type_id`]），
/// 从 `0x1000` 起留出足够距离 —— 进程里累加上千个类型也不会撞上内建。
const FIRST_USER_TYPE_ID: u32 = 0x1000;

/// 进程级类型号登记簿（ADR-032）。
///
/// **为什么必须有它**：热重载时新版 `Unit` 重新编译，如果 `type_id` 从 0 重发，
/// `Player` 会拿到一个新编号；而老对象还说自己"是 3"，新代码说 `Player` 是 4
/// —— `match`、`has`、`as` 全部落空。症状是"重载后血条消失了"，但报错位置离
/// 真正的原因很远。
///
/// **登记的是编号，不是 descriptor 本身**：descriptor 里的 `name` / `FieldDesc.name`
/// / `MethodDesc.name` 都是 `SymbolId` —— **本次编译符号表的下标**。把旧
/// descriptor 整个复用过来，`unit.symbol(..)` 在新 `Unit` 上就会读出别的名字，
/// 字段查找全乱。所以命中也重新建一份（用自己的符号表），只继承 `type_id`：
/// 地址变了没人依赖地址，编号稳定就够。
///
/// **键为什么带方法表指纹**：`MethodDesc.func` 是 `Unit` 内函数下标。两个程序里
/// 同名同布局的类型如果方法顺序不同，把它们当成同一个类型会让 `p.method()`
/// 调到别的函数上 —— 那比重新发号更糟（静默调错）。
/// 登记簿的键：`(全限定名, 布局哈希, 方法表指纹) → type_id`。
type TypeIdKey = (String, u64, u64);

static TYPE_IDS: LazyLock<Mutex<HashMap<TypeIdKey, u32>>> =
    LazyLock::new(Default::default);

/// 进程级类型号。单次编译时行为与"从 0 递增"完全等价：每个类型首次出现即
/// 分配，命中登记簿的复用旧号。
static NEXT_TYPE_ID: AtomicU32 = AtomicU32::new(FIRST_USER_TYPE_ID);

/// 取这个类型的 `type_id`：登记过就用旧的，没登记才发新号。
///
/// "查 + 发号 + 登记"整段在锁内：否则两个线程可能各发一个号给同一个类型，
/// 正是这套机制要消灭的那种不一致。
fn intern_type_id(key: TypeIdKey) -> u32 {
    let mut table = TYPE_IDS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&id) = table.get(&key) {
        return id;
    }
    let id = NEXT_TYPE_ID.fetch_add(1, Ordering::Relaxed);
    table.insert(key, id);
    id
}

/// 方法表指纹：按顺序算"名字 + has_self"。函数下标**不进**指纹 ——
/// 那正是可能错位的东西，而顺序一致时下标自然一致。
fn methods_fingerprint(ms: &[MethodDesc], names: &Names) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for m in ms {
        if let Some(n) = names.name_of(m.name) {
            for b in n.as_bytes().iter().chain(b"\0") {
                h ^= *b as u64;
                h = h.wrapping_mul(0x1000_0000_01b3);
            }
        }
        h ^= m.has_self as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// 布局哈希：字段名 + 顺序 + 标注。
///
/// v1 只算不校验（热重载还没做），但字段一旦进表就再也改不了算法，
/// 所以先按最终形态写：FNV-1a 逐字节。
fn layout_hash(fields: &[(String, String)]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (name, ty) in fields {
        for b in name.as_bytes().iter().chain(ty.as_bytes()).chain(b"\0") {
            h ^= *b as u64;
            h = h.wrapping_mul(0x1000_0000_01b3);
        }
    }
    h
}

/// 字段的 GC 分类。**必须先展开别名**（ADR-014）：`type I = int; struct S { x: I }`
/// 里 `x` 不是引用，按名字查会得到 `Object`，让 GC 白扫一遍。
fn kind_of_ty(ty: &rua_analysis::Ty) -> Kind {
    use rua_analysis::Ty;
    match ty {
        Ty::Bool => Kind::Bool,
        Ty::Int => Kind::Int,
        Ty::Float => Kind::Float,
        // `number` 现在只是静态标注，值只可能是 `Int` 或 `Float`（ADR-015）——
        // 8 字节内联，不是引用，GC 不该扫。
        Ty::Number => Kind::Int,
        Ty::Str => Kind::Str,
        Ty::Array | Ty::ArrayOf(_) => Kind::Array,
        Ty::Dict | Ty::DictOf(..) => Kind::Dict,
        _ => Kind::Object,
    }
}

/// `impl` 的 target 补上模块前缀，和 descriptor 的全名对齐。
fn qualify_target(logical: &str, target: &str) -> String {
    if logical.is_empty() {
        target.to_string()
    } else {
        format!("{logical}::{target}")
    }
}

/// 按全名查表；查不到时按末段回退，且只有末段唯一对应一个类型才认。
fn lookup<'a, T>(
    map: &'a HashMap<String, T>,
    short_to_full: &HashMap<String, Vec<String>>,
    full: &str,
) -> Option<&'a T> {
    if let Some(v) = map.get(full) {
        return Some(v);
    }
    let short = full.rsplit("::").next().unwrap_or(full);
    match short_to_full.get(short).map(|v| v.as_slice()) {
        Some([one]) => map.get(one),
        _ => None,
    }
}

/// 建全程序类型表。
///
/// 顺序很重要：`impl` 方法要先有全局函数下标，所以调用方必须先把函数表定下来。
/// `modules` 是 `(逻辑路径, 符号表)`；单模块编译时路径传空串。
pub fn build(
    modules: &[(&str, &rua_analysis::Symbols)],
    by_module: &HashMap<(String, String), usize>,
) -> Result<(Types, Names), CompileError> {
    let mut names = Names::default();
    let mut descs: Vec<&'static ClassDescriptor> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    // 用户类型的 `type_id` 由进程级计数器发（ADR-032），**不再等于 `descs` 下标**。
    // 两者的分工：`NewObject` 的 `aux` 是本次编译的下标，`IsType` / `reflect.*`
    // 的 `type_id` 是全局编号；`Unit::type_at` 按下标取，`Unit::type_by_id` 按编号取。

    // 全程序 impl 表：类型全名 → [(方法名, 全局下标, 是否带 self)]
    //
    // 键用全名：跨模块同名类型（`geo1::Vec2` / `geo2::Vec2`）的方法各归各的。
    // `impl` 写在别的模块、target 只写末段的情况，查表时按末段回退。
    let mut methods: HashMap<String, Vec<(String, usize, bool)>> = HashMap::new();
    for (logical, symbols) in modules {
        for imp in &symbols.impls {
            let full = qualify_target(logical, &imp.target);
            for md in &imp.methods {
                let key = (logical.to_string(), format!("{}::{}", imp.target, md.name));
                if let Some(&idx) = by_module.get(&key) {
                    methods
                        .entry(full.clone())
                        .or_default()
                        .push((md.name.clone(), idx, md.has_self));
                }
            }
        }
    }

    // 同一遍扫法，第二张表：类型全名 → [trait 末段]。
    //
    // 这就是"全程序 impl 表"：`build` 拿到的 `modules` 已经是全图的，所以
    // `impl Shape for Sq` 写在哪个模块都能归到 `Sq` 名下。
    //
    // 必须在建 descriptor **之前**拿到 —— descriptor 是 `Box::leak` 的
    // `&'static`，编到一半再补就改不动了。
    let mut traits_of: HashMap<String, Vec<String>> = HashMap::new();
    for (logical, symbols) in modules {
        for imp in &symbols.impls {
            let Some(t) = &imp.trait_name else { continue };
            let full = qualify_target(logical, &imp.target);
            let tshort = t.rsplit("::").next().unwrap_or(t);
            let list = traits_of.entry(full).or_default();
            if !list.iter().any(|n| n == tshort) {
                list.push(tshort.to_string());
            }
        }
    }

    // 运算符重载的首参类型：`impl Add for Vec2 { fn add(self, o: Vec2) }` 的
    // 第二个形参。静态检查 `p + q` 时要知道 `q` 该是什么类型。
    let known = KnownTypes::default();
    let mut op_param: HashMap<(String, String), String> = HashMap::new();
    for (logical, symbols) in modules {
        for imp in &symbols.impls {
            let target = qualify_target(logical, &imp.target);
            for md in &imp.methods {
                let Some(Some(first)) = md.params.first() else {
                    continue;
                };
                // `o: Vec2` 里的 `Vec2` 是相对 `impl` 所在模块与 target 作用域的
                let full = qualify_name(&first.name, logical, &imp.target, symbols, &known);
                op_param.insert((target.clone(), md.name.clone()), full);
            }
        }
    }

    // 第一遍：只登记名字与下标，好让字段类型能引用到别的类型。
    //
    // 下标必须是"这个类型最终会在 descs 里的位置"，也就是 == pending 的当前长度；
    // 用 `descs.len()` 会全是 0（descs 要到第二遍才填），那是很难查的错位。
    let mut pending: Vec<(usize, String, String, String, Pending<'_>)> = Vec::new();
    let mut enum_variant: HashMap<(String, String), (usize, u32)> = HashMap::new();
    let mut enum_infos: HashMap<String, rua_analysis::EnumInfo> = HashMap::new();
    for (mi, (logical, symbols)) in modules.iter().enumerate() {
        // 按**名字排序**再建表：`symbols.structs` / `enums` 是 `HashMap`，
        // 直接迭代的顺序每个进程都不一样，于是同一份源码编两次产物字节不同。
        // 下标本身怎么排都自洽（`NewObject.aux` 是"本次编译的下标"），
        // 但必须每次排成同一个样子 —— 否则缓存键、跨平台的产物一致性、
        // AOT 的增量比较全部无从谈起。
        let mut structs: Vec<_> = symbols.structs.iter().collect();
        structs.sort_by(|a, b| a.0.cmp(b.0));
        for (name, info) in structs {
            let (short, full) = split_name(logical, name);
            let at = pending.len();
            index.insert(full.clone(), at);
            index.insert(name.clone(), at);
            index.insert(short.clone(), at);
            pending.push((mi, logical.to_string(), short, full, Pending::Struct(info)));
        }
        let mut enums: Vec<_> = symbols.enums.iter().collect();
        enums.sort_by(|a, b| a.0.cmp(b.0));
        for (name, info) in enums {
            let (short, full) = split_name(logical, name);
            let at = pending.len();
            index.insert(full.clone(), at);
            index.insert(name.clone(), at);
            index.insert(short.clone(), at);
            // 变体不进 `index`（见 `Types::enum_variant` 的说明），单独一张表。
            // 全名与末段各登一次，和类型的双登记对齐。
            for v in &info.variants {
                enum_variant.insert((full.clone(), v.name.clone()), (at, v.tag));
                enum_variant.insert((short.clone(), v.name.clone()), (at, v.tag));
            }
            enum_infos.insert(full.clone(), info.clone());
            enum_infos.insert(short.clone(), info.clone());
            pending.push((mi, logical.to_string(), short, full, Pending::Enum(info)));
        }
    }

    // 末段 → 全名（可能多个）。`impl` 的 target 只写末段、类型却住在别的
    // 模块时，靠这张表回退；末段不唯一就不猜。
    let mut short_to_full: HashMap<String, Vec<String>> = HashMap::new();
    for (_, _, short, full, _) in &pending {
        short_to_full
            .entry(short.clone())
            .or_default()
            .push(full.clone());
    }

    // 第二遍：真正建 descriptor
    for (mi, _logical, _short, full, unit) in pending {
        let aliases = &modules[mi].1.aliases;
        let (fields, raw, kind, variants) = match unit {
            Pending::Struct(info) => {
                let fields: Vec<FieldDesc> = info
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(i, f)| FieldDesc {
                        name: names.intern(&f.name),
                        offset: (i as u32) * 16,
                        // 别名先展开再分类：`type I = int; struct S { x: I }` 的 `x` 不是引用
                        kind: kind_of_ty(&rua_analysis::TyRef::resolve(&f.ty, aliases).ty),
                    })
                    .collect();
                let raw: Vec<(String, String)> = info
                    .fields
                    .iter()
                    .map(|f| (f.name.clone(), f.ty.name.clone()))
                    .collect();
                (fields, raw, TypeKind::Struct, Vec::new())
            }
            Pending::Enum(info) => {
                // 字段区 = `$tag` + 所有变体的载荷字段。载荷字段**按名字去重**：
                // `A { x }` 与 `B { x }` 共享一个 offset，`Msg::Move(1, 2)` 的
                // `$0` 和 `Msg::Resize(3, 4)` 的 `$0` 也是同一个。
                //
                // 不做真正的 union（不按"最大变体"裁剪）是刻意的：descriptor
                // 描述的是整个类型，字段名必须能被 `GetFieldDyn` 找到，而
                // 同一个 offset 属于哪个变体在 descriptor 里表达不了。代价是
                // 空间等于各变体载荷之和，换的是零歧义。
                let mut fields = vec![FieldDesc {
                    name: names.intern("$tag"),
                    offset: 0,
                    kind: Kind::Int,
                }];
                let mut used: Vec<String> = vec!["$tag".to_string()];
                // 变体名与 arity 先入 hash：增删、重排、改载荷个数都等于改 ABI
                let mut raw: Vec<(String, String)> = vec![("$tag".to_string(), "int".to_string())];
                // 运行期可查的变体表：宿主造 `Err("...")` 靠它把名字翻成 tag。
                let vs: Vec<rua_core::descriptor::VariantDesc> = info
                    .variants
                    .iter()
                    .map(|v| rua_core::descriptor::VariantDesc {
                        name: names.intern(&v.name),
                        tag: v.tag,
                    })
                    .collect();
                for v in &info.variants {
                    raw.push((format!("${}", v.name), format!("#{}", v.shape.arity())));
                }
                for v in &info.variants {
                    for i in 0..v.shape.arity() {
                        let Some(fname) = v.shape.field_name(i) else {
                            continue;
                        };
                        if used.contains(&fname) {
                            continue;
                        }
                        used.push(fname.clone());
                        // 同名不同型（`A { x: int }` / `B { x: string }`）只能退成
                        // Object；干脆一律 Object —— GC 按 `ref_slots` 扫，
                        // 不看这个字段，宽松一点不会漏扫。
                        fields.push(FieldDesc {
                            name: names.intern(&fname),
                            offset: (fields.len() as u32) * 16,
                            kind: Kind::Object,
                        });
                        let ty = v
                            .shape
                            .field_ty(i)
                            .map(|t| t.name.clone())
                            .unwrap_or_default();
                        raw.push((fname, ty));
                    }
                }
                (fields, raw, TypeKind::Enum, vs)
            }
        };

        let ms: Vec<MethodDesc> = lookup(&methods, &short_to_full, &full)
            .map(|list| {
                list.iter()
                    .map(|(n, idx, has_self)| MethodDesc {
                        name: names.intern(n),
                        func: FuncRef(*idx as u32),
                        has_self: *has_self,
                    })
                    .collect()
            })
            .unwrap_or_default();

        // `has` / `dyn` 模式查的就是这张表。空 `impl` 也要记 ——
        // 没有方法的 trait（标记 trait）一样是"实现了"。
        let trs: Vec<rua_core::descriptor::TraitImpl> = lookup(&traits_of, &short_to_full, &full)
            .map(|list| {
                list.iter()
                    .map(|t| rua_core::descriptor::TraitImpl {
                        trait_sym: names.intern(t),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let layout = layout_hash(&raw);
        let shapes = methods_fingerprint(&ms, &names);
        let type_id = intern_type_id((full.clone(), layout, shapes));
        let desc = ClassDescriptor {
            type_id: TypeId(type_id),
            kind,
            name: names.intern(&full),
            size: (fields.len() as u32) * 16,
            layout_hash: layout,
            module: ModuleId(mi as u32),
            fields: Box::leak(fields.into_boxed_slice()),
            variants: Box::leak(variants.into_boxed_slice()),
            methods: Box::leak(ms.into_boxed_slice()),
            traits: Box::leak(trs.into_boxed_slice()),
            gc_layout: GcLayout {
                may_cycle: true,
                ref_slots: NO_REF_SLOTS,
            },
            finalizer: NO_FINALIZER,
        };
        descs.push(Box::leak(Box::new(desc)));
    }

    Ok((
        Types {
            descs,
            index,
            op_param,
            enum_variant,
            enum_infos,
        },
        names,
    ))
}

/// 待建 descriptor 的一个单位：struct 或 enum。
///
/// 两者在 descriptor 层面的差别只在字段怎么来，方法表 / trait 表 / 名字登记
/// 走完全一样的路，所以用同一个 `pending` 队列，避免两份几乎相同的循环。
enum Pending<'a> {
    Struct(&'a rua_analysis::StructInfo),
    Enum(&'a rua_analysis::EnumInfo),
}

impl Types {
    /// 把宿主导出的结构补进类型表 —— 脚本侧不用再声明一份 `struct`。
    ///
    /// 字段偏移、`size`、`layout_hash` 都按脚本对象的规则算（每字段 16 字节，
    /// 顺序即声明顺序），和 `build` 给脚本 struct 算的完全一样 —— 所以脚本侧
    /// `P { x: 1 }` 构造出来的对象，宿主 `RuaTy::from_value` 能直接按字段读。
    ///
    /// 只补**脚本里没有**的名字：脚本自己声明的优先，那是它真正的布局来源。
    ///
    /// 方法表留空：宿主方法不在 `Unit.functions` 里，运行期由 `Vm` 的
    /// `type_methods` 接住；编译期那条路走 `is_host_method` → `CallMethodDyn`，
    /// 不查 descriptor。
    pub(crate) fn add_externals(
        &mut self,
        classes: &[(String, Vec<rua_analysis::FieldInfo>)],
        names: &mut Names,
    ) {
        for (name, fields) in classes {
            let short = name.rsplit("::").next().unwrap_or(name).to_string();
            if self.index.contains_key(name) || self.index.contains_key(&short) {
                continue;
            }
            // 外部类型没有别名表：`#[rua::ty]` 声明时别名已经展开过。
            let no_aliases = std::collections::HashMap::new();
            let descs: Vec<FieldDesc> = fields
                .iter()
                .enumerate()
                .map(|(i, f)| FieldDesc {
                    name: names.intern(&f.name),
                    offset: (i as u32) * 16,
                    kind: kind_of_ty(&rua_analysis::TyRef::resolve(&f.ty, &no_aliases).ty),
                })
                .collect();
            let raw: Vec<(String, String)> = fields
                .iter()
                .map(|f| (f.name.clone(), f.ty.name.clone()))
                .collect();
            let layout = layout_hash(&raw);
            let type_id = intern_type_id((name.clone(), layout, 0));
            let desc = ClassDescriptor {
                type_id: TypeId(type_id),
                kind: TypeKind::Struct,
                name: names.intern(name),
                size: (descs.len() as u32) * 16,
                layout_hash: layout,
                module: ModuleId(0),
                fields: Box::leak(descs.into_boxed_slice()),
                variants: &[],
                methods: &[],
                traits: &[],
                gc_layout: GcLayout {
                    may_cycle: true,
                    ref_slots: NO_REF_SLOTS,
                },
                finalizer: NO_FINALIZER,
            };
            let idx = self.descs.len();
            self.descs.push(Box::leak(Box::new(desc)));
            self.index.insert(name.clone(), idx);
            if short != *name {
                self.index.insert(short, idx);
            }
        }
    }

    /// 把宿主句柄登记成"零字段类型"。
    ///
    /// 句柄**不是** struct：字段表为空，静态检查阶段 `is_struct` 不认它，所以
    /// 脚本写不出 `Chunk { … }`。它进 `Unit.types` 只有一个目的 —— 给
    /// `as Chunk` 一个运行期能比的编号（`Op::IsType` 的载荷是 `type_id`）。
    ///
    /// 布局哈希用哨兵 `u64::MAX`，和真实的零字段 struct 区分开：后者是
    /// `layout_hash(&[])`，如果撞号，`#[rua::ty] struct Empty {}` 和
    /// `handle Empty` 就会共用一个 `type_id`，`as` 分不开。
    pub(crate) fn add_handles(&mut self, handles: &[String], names: &mut Names) {
        for name in handles {
            let short = name.rsplit("::").next().unwrap_or(name).to_string();
            if self.index.contains_key(name) || self.index.contains_key(&short) {
                continue;
            }
            let type_id = intern_type_id((name.clone(), u64::MAX, 0));
            let desc = ClassDescriptor {
                type_id: TypeId(type_id),
                kind: TypeKind::Handle,
                name: names.intern(name),
                size: 0,
                layout_hash: u64::MAX,
                module: ModuleId(0),
                fields: &[],
                variants: &[],
                methods: &[],
                traits: &[],
                gc_layout: GcLayout {
                    may_cycle: true,
                    ref_slots: NO_REF_SLOTS,
                },
                finalizer: NO_FINALIZER,
            };
            let idx = self.descs.len();
            self.descs.push(Box::leak(Box::new(desc)));
            self.index.insert(name.clone(), idx);
            if short != *name {
                self.index.insert(short, idx);
            }
        }
    }
}

/// `mod a` 里的 `Point` → `("Point", "a::Point")`。
fn split_name(logical: &str, name: &str) -> (String, String) {
    let full = if logical.is_empty() {
        name.to_string()
    } else {
        format!("{logical}::{name}")
    };
    let short = name.rsplit("::").next().unwrap_or(name).to_string();
    (short, full)
}
