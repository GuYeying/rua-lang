//! 过程宏：把 Rust 函数、trait、类型导出成脚本能用的绑定。
//!
//! 五个入口：
//! - `#[rua::func]`：自由函数 → 宿主包装 + 声明三元组 + `install(vm)`。
//!   参数写成 `impl Trait` 或 `C: Trait` 时，包装里换成 `RuaObj`，
//!   由 `interface` 生成的 impl 接住。
//! - `#[rua::func(method = "int.abs")]`：同一个函数**额外**挂成某个类型的方法。
//!   只给内建类型用 —— `int` / `string` 这些没有 Rust 类型可写 `impl`。
//! - `#[rua::interface]`：trait → `__rua_interface_<Trait>(ext)`（交给分析器的形状）
//!   + `impl Trait for RuaObj`（让脚本对象能当 Rust 侧的 `T: Trait` 用）。
//! - `#[rua::ty]`：struct → `__rua_ty_<Name>(ext)` + `impl RuaTy`（字段双向映射）。
//! - `#[rua::impls]`：固有 `impl` 块 → `__rua_methods_<Type>` / `…_declare`。
//!   类型从 `impl` 的 self type 推，不用手写字符串。
//! - `#[rua::module]`：一组绑定 → 一对 `declare(ext)` / `install(vm)`。
//!
//! **没有接口文件**：形状由 `declare_trait` / `declare_struct` / `declare_host_fn_full`
//! 直接写进分析器的表。不落盘，也不需要编辑器和宿主之间传一份文本。
//!
//! 类型映射：
//! `i64 → int`、`f64 → float`、`bool → bool`、`&str / String → string`、
//! `Value → any`、`() → 无返回值`；
//! 参数侧没有 `Option` / `Result`，返回值侧 `Option<T> → T?`、
//! `Result<T, E> → Result<T, string>`（`E: Display`，错误变成脚本能 `match` 的值）。

// Windows MSVC 下 proc-macro crate 会往 stderr 打链接器信息，噪音，屏蔽掉。
#![allow(linker_messages)]

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Ts;
use quote::{format_ident, quote, ToTokens};
use syn::{
    spanned::Spanned, FnArg, GenericArgument, ItemFn, ItemTrait, Pat, PathArguments, ReturnType,
    TraitItem, Type,
};

// ---------------------------------------------------------------------------
// interface：trait 导出
// ---------------------------------------------------------------------------

#[proc_macro_attribute]
pub fn interface(attr: TokenStream, item: TokenStream) -> TokenStream {
    let tr = syn::parse_macro_input!(item as ItemTrait);
    let module = match parse_module_opt(attr, "#[rua::interface]") {
        Ok(m) => m,
        Err(e) => return e.to_compile_error().into(),
    };
    match expand_interface(&tr, module.as_deref()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_interface(tr: &ItemTrait, module: Option<&str>) -> syn::Result<Ts> {
    let name = &tr.ident;
    let reg_name = format_ident!("__rua_interface_{}", name);

    // 三种语言里没有的东西，早点说清楚，别指望生成的 impl 报一句难懂的错。
    // 超 trait 见下面 `super_lits`：只导出给静态检查用，Rua 的 trait 本身没有继承
    // 语义（`dyn A` 值上仍然只按方法名查）。
    if !tr.generics.params.is_empty() {
        return Err(syn::Error::new(
            tr.generics.span(),
            "`#[rua::interface]` does not support generic traits: the only parameterized types in Rua are array/dict/Result",
        ));
    }
    // `where` 单独出现时上面的 `params` 是空的，得单独拦 —— 否则会被静默忽略，
    // 宿主以为自己约束生效了。
    if let Some(w) = &tr.generics.where_clause {
        return Err(syn::Error::new(
            syn::spanned::Spanned::span(w),
            "`#[rua::interface]` does not support `where` clauses: a Rua trait holds only methods",
        ));
    }

    let mut decl_entries = Vec::new();
    let mut impl_methods = Vec::new();

    // 超 trait：只参与静态检查（`impl A for X` 要求 X 也实现每个 super）。
    // 运行期不做检查 —— `has` / `as` / 方法调用都只按方法名走。
    let mut super_lits: Vec<syn::LitStr> = Vec::new();
    for s in &tr.supertraits {
        let syn::TypeParamBound::Trait(tb) = s else {
            return Err(syn::Error::new(
                s.span(),
                "supertraits of `#[rua::interface]` may only be plain trait bounds (lifetime bounds are not supported)",
            ));
        };
        if let Some(seg) = tb.path.segments.last() {
            // 只取末段：`crate::A` / `super::A` 在 Rua 侧都写成裸名。
            // 模块内的超 trait 跟着带前缀（`demo::B`）—— `#[rua::module]` 给这个
            // trait 自己也加了前缀，两头不齐的话静态核对会找不到 super。
            let sname = script_type_name(module, &seg.ident.to_string());
            super_lits.push(syn::LitStr::new(&sname, proc_macro2::Span::call_site()));
        }
    }

    for item in &tr.items {
        let m = match item {
            TraitItem::Fn(m) => m,
            // 关联类型 / 关联常量：Rua 的 trait 只有方法，早点点名比让生成的 impl
            // 报一句"associated type 没定义"好读。
            TraitItem::Type(t) => {
                return Err(syn::Error::new(
                    t.span(),
                    "`#[rua::interface]` does not support associated types: a Rua trait holds only methods",
                ));
            }
            TraitItem::Const(c) => {
                return Err(syn::Error::new(
                    c.span(),
                    "`#[rua::interface]` does not support associated constants: a Rua trait holds only methods",
                ));
            }
            other => {
                return Err(syn::Error::new(
                    other.span(),
                    "`#[rua::interface]` supports methods only",
                ));
            }
        };
        // 默认方法不进脚本契约：实现在 Rust 侧，`impl Trait for RuaObj` 靠 trait
        // 默认体自动拿到，不需要也不该让脚本去实现。脚本侧看不到这个方法；
        // 宿主调 `self.hello()` 时走默认体，默认体里再回调脚本已实现的方法。
        if m.default.is_some() {
            continue;
        }
        let mname = &m.sig.ident;

        if !m.sig.generics.params.is_empty() {
            return Err(syn::Error::new(
                m.sig.generics.span(),
                "`#[rua::interface]` does not support generic methods: Rua trait methods take no type parameters",
            ));
        }
        if let Some(w) = &m.sig.generics.where_clause {
            return Err(syn::Error::new(
                syn::spanned::Spanned::span(w),
                "`#[rua::interface]` does not support `where` clauses on methods: Rua trait methods take no type parameters",
            ));
        }

        let mut params = Vec::new();
        let mut recv = None;
        for (i, arg) in m.sig.inputs.iter().enumerate() {
            match arg {
                FnArg::Receiver(r) => {
                    if i != 0 {
                        return Err(syn::Error::new(r.span(), "`self` must be the first parameter"));
                    }
                    // `&self` / `&mut self` / `self` 都收。Rua 的对象住在 GC 堆上，
                    // 脚本方法本来就能直接改字段；`&mut` 在这里只是 Rust 侧的独占承诺，
                    // 两个适配器指向同一对象时它并不成立 —— 但"改得到"这件事是真的。
                    recv = Some(if r.reference.is_some() {
                        if r.mutability.is_some() {
                            quote!(&mut self)
                        } else {
                            quote!(&self)
                        }
                    } else {
                        quote!(self)
                    });
                }
                FnArg::Typed(t) => {
                    let Pat::Ident(id) = &*t.pat else {
                        return Err(syn::Error::new(
                            t.pat.span(),
                            "parameters must be written `name: type` (no pattern destructuring)",
                        ));
                    };
                    params.push((id.ident.clone(), (*t.ty).clone()));
                }
            }
        }
        let Some(recv) = recv else {
            return Err(syn::Error::new(
                m.sig.span(),
                "`#[rua::interface]` supports instance methods only (first parameter `self`)",
            ));
        };

        // 分析器那张表要的形状：`(方法名, 参数类型串, 返回类型串)`，接收者占第一个位置
        let mut param_strs: Vec<Ts> = vec![quote!("self")];
        for (_, ty) in &params {
            param_strs.push(ty_str_expr(&map_ty(ty)?));
        }
        let ret_expr = match ret_ty(&m.sig.output)? {
            None => quote!(::core::option::Option::<&str>::None),
            Some(r) => {
                let s = ty_str_expr(&r);
                quote!(::core::option::Option::Some(#s))
            }
        };
        let mname_s = mname.to_string();
        decl_entries.push(quote!((
            #mname_s,
            (&[#(#param_strs),*]) as &[&str],
            #ret_expr
        )));

        impl_methods.push(impl_method(name, mname, recv, &params, &m.sig.output)?);
    }

    let name_s = script_type_name(module, &name.to_string());
    let name_lit = syn::LitStr::new(&name_s, name.span());

    Ok(quote! {
        #tr

        /// 把 trait 的形状交给分析器：脚本里 `impl Trait for X` 的检查靠这张表。
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #reg_name(ext: &mut ::rua::ExternalSymbols) {
            ext.declare_trait_with_supers(#name_s, &[#(#super_lits),*], &[#(#decl_entries),*]);
        }

        impl ::rua::bridge::RuaInterface for dyn #name {
            const SCRIPT_NAME: &'static str = #name_lit;
        }

        impl #name for ::rua::bridge::RuaObj {
            #(#impl_methods)*
        }
    })
}

/// `Option<Option<T>>` 这类嵌套在绑定里没有对应写法：脚本只有一层 `T?`，
/// `Result` 也只有一层。展开期就拒，别让它落到 `pack_one` 的运行期 panic。
fn reject_nested(m: &Map, span: proc_macro2::Span) -> syn::Result<()> {
    let (Map::Opt(inner) | Map::Res(inner)) = m else {
        return Ok(());
    };
    if matches!(**inner, Map::Opt(_) | Map::Res(_)) {
        return Err(syn::Error::new(
            span,
            "`Option` / `Result` cannot nest: the script side has one level of `T?` and one level of `Result`",
        ));
    }
    reject_nested(inner, span)
}

fn impl_method(
    tr: &syn::Ident,
    mname: &syn::Ident,
    recv: Ts,
    params: &[(syn::Ident, Type)],
    output: &ReturnType,
) -> syn::Result<Ts> {
    let mut sig_inputs: Vec<Ts> = vec![recv];
    let mut pack = Vec::new();
    for (id, ty) in params {
        sig_inputs.push(quote!(#id: #ty));
        let m = map_ty(ty)?;
        reject_nested(&m, syn::spanned::Spanned::span(ty))?;
        pack.push(pack_arg(&m, id));
    }
    // 返回类型照抄 trait 声明 —— impl 的签名必须和 trait 逐字一致。
    let out_ty: Ts = match output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, t) => quote!(#t),
    };
    let ret_m = ret_ty(output)?;
    if let Some(m) = &ret_m {
        reject_nested(m, syn::spanned::Spanned::span(output))?;
    }
    let unpack = match &ret_m {
        None => quote!(let _ = __out;),
        Some(m) => unpack_expr(m, tr, mname),
    };
    let mname_s = mname.to_string();
    let tr_s = tr.to_string();

    Ok(quote! {
        fn #mname(#(#sig_inputs),*) -> #out_ty {
            let __args: ::std::vec::Vec<::rua::Value> = ::std::vec![#(#pack),*];
            let __out = self.call(#mname_s, __args)
                .unwrap_or_else(|e| panic!("{}::{}{}", #tr_s, #mname_s, format!(" failed in the script: {e}")));
            #unpack
        }
    })
}

/// `Value` → trait 方法声明的 Rust 返回类型。
fn unpack_expr(m: &Map, tr: &syn::Ident, mn: &syn::Ident) -> Ts {
    let msg = format!("the return value of {tr}::{mn}");
    match m {
        Map::Int => quote!(match &__out {
            ::rua::Value::Int(i) => *i,
            other => panic!("{} is not int, got {:?}", #msg, other.kind()),
        }),
        Map::Float => quote!(match &__out {
            ::rua::Value::Float(f) => *f,
            other => panic!("{} is not float, got {:?}", #msg, other.kind()),
        }),
        Map::Bool => quote!(match &__out {
            ::rua::Value::Bool(b) => *b,
            other => panic!("{} is not bool, got {:?}", #msg, other.kind()),
        }),
        Map::OwnedStr | Map::Str => quote!(
            self.expect_text(&__out)
                .unwrap_or_else(|| panic!("{} is not string", #msg))
        ),
        Map::Value => quote!(__out),
        Map::Opt(t) => {
            let want = rua_ty(t);
            let arm = match &**t {
                Map::Int => quote!(::rua::Value::Int(i) => Some(*i)),
                Map::Float => quote!(::rua::Value::Float(f) => Some(*f)),
                Map::Bool => quote!(::rua::Value::Bool(b) => Some(*b)),
                Map::OwnedStr | Map::Str => {
                    quote!(::rua::Value::Str(_) => Some(self.expect_text(&__out).unwrap()))
                }
                Map::Value => quote!(v => Some(v.clone())),
                Map::Ty(ty) | Map::Handle(ty) => quote!(v => Some(self.unpack_of::<#ty>(v))),
                Map::Seq(t, _) | Map::Dict(t, _) => {
                    quote!(v => Some(self.unpack_of::<#t>(v)))
                }
                _ => quote!(v => panic!("a nested Option in a trait method is not supported yet")),
            };
            quote!(match &__out {
                ::rua::Value::None => None,
                #arm,
                other => panic!("{} is not {}?, got {:?}", #msg, #want, other.kind()),
            })
        }
        // 脚本侧的 `Result` 是普通 enum：`$tag` 0=Ok、1=Err，载荷在 `$0`。
        // `Err` 只有字符串，`E` 靠 `From<String>` 还原（和普通函数同一条口径）。
        Map::Res(t) => {
            let inner = match &**t {
                Map::Int => quote!(::rua::Value::Int(i) => *i),
                Map::Float => quote!(::rua::Value::Float(f) => *f),
                Map::Bool => quote!(::rua::Value::Bool(b) => *b),
                Map::OwnedStr | Map::Str => {
                    quote!(::rua::Value::Str(_) => self.expect_text(&__p).unwrap())
                }
                Map::Value => quote!(v => v.clone()),
                Map::Ty(ty) => quote!(v => self.unpack_of::<#ty>(v)),
                Map::Seq(t, _) | Map::Dict(t, _) => quote!(v => self.unpack_of::<#t>(v)),
                _ => quote!(v => panic!("a nested Result in a trait method is not supported yet")),
            };
            quote!({
                let __tag = self.field_of(&__out, "$tag");
                let __p = self
                    .field_of(&__out, "$0")
                    .unwrap_or_else(|| panic!("{} is not a Result (no `$0`)", #msg));
                if let ::core::option::Option::Some(::rua::Value::Int(0)) = __tag {
                    ::std::result::Result::Ok(match &__p {
                        #inner,
                        other => panic!("{} has the wrong Ok payload type, got {:?}", #msg, other.kind()),
                    })
                } else if let ::core::option::Option::Some(::rua::Value::Int(1)) = __tag {
                    let __e = self.expect_text(&__p).unwrap_or_default();
                    ::std::result::Result::Err(::std::convert::From::from(__e))
                } else {
                    panic!("{} is not a Result (bad `$tag`)", #msg)
                }
            })
        }
        Map::Ty(t) | Map::Handle(t) => quote!(self.unpack_of::<#t>(&__out)),
        Map::Seq(t, _) | Map::Dict(t, _) => quote!(self.unpack_of::<#t>(&__out)),
    }
}

// ---------------------------------------------------------------------------
// module：把一组 `#[rua::func]` 聚成一对 declare / install
// ---------------------------------------------------------------------------

#[proc_macro_attribute]
pub fn module(attr: TokenStream, item: TokenStream) -> TokenStream {
    let m = syn::parse_macro_input!(item as syn::ItemMod);
    let mut tag: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            tag = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else {
            Err(meta.error("unknown option (only name is supported)"))
        }
    });
    if let Err(e) = syn::parse::Parser::parse(parser, attr) {
        return e.into_compile_error().into();
    }
    match expand_module(&m, tag.as_deref()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `mod demo { #[rua::func] fn twice(...) }` →
/// `__rua_demo_declare(ext)` + `__rua_demo_install(vm)`。
///
/// 不解析成员函数，只按命名约定引用 `#[rua::func]` 生成的三件套
/// （`__RUA_DECL_X` / `__rua_install_x`）—— 内层属性会在本宏之后展开。
/// 成员的 `#[cfg]` 原样带到调用点，`feature` 关掉时那一行跟着消失。
fn expand_module(m: &syn::ItemMod, tag: Option<&str>) -> syn::Result<Ts> {
    let mut m = m.clone();
    let mod_ident = m.ident.clone();
    let tag = tag.map(str::to_string).unwrap_or_else(|| mod_ident.to_string());
    let declare = format_ident!("__rua_{}_declare", tag);
    let install = format_ident!("__rua_{}_install", tag);
    let methods_manifest = format_ident!("__RUA_METHODS_{}", tag.to_uppercase());
    let hosts_manifest = format_ident!("__RUA_HOSTS_{}", tag.to_uppercase());

    if m.content.is_none() {
        return Err(syn::Error::new(
            m.span(),
            "`#[rua::module]` must precede an inline `mod x { ... }`: the contents of `mod x;` live in another file, which the macro cannot see",
        ));
    }

    // 作用域在**这里**注入：`#[rua::func]` 自己看不到父 `mod`（proc macro 拿不到
    // 调用位置），只能由外层 `#[rua::module]` 把本层名字写进它的属性里。
    // 这样 `mod a { #[rua::func] fn f }` 在脚本里就是 `a::f`，两个 mod 里的 `f`
    // 各归各家，不会撞成同一个宿主函数名。
    if let Some((_, ref mut items)) = m.content {
        apply_module_prefix(items, &tag);
    }

    let (_, items) = m.content.as_ref().expect("checked just above");

    // 注册分两组：类型与 trait 先，函数与 impl 后。
    //
    // 函数签名里写的是末段名（`Point`、`dyn Codec`），分析侧靠"末段 → 唯一全名"
    // 归一到 `demo::Point` / `demo::Codec`。归一发生在声明那一刻，所以类型必须
    // 已经登记过 —— 否则结论取决于用户在 `mod` 里把谁写在前面，那种脆弱不该有。
    let mut pre = Vec::new();
    let mut decls = Vec::new();
    let mut calls = Vec::new();
    for it in items {
        match it {
            syn::Item::Fn(f) => {
                let fid = &f.sig.ident;
                let cfg: Vec<&syn::Attribute> =
                    f.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                let decl = format_ident!("__RUA_DECL_{}", fid.to_string().to_uppercase());
                let method_decl = format_ident!("__RUA_METHOD_{}", fid.to_string().to_uppercase());
                let inst = format_ident!("__rua_install_{}", fid);
                decls.push(quote! {
                    #(#cfg)*
                    {
                        let (n, p, r) = #mod_ident::#decl;
                        ext.declare_host_fn_full(n, p, r);
                        // `method = "int.abs"` 形态：同一个实现还要多一条方法声明
                        if let ::core::option::Option::Some((ty, name, params, ret)) =
                            #mod_ident::#method_decl
                        {
                            ext.declare_builtin_method(ty, name, params, ret);
                        }
                    }
                });
                calls.push(quote! {
                    #(#cfg)*
                    #mod_ident::#inst(vm);
                });
            }
            // trait / struct 的注册函数由内层 `#[rua::interface]` / `#[rua::ty]` 生成，
            // 名字按同一个约定推得出来。没有那个属性的项不碰 —— 普通 struct 没有 `__rua_ty_*`。
            syn::Item::Trait(t) if has_rua_attr(&t.attrs, "interface") => {
                let reg = format_ident!("__rua_interface_{}", t.ident);
                let cfg: Vec<&syn::Attribute> =
                    t.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                pre.push(quote! {
                    #(#cfg)*
                    #mod_ident::#reg(ext);
                });
            }
            syn::Item::Struct(s) if has_rua_attr(&s.attrs, "ty") => {
                let reg = format_ident!("__rua_ty_{}", s.ident);
                let cfg: Vec<&syn::Attribute> =
                    s.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                pre.push(quote! {
                    #(#cfg)*
                    #mod_ident::#reg(ext);
                });
            }
            syn::Item::Enum(e) if has_rua_attr(&e.attrs, "ty") => {
                let reg = format_ident!("__rua_ty_{}", e.ident);
                let cfg: Vec<&syn::Attribute> =
                    e.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                pre.push(quote! {
                    #(#cfg)*
                    #mod_ident::#reg(ext);
                });
            }
            // `#[rua::impls] impl Point { ... }` / `impl Codec for Point { ... }`
            // 的注册/安装函数同样按类型名（trait impl 再加 trait 后缀）推
            syn::Item::Impl(i) if has_rua_attr(&i.attrs, "impls") => {
                let syn::Type::Path(tp) = &*i.self_ty else {
                    continue;
                };
                let Some(seg) = tp.path.segments.last() else {
                    continue;
                };
                let type_ident = seg.ident.clone();
                let suffix = i
                    .trait_
                    .as_ref()
                    .and_then(|(_, p, _)| p.segments.last())
                    .map(|s| format!("_{}", s.ident))
                    .unwrap_or_default();
                let cfg: Vec<&syn::Attribute> =
                    i.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                let inst = format_ident!("__rua_methods_{}{}", type_ident, suffix);
                let decl = format_ident!("__rua_methods_{}{}_declare", type_ident, suffix);
                decls.push(quote! {
                    #(#cfg)*
                    #mod_ident::#decl(ext);
                });
                calls.push(quote! {
                    #(#cfg)*
                    #mod_ident::#inst(vm);
                });
            }
            // 内层 `mod` **自己也标了 `#[rua::module]`** 才跟进：调它那层的
            // declare/install，层级关系靠每一层自己声明。没标的 `mod` 不碰 ——
            // 它的成员留在根命名空间（`__host_*`），外层不越权重命名。
            syn::Item::Mod(inner) if has_rua_attr(&inner.attrs, "module") => {
                let iident = &inner.ident;
                let inner_tag =
                    module_tag_attr(&inner.attrs).unwrap_or_else(|| iident.to_string());
                let inner_declare = format_ident!("__rua_{}_declare", inner_tag);
                let inner_install = format_ident!("__rua_{}_install", inner_tag);
                let cfg: Vec<&syn::Attribute> =
                    inner.attrs.iter().filter(|a| a.path().is_ident("cfg")).collect();
                // 内层的 `__rua_<tag>_declare` 生在内层 `mod` 的**父层**（属性宏展开在
                // 属性所在位置，和 `#[rua::module] mod hlp` 一样），所以是
                // `tree::__rua_leaf_declare`，不是 `tree::leaf::__rua_leaf_declare`。
                // 内层注册出来的类型也可能是外层签名的末段名，一并提前。
                pre.push(quote! {
                    #(#cfg)*
                    #mod_ident::#inner_declare(ext);
                });
                calls.push(quote! {
                    #(#cfg)*
                    #mod_ident::#inner_install(vm);
                });
            }
            _ => {}
        }
    }

    // 两份清单单独走一趟递归：常量切片没法拼接，只能把子树的条目重新枚举一遍。
    // 方法清单只收**有 `self`** 的（关联函数不在类型方法表里），宿主函数清单收
    // 自由函数和关联函数 —— 宿主一句 `with_hosts` 就能全接上。
    let mut entries: Vec<Ts> = Vec::new();
    collect_method_entries(items, &mut entries);
    let mut host_entries: Vec<Ts> = Vec::new();
    // 清单生成在 `mod` 外面，名字都由成员自己的属性算出来，不需要穿过 `mod`。
    collect_host_entries(items, &mut host_entries);

    Ok(quote! {
        #m

        #[doc(hidden)]
        #[allow(non_snake_case, unused_variables)]
        pub fn #declare(ext: &mut ::rua::ExternalSymbols) {
            #(#pre)*
            #(#decls)*
        }

        #[doc(hidden)]
        #[allow(unused_variables)]
        pub fn #install(vm: &mut ::rua::Vm) {
            #(#calls)*
        }

        /// 整个模块挂的方法清单；喂给 `Compiler::with_type_methods`。
        ///
        /// 元素是 AST 里直接写下的名字，**不看 `#[cfg]`** —— 条件编译掉的
        /// 方法会多留一条名字。代价只是"允许了一个调不到的名字"（运行期报
        /// 没有该方法），不会误删真需要的；反过来按 `cfg` 筛要在这里求值
        /// 属性，proc macro 做不到。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #methods_manifest: &[(&'static str, &'static str)] = &[#(#entries),*];

        /// 整个模块的宿主函数清单 `(脚本名, 参数个数)`；喂给 `Compiler::with_hosts`。
        ///
        /// 自由函数和关联函数都在这里（方法不进来）。名字一律取成员自己生成的
        /// `__RUA_DECL_*` 里的那一份，宏不另拼 —— 拼一份就多一个对不上的机会。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #hosts_manifest: &[(&'static str, usize)] = &[#(#host_entries),*];
    })
}

/// 宿主函数清单：`#[rua::func]`（`method =` 那种不是宿主函数，跳过）和
/// `#[rua::impls]` 里没有 `self` 的关联函数。
///
/// 名字全在**宏期**拼得出来：`#[rua::module]` 已经把自己的路径写进成员的
/// `module` 属性（`tree::leaf`），所以不用再传一层路径。
fn collect_host_entries(items: &[syn::Item], entries: &mut Vec<Ts>) {
    for it in items {
        match it {
            syn::Item::Fn(f) => {
                if func_method_target(&f.attrs).is_some() {
                    continue;
                }
                // 名字按 `expand_func` 的同一条规则拼：`name` 覆盖 > `module` 前缀 >
                // `__host_` 兜底。成员自己那个 declare 函数要运行期才能求出类型串，
                // const 上下文读不到它的名字，只能在这里抄一份规则。
                let base = f.sig.ident.to_string();
                let host = match (func_opt(&f.attrs, "name"), func_opt(&f.attrs, "module")) {
                    (Some(n), _) => n,
                    (None, Some(m)) => format!("{m}::{base}"),
                    (None, None) => format!("__host_{base}"),
                };
                let arity = script_arity(&f.sig.inputs);
                entries.push(quote! { (#host, #arity) });
            }
            syn::Item::Impl(i) if has_rua_attr(&i.attrs, "impls") => {
                let syn::Type::Path(tp) = &*i.self_ty else {
                    continue;
                };
                let Some(seg) = tp.path.segments.last() else {
                    continue;
                };
                let ty_name = script_type_name(
                    module_of_attr(&i.attrs, "impls").as_deref(),
                    &seg.ident.to_string(),
                );
                for item in &i.items {
                    let syn::ImplItem::Fn(m) = item else {
                        continue;
                    };
                    if matches!(m.sig.inputs.first(), Some(syn::FnArg::Receiver(_))) {
                        continue;
                    }
                    let full = format!("{ty_name}::{}", m.sig.ident);
                    let arity = script_arity(&m.sig.inputs);
                    entries.push(quote! { (#full, #arity) });
                }
            }
            syn::Item::Mod(inner) if has_rua_attr(&inner.attrs, "module") => {
                if let Some((_, items)) = &inner.content {
                    collect_host_entries(items, entries);
                }
            }
            _ => {}
        }
    }
}


fn has_rua_attr(attrs: &[syn::Attribute], name: &str) -> bool {
    attrs.iter().any(|a| {
        let segs: Vec<String> = a.path().segments.iter().map(|s| s.ident.to_string()).collect();
        segs.len() >= 2 && segs[segs.len() - 2] == "rua" && segs[segs.len() - 1] == name
    })
}

/// 从 `#[rua::func(method = "类型.方法名")]` 里取目标；自由函数返回 `None`。
///
/// `#[rua::module]` 要用它拼方法清单 —— 它手上只有 AST，没有 `expand_func`
/// 生成的那个 `__RUA_METHOD_*` 常量值（常量是 `Option`，`const` 上下文里
/// 没法按条件展开成数组元素）。
fn func_method_target(attrs: &[syn::Attribute]) -> Option<(String, String)> {
    let attr = attrs
        .iter()
        .find(|a| has_rua_attr(::core::slice::from_ref(a), "func"))?;
    let list = attr.meta.require_list().ok()?;
    let mut found: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("method") {
            found = Some(meta.value()?.parse::<syn::LitStr>()?.value());
        } else if meta.path.is_ident("module") || meta.path.is_ident("name") {
            // 读掉，但这里只关心 method
            let _ = meta.value()?.parse::<syn::LitStr>()?;
        }
        Ok(())
    });
    syn::parse::Parser::parse2(parser, list.tokens.clone()).ok()?;
    let spec = found?;
    let (ty, m) = spec.rsplit_once('.')?;
    Some((ty.to_string(), m.to_string()))
}

/// 从 `#[rua::module(name = "..")]` 取 tag；没写 `name` 返回 `None`（用 mod 标识符）。
///
/// 读的是**属性自己的 token**，不是 `expand_module` 的入参 —— 嵌套时外层宏看到
/// 的内层 `mod` 还带着未展开的属性，只能从那里取。
fn module_tag_attr(attrs: &[syn::Attribute]) -> Option<String> {
    let attr = attrs
        .iter()
        .find(|a| has_rua_attr(::core::slice::from_ref(a), "module"))?;
    let list = attr.meta.require_list().ok()?;
    let mut found: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("name") {
            found = Some(meta.value()?.parse::<syn::LitStr>()?.value());
        }
        Ok(())
    });
    syn::parse::Parser::parse2(parser, list.tokens.clone()).ok()?;
    found
}

/// 把 `mod` 的路径写进成员 `#[rua::func]` 的 `module = "..."` 里。
///
/// `#[rua::func]` 是作用在 `fn` 上的属性宏，拿不到自己所在的 `mod` —— 没有这个
/// 注入，`mod a { #[rua::func] fn f }` 和 `mod b { #[rua::func] fn f }` 会各自
/// 声成 `__host_f`，后一个把前一个盖掉。
///
/// 三条不碰：写了 `name =`（显式最终名）、写了 `method =`（内建类型方法，本来
/// 就带类型前缀）、已经带 `module =`（由外层递归传下来的完整路径，内层再用自己
/// 那段前缀去叠会变成 `leaf::tree::leaf`）。
fn apply_module_prefix(items: &mut [syn::Item], prefix: &str) {
    let lit = syn::LitStr::new(prefix, proc_macro2::Span::call_site());
    for it in items.iter_mut() {
        match it {
            syn::Item::Fn(f) => {
                if func_opt(&f.attrs, "name").is_some()
                    || func_opt(&f.attrs, "method").is_some()
                    || func_opt(&f.attrs, "module").is_some()
                {
                    continue;
                }
                if let Some(idx) = f
                    .attrs
                    .iter()
                    .position(|a| has_rua_attr(::core::slice::from_ref(a), "func"))
                {
                    f.attrs[idx] = syn::parse_quote! { #[rua::func(module = #lit)] };
                }
            }
            // 类型也要前缀：脚本侧 `mod a { struct P }` 本来就叫 `a::P`，宿主跟着
            // 走才对齐。不注入的话两个 mod 的 `P` 都会声明成裸 `P`，后者盖掉
            // 前者的字段表。
            syn::Item::Struct(s) if has_rua_attr(&s.attrs, "ty") => {
                if let Some(idx) = bare_rua_attr(&s.attrs, "ty") {
                    s.attrs[idx] = syn::parse_quote! { #[rua::ty(module = #lit)] };
                }
            }
            syn::Item::Enum(e) if has_rua_attr(&e.attrs, "ty") => {
                if let Some(idx) = bare_rua_attr(&e.attrs, "ty") {
                    e.attrs[idx] = syn::parse_quote! { #[rua::ty(module = #lit)] };
                }
            }
            // `#[rua::impls]` 也得知道前缀，否则方法挂到裸类型名上，和 `#[rua::ty]`
            // 声明的 `a::P` 对不上，脚本里 `p.m()` 找不到。
            syn::Item::Impl(i) if has_rua_attr(&i.attrs, "impls") => {
                if let Some(idx) = bare_rua_attr(&i.attrs, "impls") {
                    i.attrs[idx] = syn::parse_quote! { #[rua::impls(module = #lit)] };
                }
            }
            // trait 同理：脚本侧 `impl demo::Codec for P` 里的 `demo::Codec`，
            // 与宿主导出时登记的名字必须是一个。
            syn::Item::Trait(t) if has_rua_attr(&t.attrs, "interface") => {
                if let Some(idx) = bare_rua_attr(&t.attrs, "interface") {
                    t.attrs[idx] = syn::parse_quote! { #[rua::interface(module = #lit)] };
                }
            }
            // 内层自己也标了 `#[rua::module]`：路径加深，接着往下写
            syn::Item::Mod(inner) if has_rua_attr(&inner.attrs, "module") => {
                let inner_tag =
                    module_tag_attr(&inner.attrs).unwrap_or_else(|| inner.ident.to_string());
                let deeper = format!("{prefix}::{inner_tag}");
                if let Some((_, items)) = &mut inner.content {
                    apply_module_prefix(items, &deeper);
                }
            }
            _ => {}
        }
    }
}

/// `#[rua::<name>]`（不带参数）在这个属性列表里的下标。
///
/// 带参数的（`#[rua::ty(module = "x")]`）返回 `None` —— 用户已经指定了前缀，
/// 外层 `#[rua::module]` 不该覆盖。
fn bare_rua_attr(attrs: &[syn::Attribute], name: &str) -> Option<usize> {
    attrs.iter().position(|a| {
        has_rua_attr(::core::slice::from_ref(a), name)
            && matches!(a.meta, syn::Meta::Path(_))
    })
}

/// 从属性宏自己的参数里读 `module = "geo"`（`#[rua::ty(module = "geo")]`）。
///
/// 用 `attr` 而不是 `item.attrs`：属性宏的参数已经被剥进 `attr`，`item` 里没有。
fn parse_module_opt(attr: TokenStream, what: &str) -> syn::Result<Option<String>> {
    if attr.is_empty() {
        return Ok(None);
    }
    let mut found: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("module") {
            found = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else {
            Err(meta.error(::std::format!("{what}: unknown option (only module is supported)")))
        }
    });
    syn::parse::Parser::parse2(parser, proc_macro2::TokenStream::from(attr))?;
    Ok(found)
}

/// 从已经写在 AST 里的属性读 `module` —— `#[rua::module]` 注入之后，清单那趟
/// 遍历要按同一个前缀算类型名。
fn module_of_attr(attrs: &[syn::Attribute], macro_name: &str) -> Option<String> {
    let attr = attrs
        .iter()
        .find(|a| has_rua_attr(::core::slice::from_ref(a), macro_name))?;
    let list = attr.meta.require_list().ok()?;
    let mut found: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("module") {
            found = Some(meta.value()?.parse::<syn::LitStr>()?.value());
        } else if meta.path.is_ident("name") || meta.path.is_ident("method") {
            let _ = meta.value()?.parse::<syn::LitStr>()?;
        }
        Ok(())
    });
    syn::parse::Parser::parse2(parser, list.tokens.clone()).ok()?;
    found
}

/// 脚本里的类型名：有前缀就 `geo::Point`，没有就 `Point`。
///
/// 和脚本自己的 `mod a { struct P }` 同一条规则（`flatten_mods` 也拼 `::`），
/// 两边的名字才对得上。
fn script_type_name(prefix: Option<&str>, rust_name: &str) -> String {
    match prefix {
        Some(m) if !m.is_empty() => ::std::format!("{m}::{rust_name}"),
        _ => rust_name.to_string(),
    }
}

/// 脚本名占位常量的标识符（`demo::File` → `__RUA_SCRIPT_TYPE_DEMO_FILE`）。
///
/// `#[rua::ty]` 与 `#[rua::handle]` 都往同一个 Rust 作用域里放一个这种常量：
/// 脚本名相同时 rustc 直接报"重复定义"（E0428），这是"一个类型可以按值、按句柄
/// 各导一份，但脚本名必须不同"这条规则唯一能落在编译期的位置 —— proc macro
/// 之间互相看不见，只能靠共用一个名字空间来撞。
fn claim_ident(script_ty: &str) -> syn::Ident {
    let mut out = String::from("__RUA_SCRIPT_TYPE");
    let mut sep = true;
    for c in script_ty.chars() {
        if c.is_ascii_alphanumeric() {
            if sep {
                out.push('_');
                sep = false;
            }
            out.push(c.to_ascii_uppercase());
        } else {
            sep = true;
        }
    }
    format_ident!("{}", out)
}


fn func_opt(attrs: &[syn::Attribute], key: &str) -> Option<String> {
    let attr = attrs
        .iter()
        .find(|a| has_rua_attr(::core::slice::from_ref(a), "func"))?;
    let list = attr.meta.require_list().ok()?;
    let wanted = key.to_string();
    let mut found: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("module")
            || meta.path.is_ident("name")
            || meta.path.is_ident("method")
        {
            let Some(key) = meta.path.get_ident().map(|i| i.to_string()) else {
                return Ok(());
            };
            let value = meta.value()?.parse::<syn::LitStr>()?.value();
            if key == wanted {
                found = Some(value);
            }
        }
        Ok(())
    });
    syn::parse::Parser::parse2(parser, list.tokens.clone()).ok()?;
    found
}

/// 递归枚举一棵 `mod` 子树里所有「要进方法清单」的条目。
///
/// 只跟进**自己也标了 `#[rua::module]`** 的内层 `mod`，和外层 `expand_module`
/// 的取舍一致：层级由每层自己声明，没声明的 `mod` 不归这层管。
fn collect_method_entries(items: &[syn::Item], entries: &mut Vec<Ts>) {
    for it in items {
        match it {
            // `#[rua::func(method = "int.abs")]`：内建类型上的方法
            syn::Item::Fn(f) => {
                if let Some((ty, m)) = func_method_target(&f.attrs) {
                    entries.push(quote! { (#ty, #m) });
                }
            }
            // `#[rua::impls] impl Point { ... }`：块里每个方法
            syn::Item::Impl(i) if has_rua_attr(&i.attrs, "impls") => {
                let syn::Type::Path(tp) = &*i.self_ty else {
                    continue;
                };
                let Some(seg) = tp.path.segments.last() else {
                    continue;
                };
                let ty_name = script_type_name(
                    module_of_attr(&i.attrs, "impls").as_deref(),
                    &seg.ident.to_string(),
                );
                for item in &i.items {
                    if let syn::ImplItem::Fn(m) = item {
                        // 关联函数（没有 `self`）不是类型方法：它挂在宿主函数表上，
                        // 脚本名是 `类型::方法名`。
                        let has_self = matches!(m.sig.inputs.first(), Some(syn::FnArg::Receiver(_)));
                        if !has_self {
                            continue;
                        }
                        let mname = m.sig.ident.to_string();
                        entries.push(quote! { (#ty_name, #mname) });
                    }
                }
            }
            syn::Item::Mod(inner) if has_rua_attr(&inner.attrs, "module") => {
                if let Some((_, items)) = &inner.content {
                    collect_method_entries(items, entries);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// func：函数导出
// ---------------------------------------------------------------------------

/// 四种宿主侧 trait 参数形态，脚本侧类型串都是 `dyn Trait`。
#[derive(Clone, Copy)]
enum TraitWrap {
    /// `impl Trait` / 泛型 `C: Trait`：本次调用的临时视图
    Direct,
    /// `Box<dyn Trait>`
    Boxed,
    /// `&dyn Trait`
    Ref,
    /// `ScriptObject<dyn Trait>`：长期根化句柄（RAII），可存进宿主状态
    ScriptObject,
}

/// 从 `impl Trait` / `dyn Trait` 的约束列表里取 trait 名。
fn trait_bound_ident<'a>(
    bounds: impl Iterator<Item = &'a syn::TypeParamBound>,
) -> Option<syn::Ident> {
    bounds.into_iter().find_map(|b| match b {
        syn::TypeParamBound::Trait(tb) => tb.path.segments.last().map(|s| s.ident.clone()),
        _ => None,
    })
}

/// `Box<dyn Trait>` → 里面的 `TraitObject`；别的类型返回 `None`。
fn boxed_trait_object(p: &syn::TypePath) -> Option<&syn::TypeTraitObject> {
    let seg = p.path.segments.last()?;
    if seg.ident != "Box" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    args.args.iter().find_map(|a| match a {
        syn::GenericArgument::Type(syn::Type::TraitObject(to)) => Some(to),
        _ => None,
    })
}

/// 宿主函数签名里的 `vm: &mut Vm`：只给宿主用，不进脚本签名，也不算脚本参数。
fn is_vm_param(ty: &Type) -> bool {
    let Type::Reference(r) = ty else {
        return false;
    };
    if r.mutability.is_none() {
        return false;
    }
    let Type::Path(p) = &*r.elem else {
        return false;
    };
    p.path
        .segments
        .last()
        .map(|s| s.ident == "Vm")
        .unwrap_or(false)
}

/// `ScriptObject<dyn Trait>` / `ScriptObject<impl Trait>` / 泛型参数 → trait 名。
fn script_object_trait_name(
    ty: &Type,
    bounds: &[(syn::Ident, syn::Ident)],
) -> Option<syn::Ident> {
    let Type::Path(p) = ty else {
        return None;
    };
    let seg = p.path.segments.last()?;
    if seg.ident != "ScriptObject" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    for a in &args.args {
        let syn::GenericArgument::Type(inner) = a else {
            continue;
        };
        match inner {
            Type::ImplTrait(it) => return trait_bound_ident(it.bounds.iter()),
            Type::TraitObject(to) => return trait_bound_ident(to.bounds.iter()),
            Type::Path(ip) => {
                let n = ip.path.segments.last()?.ident.clone();
                return bounds
                    .iter()
                    .find(|(g, _)| *g == n)
                    .map(|(_, tr)| tr.clone());
            }
            _ => {}
        }
    }
    None
}

/// `ScriptCallable`：长期根化的脚本函数/闭包句柄。
///
/// - 裸 `ScriptCallable`：脚本侧声明成 `function`（只要求是函数，不查形状）；
/// - `ScriptCallable<(i64, f64), ()>`：脚本侧声明成
///   `function(int, float) -> void`，参数/返回形状进入静态检查，
///   绑定时还校验实际参数个数。
fn is_script_callable(ty: &Type) -> bool {
    let Type::Path(p) = ty else { return false };
    p.path
        .segments
        .last()
        .map(|s| s.ident == "ScriptCallable")
        .unwrap_or(false)
}

/// 把 Rust 侧签名里的单个类型映射成 Rua 类型名。
fn rua_type_from_rust(ty: &Type) -> syn::Result<String> {
    match ty {
        Type::Reference(r) => rua_type_from_rust(&r.elem),
        Type::Tuple(t) if t.elems.is_empty() => Ok("void".to_string()),
        Type::Path(p) => {
            let Some(seg) = p.path.segments.last() else {
                return Err(syn::Error::new(ty.span(), "unsupported ScriptCallable type"));
            };
            let name = seg.ident.to_string();
            let mapped = match name.as_str() {
                "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" => {
                    "int"
                }
                "f32" | "f64" => "float",
                "bool" => "bool",
                "String" | "str" => "string",
                "Value" => "any",
                _ => {
                    return Err(syn::Error::new(
                        ty.span(),
                        format!(
                            "unsupported ScriptCallable type `{name}`; use i64/u32 (int), f64/f32 (float), bool, String/&str, () or Value"
                        ),
                    ));
                }
            };
            Ok(mapped.to_string())
        }
        _ => Err(syn::Error::new(
            ty.span(),
            "unsupported ScriptCallable type; write a tuple of primitive types, e.g. ScriptCallable<(i64, f64), ()>",
        )),
    }
}

/// 解析 `ScriptCallable` 的签名泛型。
///
/// 返回 `None` 表示裸 `ScriptCallable`（无形状）；`Some((脚本类型串, 参数个数))`
/// 表示带形状。参数部分可以是元组 `(i64, f64)`、空元组 `()` 或单个类型。
fn script_callable_sig(ty: &Type) -> syn::Result<Option<(String, usize)>> {
    let Type::Path(p) = ty else {
        return Ok(None);
    };
    let Some(seg) = p.path.segments.last() else {
        return Ok(None);
    };
    let syn::PathArguments::AngleBracketed(ab) = &seg.arguments else {
        return Ok(None);
    };
    let generic_types: Vec<&Type> = ab
        .args
        .iter()
        .filter_map(|a| match a {
            syn::GenericArgument::Type(t) => Some(t),
            _ => None,
        })
        .collect();
    if generic_types.is_empty() {
        return Ok(None);
    }
    if generic_types.len() != 2 {
        return Err(syn::Error::new(
            ty.span(),
            "ScriptCallable needs two generics when typed: ScriptCallable<Args, Ret>, e.g. ScriptCallable<(i64, f64), ()>",
        ));
    }
    let mut params = Vec::new();
    let args_ty = generic_types[0];
    match args_ty {
        Type::Tuple(t) => {
            for e in &t.elems {
                params.push(rua_type_from_rust(e)?);
            }
        }
        other => params.push(rua_type_from_rust(other)?),
    }
    let ret = rua_type_from_rust(generic_types[1])?;
    let mut shape = format!("function({})", params.join(", "));
    if ret == "void" {
        shape.push_str(" -> void");
    } else {
        shape.push_str(" -> ");
        shape.push_str(&ret);
    }
    Ok(Some((shape, params.len())))
}

/// 脚本侧真正收到的参数个数：`vm: &mut Vm` 这类宿主专用形参不计入。
fn script_arity(inputs: &syn::punctuated::Punctuated<FnArg, syn::token::Comma>) -> usize {
    inputs
        .iter()
        .filter(|a| match a {
            FnArg::Typed(t) => !is_vm_param(&t.ty),
            FnArg::Receiver(_) => false,
        })
        .count()
}

#[proc_macro_attribute]
pub fn func(attr: TokenStream, item: TokenStream) -> TokenStream {
    let f = syn::parse_macro_input!(item as ItemFn);
    let mut module: Option<String> = None;
    let mut rename: Option<String> = None;
    let mut method: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("module") {
            module = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else if meta.path.is_ident("name") {
            rename = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else if meta.path.is_ident("method") {
            method = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else {
            Err(meta.error("unknown option (supports module / name / method)"))
        }
    });
    if let Err(e) = syn::parse::Parser::parse(parser, attr) {
        return e.to_compile_error().into();
    }
    match expand_func(&f, module.as_deref(), rename.as_deref(), method.as_deref()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_func(
    f: &ItemFn,
    module: Option<&str>,
    rename: Option<&str>,
    method: Option<&str>,
) -> syn::Result<Ts> {
    let fname = &f.sig.ident;
    let script_name = rename.map(str::to_string).unwrap_or_else(|| fname.to_string());

    // `method = "int.abs"`：内建类型没有 Rust 类型可写 `impl`，只能显式指定目标。
    let method_target = match method {
        None => None,
        Some(spec) => {
            let Some((ty, m)) = spec.rsplit_once('.') else {
                return Err(syn::Error::new(
                    proc_macro2::Span::call_site(),
                    "`method` must be written `Type.method`, for example `int.abs`",
                ));
            };
            if ty.is_empty() || m.is_empty() {
                return Err(syn::Error::new(
                    proc_macro2::Span::call_site(),
                    "`method` must be written `Type.method`, for example `int.abs`",
                ));
            }
            Some((ty.to_string(), m.to_string()))
        }
    };

    // 脚本侧的名字：模块前缀 > 显式 `name` > `__host_` 兜底。
    //
    // `name = "Vec2::new"` 声明宿主关联函数（脚本写 `Vec2::new(..)`，走
    // `Op::Call` 直调 `Vec2::new` 这条函数）；在 `#[rua::module]` 里前缀照样加在
    // 前面，变成 `demo::Vec2::new`，和类型表的 `demo::Vec2` 对得上。
    // 都不写才落到 `__host_`：那是兜底，防止和脚本 / 标准库撞名，不是给用户看的。
    // `method = "int.bitlen"` 不走这里 —— 它进方法清单，不生成独立宿主函数。
    let host_name = match (module, rename, &method_target) {
        (Some(m), _, _) => format!("{m}::{script_name}"),
        (None, Some(n), _) => (*n).to_string(),
        (None, None, Some((ty, m))) => format!("__host_{ty}_{m}"),
        (None, None, None) => format!("__host_{script_name}"),
    };

    let wrapper = format_ident!("__rua_{}", fname);
    let install = format_ident!("__rua_install_{}", fname);
    let decl = format_ident!("__RUA_DECL_{}", fname.to_string().to_uppercase());

    // 泛型参数名 → trait 名（`C: Codec`）
    let mut bounds: Vec<(syn::Ident, syn::Ident)> = Vec::new();
    for p in f.sig.generics.type_params() {
        for b in &p.bounds {
            if let syn::TypeParamBound::Trait(tb) = b
                && let Some(seg) = tb.path.segments.last()
            {
                bounds.push((p.ident.clone(), seg.ident.clone()));
                break;
            }
        }
    }

    let mut rua_params: Vec<String> = Vec::new();
    let mut unpack: Vec<Ts> = Vec::new();
    let mut call_args: Vec<Ts> = Vec::new();
    let mut script_slot: usize = 0;

    for (i, arg) in f.sig.inputs.iter().enumerate() {
        let FnArg::Typed(t) = arg else {
            return Err(syn::Error::new(arg.span(), "`self` parameters are not supported"));
        };
        let Pat::Ident(pi) = &*t.pat else {
            return Err(syn::Error::new(t.pat.span(), "parameters must be written `name: type`"));
        };
        let id = &pi.ident;
        // 原函数的 `mut x: T` 要带过来：`&mut self` 的方法要在 by-value 参数上调。
        let pmut = pi.mutability;

        // `vm: &mut Vm`：宿主侧专用通道，不进脚本签名，也不吃脚本实参。
        if is_vm_param(&t.ty) {
            call_args.push(quote!(&mut *vm));
            continue;
        }

        let slot = syn::Index::from(script_slot);
        script_slot += 1;
        let at = quote!(&args[#slot]);

        // `ScriptCallable`：脚本函数值/闭包 → 长期根化句柄（GC 根 + RAII 释放）。
        // 裸类型只声明 `function`；带两个泛型时把签名形状写进声明并校验参数个数。
        if is_script_callable(&t.ty) {
            match script_callable_sig(&t.ty)? {
                None => {
                    rua_params.push("function".to_string());
                    unpack.push(quote! {
                        let #pmut #id: ::rua::bridge::ScriptCallable =
                            vm.pin_callable(args[#slot].clone())?;
                    });
                }
                Some((shape, arity)) => {
                    rua_params.push(shape);
                    let arity = proc_macro2::Literal::usize_unsuffixed(arity);
                    let param_ty = &t.ty;
                    unpack.push(quote! {
                        let #pmut #id: #param_ty = vm
                            .pin_callable_with_arity(args[#slot].clone(), #arity)?
                            .into_typed();
                    });
                }
            }
            call_args.push(quote!(#id));
            continue;
        }

        // `impl Trait` / 泛型 `C: Trait` / `Box<dyn Trait>` / `&dyn Trait`
        // 在本次宿主调用里拿到的是临时适配器 `RuaObj`（已实现对应 trait）；
        // `ScriptObject<dyn Trait>` 则是 pin 后的长期根化句柄，可存进宿主状态。
        // 四种写法的脚本侧类型串都是 `dyn Trait`，静态检查规则不变。
        let mut wrap = TraitWrap::Direct;
        let trait_name = if let Some(tr) = script_object_trait_name(&t.ty, &bounds) {
            wrap = TraitWrap::ScriptObject;
            Some(tr)
        } else {
            match &*t.ty {
                Type::ImplTrait(it) => trait_bound_ident(it.bounds.iter()),
                Type::Reference(r) => {
                    if let Type::TraitObject(to) = &*r.elem {
                        wrap = TraitWrap::Ref;
                        trait_bound_ident(to.bounds.iter())
                    } else {
                        None
                    }
                }
                Type::Path(p) => {
                    if let Some(to) = boxed_trait_object(p) {
                        wrap = TraitWrap::Boxed;
                        trait_bound_ident(to.bounds.iter())
                    } else {
                        p.path
                            .segments
                            .last()
                            .map(|s| s.ident.clone())
                            .and_then(|n| bounds.iter().find(|(g, _)| *g == n).map(|(_, tr)| tr.clone()))
                    }
                }
                _ => None,
            }
        };
        if let Some(tr) = trait_name {
            rua_params.push(format!("dyn {tr}"));
            match wrap {
                TraitWrap::Boxed => unpack.push(quote! {
                    let #pmut #id: ::std::boxed::Box<dyn #tr> =
                        ::std::boxed::Box::new(::rua::bridge::RuaObj::new(
                            vm,
                            args[#slot].clone(),
                        )?);
                }),
                TraitWrap::Ref => {
                    // 先落到一个具名临时值上：直接 `let x = &RuaObj::new(..)?` 的
                    // 临时量活不过这条语句，调用点会拿到悬垂引用。
                    let holder = format_ident!("__rua_obj_{}", i);
                    unpack.push(quote! {
                        let #holder = ::rua::bridge::RuaObj::new(vm, args[#slot].clone())?;
                        let #pmut #id: &dyn #tr = &#holder;
                    });
                }
                TraitWrap::ScriptObject => unpack.push(quote! {
                    let #pmut #id = ::rua::bridge::pin_script_object::<dyn #tr>(
                        vm,
                        args[#slot].clone(),
                    )?;
                }),
                TraitWrap::Direct => unpack.push(quote! {
                    let #pmut #id = ::rua::bridge::RuaObj::new(vm, args[#slot].clone())?;
                }),
            }
            call_args.push(quote!(#id));
            continue;
        }

        let m = map_ty(&t.ty)?;
        rua_params.push(rua_ty(&m));
        unpack.push(unpack_arg(&m, id, pmut.as_ref(), &at)?);
        // `&str` 形参：拆出来是 `String`，传的时候借一层。
        call_args.push(if let Map::Str = m {
            quote!(&#id)
        } else {
            quote!(#id)
        });
    }

    let ret_m = ret_ty(&f.sig.output)?;
    let ret_decl = match &ret_m {
        None => quote!(None),
        Some(m) => {
            let r = rua_ty(m);
            quote!(Some(#r))
        }
    };
    let finish = match &ret_m {
        None => quote! {
            #fname(#(#call_args),*);
            Ok(::rua::Value::None)
        },
        Some(m) => {
            let packed = pack_ret(m, &quote!(__out));
            quote! {
                let __out = #fname(#(#call_args),*);
                Ok(#packed)
            }
        }
    };

    let params_slice = rua_params.iter().map(|p| quote!(#p)).collect::<Vec<_>>();
    let method_decl = format_ident!("__RUA_METHOD_{}", fname.to_string().to_uppercase());
    let methods_manifest = format_ident!("__RUA_METHODS_{}", fname.to_string().to_uppercase());
    // 自由函数是空清单 —— 统一形状，宿主不用分情况写。
    let methods_entries = match &method_target {
        Some((ty, m)) => quote!(&[(#ty, #m)]),
        None => quote!(&[]),
    };

    // `method = "…"`：第一个形参当接收者，`arity` 和声明里的参数都从第二个算起。
    let (method_const, method_install) = match &method_target {
        None => (
            quote!(::core::option::Option::<
                (&'static str, &'static str, &'static [&'static str], Option<&'static str>),
            >::None),
            quote!(),
        ),
        Some((ty, mname)) => {
            let rest = rua_params.iter().skip(1).map(|p| quote!(#p)).collect::<Vec<_>>();
            let arity = rua_params.len().saturating_sub(1);
            (
                quote!(::core::option::Option::Some((
                    #ty, #mname, &[#(#rest),*], #ret_decl
                ))),
                quote! {
                    vm.register_type_method(
                        #ty,
                        #mname,
                        #arity,
                        ::std::rc::Rc::new(#wrapper),
                    );
                },
            )
        }
    };

    Ok(quote! {
        #f

        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #decl: (&'static str, &'static [&'static str], Option<&'static str>) =
            (#host_name, &[#(#params_slice),*], #ret_decl);

        /// 方法形态的声明（`(类型, 方法名, 显式参数, 返回类型)`）；自由函数是 `None`。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #method_decl: Option<(
            &'static str,
            &'static str,
            &'static [&'static str],
            Option<&'static str>,
        )> = #method_const;

        #[doc(hidden)]
        #[allow(non_snake_case, unused_mut)]
        pub fn #wrapper(
            vm: &mut ::rua::Vm,
            args: &[::rua::Value],
        ) -> ::std::result::Result<::rua::Value, ::rua::RuaError> {
            #(#unpack)*
            #finish
        }

        #[doc(hidden)]
        pub fn #install(vm: &mut ::rua::Vm) {
            vm.register(#host_name, #wrapper);
            #method_install
        }

        /// 方法清单（自由函数是空的）；喂给 `Compiler::with_type_methods`。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #methods_manifest: &[(&'static str, &'static str)] = #methods_entries;
    })
}

// ---------------------------------------------------------------------------
// 类型映射
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Map {
    Int,
    Float,
    Bool,
    /// `&str`：只在参数位置出现。
    Str,
    /// `String`。
    OwnedStr,
    /// `Value`：原样透传。
    Value,
    /// `Option<T>`：只在返回值上支持。
    Opt(Box<Map>),
    /// `Result<T, E>`：`Err` 即 panic。
    Res(Box<Map>),
    /// `#[rua::ty]` 导出的 Rust 类型：走 `RuaTy` 的 `to_value` / `from_value`。
    Ty(Type),
    /// `Rc<RefCell<T>>`：句柄的**值形态**，脚本侧类型名就是 `T`（`Conn`）。
    ///
    /// 打包/解包与 `Ty` 完全同路（`RuaTy` 那个 impl 里做的事就是"递句柄"），
    /// 只有脚本侧类型串不同：`Ty` 取末段名，这里也要取**内层**的末段名，否则
    /// `Rc` 会变成类型名。
    ///
    /// 有了它，句柄才能出现在 `Option` / 容器 / `#[rua::ty]` 字段里：
    /// `Rc<RefCell<Conn>>?` 就是脚本侧的 `Conn?`。
    Handle(Type),
    /// `Vec<T>`：脚本侧 `array<T>`。元素走 `RuaTy`，所以可以任意嵌套。
    Seq(Type, Box<Map>),
    /// `HashMap<String, V>` / `BTreeMap<String, V>`：脚本侧 `dict<string, V>`。
    /// 键写死 `String` —— 脚本 dict 的键就是 string。
    Dict(Type, Box<Map>),
}

fn map_ty(ty: &Type) -> syn::Result<Map> {
    match ty {
        Type::Reference(r) => {
            if let Type::Path(p) = &*r.elem
                && p.path.is_ident("str")
            {
                return Ok(Map::Str);
            }
            Err(syn::Error::new(
                r.span(),
                "unsupported reference type (only `&str` is supported)",
            ))
        }
        Type::Path(p) => {
            let seg = p
                .path
                .segments
                .last()
                .ok_or_else(|| syn::Error::new(p.span(), "empty type path"))?;
            match seg.ident.to_string().as_str() {
                "i64" => Ok(Map::Int),
                "f64" => Ok(Map::Float),
                "bool" => Ok(Map::Bool),
                "String" => Ok(Map::OwnedStr),
                "Value" => Ok(Map::Value),
                "Option" => Ok(Map::Opt(Box::new(map_ty(first_generic(
                    &seg.arguments,
                    seg.span(),
                )?)?))),
                "Result" => Ok(Map::Res(Box::new(map_ty(first_generic(
                    &seg.arguments,
                    seg.span(),
                )?)?))),
                // 容器：元素类型要能进脚本，所以递归下去 —— `Vec<Vec<Point>>`
                // 这种嵌套不用再写一行映射，`RuaTy` 自己会套娃。
                "Vec" | "VecDeque" => Ok(Map::Seq(
                    ty.clone(),
                    Box::new(map_ty(first_generic(&seg.arguments, seg.span())?)?),
                )),
                "HashMap" | "BTreeMap" => {
                    let (k, v) = two_generics(&seg.arguments, seg.span())?;
                    // 脚本 dict 的键就是 `string`，键不是 `String` 就没有去处。
                    // 这里明确报，比让 `RuaTy` 报个"没实现"更好定位。
                    if !matches!(k, Type::Path(p) if p.path.is_ident("String")) {
                        return Err(syn::Error::new(
                            k.span(),
                            "dict keys can only be `String` (a script dict key is a string)",
                        ));
                    }
                    Ok(Map::Dict(ty.clone(), Box::new(map_ty(v)?)))
                }
                // 句柄的值形态：`Rc<RefCell<T>>`。脚本侧类型名是 `T`，
                // 过边界递一个 `GcRef`（`impl RuaTy for Rc<RefCell<T>>`）。
                // 写成别的形状（`Arc`、`Rc<T>`）是手滑，直接说清楚。
                "Rc" => {
                    let inner = first_generic(&seg.arguments, seg.span())?;
                    let Type::Path(cell) = inner else {
                        return Err(syn::Error::new(
                            inner.span(),
                            "handles must be `Rc<RefCell<T>>` (the host object must be reachable through `&mut self`)",
                        ));
                    };
                    let Some(cell_seg) = cell.path.segments.last() else {
                        return Err(syn::Error::new(inner.span(), "empty type path"));
                    };
                    if cell_seg.ident != "RefCell" {
                        return Err(syn::Error::new(
                            inner.span(),
                            "handles must be `Rc<RefCell<T>>` (the host object must be reachable through `&mut self`)",
                        ));
                    }
                    Ok(Map::Handle(ty.clone()))
                }
                // 脚本只有 i64 / f64，这几个是最容易手滑的。
                "i8" | "i16" | "i32" | "u8" | "u16" | "u32" | "u64" | "isize" | "usize"
                | "f32" => Err(syn::Error::new(
                    seg.span(),
                    format!("scripts only have `i64` / `f64`; replace `{}`", seg.ident),
                )),
                // 其余一律当"用 `#[rua::ty]` 导出过的类型"：没实现 `RuaTy`
                // 会在编译期报未满足的 trait bound，指向的是真原因。
                _ => Ok(Map::Ty(ty.clone())),
            }
        }
        _ => Err(syn::Error::new(ty.span(), "unsupported type")),
    }
}

fn first_generic(args: &PathArguments, span: proc_macro2::Span) -> syn::Result<&Type> {
    let PathArguments::AngleBracketed(ab) = args else {
        return Err(syn::Error::new(span, "missing a type argument"));
    };
    ab.args
        .iter()
        .find_map(|a| match a {
            GenericArgument::Type(t) => Some(t),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new(span, "missing a type argument"))
}

/// 取前两个类型参数：`HashMap<K, V>` → `(K, V)`。
fn two_generics(args: &PathArguments, span: proc_macro2::Span) -> syn::Result<(&Type, &Type)> {
    let PathArguments::AngleBracketed(ab) = args else {
        return Err(syn::Error::new(span, "missing a type argument"));
    };
    let mut it = ab.args.iter().filter_map(|a| match a {
        GenericArgument::Type(t) => Some(t),
        _ => None,
    });
    match (it.next(), it.next()) {
        (Some(k), Some(v)) => Ok((k, v)),
        _ => Err(syn::Error::new(span, "needs two type arguments: key and value")),
    }
}

fn rua_ty(m: &Map) -> String {
    match m {
        Map::Int => "int".into(),
        Map::Float => "float".into(),
        Map::Bool => "bool".into(),
        Map::Str | Map::OwnedStr => "string".into(),
        Map::Value => "any".into(),
        Map::Opt(t) => format!("{}?", rua_ty(t)),
        // `Err` 一律转成 `string`（`E` 只要 `Display` 就够，不必是 `string`）。
        Map::Res(t) => format!("Result<{}, string>", rua_ty(t)),
        Map::Ty(t) => type_short(t),
        // 句柄：脚本侧名字是内层的 `T`（`Rc<RefCell<Conn>>` 就是 `Conn`）。
        Map::Handle(t) => handle_inner_short(t),
        // `Vec<T>` → `array<T>`：脚本侧的容器类型就这两个写法，元素类型带上
        // 分析器才能推 `xs[0]` 的类型。
        Map::Seq(_, t) => format!("array<{}>", rua_ty(t)),
        Map::Dict(_, t) => format!("dict<string, {}>", rua_ty(t)),
    }
}

/// 类型串的字面量 token（`&'static str`）。
///
/// 宿主类型只写**末段名**（`Type::Path` 的最后一段），和 [`rua_ty`] 完全一致 ——
/// 分析器按 `ExternalSymbols` 里的表把它归一成带模块前缀的全名
/// （`Vec2` → `demo::Vec2`）。宏期不知道那个前缀：`#[rua::ty(module = …)]`
/// 是另一个宏展开的，`#[rua::impls]` 看不到。
fn ty_str_expr(m: &Map) -> Ts {
    let s = rua_ty(m);
    quote!(#s)
}

/// 类型的末段名：`crate::geo::Point` → `Point`。
fn type_short(t: &Type) -> String {
    match t {
        Type::Path(p) => p
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default(),
        other => other.to_token_stream().to_string(),
    }
}

/// `Rc<RefCell<T>>` → `T` 的末段名（脚本侧类型名）。
///
/// 句柄在 Rust 侧的形态是三层包装，脚本侧只看得见里面的 `T`：`Rc<RefCell<Conn>>`
/// 就是 `Conn`。形状不对时退回外层名 —— `map_ty` 已经拦过一次，这里只是兜底。
fn handle_inner_short(t: &Type) -> String {
    if let Type::Path(p) = t
        && let Some(rc) = p.path.segments.last()
        && let Ok(inner) = first_generic(&rc.arguments, rc.span())
        && let Type::Path(cell) = inner
        && let Some(cs) = cell.path.segments.last()
        && let Ok(t2) = first_generic(&cs.arguments, cs.span())
    {
        return type_short(t2);
    }
    type_short(t)
}

/// 拆 `Option<T>` / `Result<T, E>` 的内层 Rust 值，`v` 是内层绑定名（`&T`）。
fn pack_one(t: &Map, v: &syn::Ident) -> Ts {
    match t {
        Map::Int => quote!(::rua::Value::Int(*#v)),
        Map::Float => quote!(::rua::Value::Float(*#v)),
        Map::Bool => quote!(::rua::Value::Bool(*#v)),
        Map::Str => quote!(self.str_value(*#v)),
        Map::OwnedStr => quote!(self.str_value(#v)),
        Map::Value => quote!(#v.clone()),
        Map::Ty(ty) | Map::Handle(ty) => quote!(self.pack_of::<#ty>(#v)),
        Map::Seq(t, _) | Map::Dict(t, _) => quote!(self.pack_of::<#t>(#v)),
        _ => quote!(panic!(
            "inside `Option<T>` / `Result<T, _>` in a trait method, only primitives, `any`, and `#[rua::ty]` types are supported"
        )),
    }
}

/// Rust 实参 → `Value`（trait impl 里用，`self` 是 `RuaObj`）。
fn pack_arg(m: &Map, id: &syn::Ident) -> Ts {
    match m {
        Map::Int => quote!(::rua::Value::Int(#id)),
        Map::Float => quote!(::rua::Value::Float(#id)),
        Map::Bool => quote!(::rua::Value::Bool(#id)),
        Map::Str => quote!(self.str_value(#id)),
        Map::OwnedStr => quote!(self.str_value(&#id)),
        Map::Value => quote!(#id.clone()),
        // `Option<T>` 就地拼：`None` 就是 `Value::None`。
        Map::Opt(t) => {
            let v = format_ident!("__v");
            let one = pack_one(t, &v);
            quote!(match &#id {
                ::core::option::Option::Some(#v) => #one,
                ::core::option::Option::None => ::rua::Value::None,
            })
        }
        // `Result<T, E>` 要造对象 —— `RuaObj` 手里有 `vm` 指针，`result_value` 就够了。
        Map::Res(t) => {
            let v = format_ident!("__v");
            let one = pack_one(t, &v);
            quote!(match &#id {
                ::std::result::Result::Ok(#v) => self.result_value(true, #one),
                ::std::result::Result::Err(e) => {
                    let __s = ::std::format!("{e}");
                    let __m = self.str_value(&__s);
                    self.result_value(false, __m)
                }
            })
        }
        Map::Ty(t) | Map::Handle(t) => quote!(self.pack_of::<#t>(&#id)),
        Map::Seq(t, _) | Map::Dict(t, _) => quote!(self.pack_of::<#t>(&#id)),
    }
}

/// 包装函数里，`Value` → Rust 实参。
fn unpack_arg(
    m: &Map,
    id: &syn::Ident,
    pmut: Option<&syn::token::Mut>,
    at: &Ts,
) -> syn::Result<Ts> {
    if let Map::Str | Map::OwnedStr = m {
        return Ok(quote! {
            let #pmut #id: ::std::string::String = vm
                .host_text(#at)
                .ok_or_else(|| ::rua::RuaError::new(
                    ::rua::ErrorKind::TypeMismatch,
                    ::std::format!("parameter `{}` needs string", ::std::stringify!(#id)),
                    ::rua::Span::empty(),
                ))?
                .to_string();
        });
    }
    if let Map::Value = m {
        return Ok(quote! { let #pmut #id = #at.clone(); });
    }
    if let Map::Ty(t) | Map::Handle(t) = m {
        return Ok(quote! {
            let #pmut #id: #t = <#t as ::rua::bridge::RuaTy>::from_value(vm, #at)?;
        });
    }
    // 容器形参（`Vec<T>` / `HashMap<String, V>`）与 `Ty` 同一条路：
    // `RuaTy` 的 impl 自己递归，宏这边不用按容器类型分情况。
    if let Map::Seq(t, _) | Map::Dict(t, _) = m {
        return Ok(quote! {
            let #pmut #id: #t = <#t as ::rua::bridge::RuaTy>::from_value(vm, #at)?;
        });
    }
    // `Option<T>` 形参：脚本侧 `T?`，`None` 就是 `Value::None`。
    // 用 `if let` 判空、内层仍按原来的 `&Value` 解，免得多一层 `match` 的绑定层级。
    if let Map::Opt(t) = m {
        let inner = unpack_arg(t, id, pmut, at)?;
        return Ok(quote! {
            let #pmut #id = if let ::rua::Value::None = #at {
                ::core::option::Option::None
            } else {
                ::core::option::Option::Some({ #inner #id })
            };
        });
    }
    // `Result<T, E>` 形参：脚本侧的 Result 是普通 enum（`$tag` 0=Ok、1=Err），
    // `Err` 的载荷是字符串，`E` 靠 `From<String>` 还原。
    if let Map::Res(t) = m {
        let inner = unpack_arg(t, id, pmut, &quote!(&__p))?;
        return Ok(quote! {
            let #pmut #id = {
                let __r = #at;
                let __tag = match vm.get_field(__r, "$tag") {
                    ::core::option::Option::Some(::rua::Value::Int(t)) => t,
                    _ => return Err(::rua::RuaError::new(
                        ::rua::ErrorKind::TypeMismatch,
                        ::std::format!(
                            "parameter `{}` is not a Result (no `$tag`)",
                            ::std::stringify!(#id)
                        ),
                        ::rua::Span::empty(),
                    )),
                };
                let __p = vm.get_field(__r, "$0").ok_or_else(|| ::rua::RuaError::new(
                    ::rua::ErrorKind::TypeMismatch,
                    ::std::format!(
                        "the Result of parameter `{}` has no payload `$0`",
                        ::std::stringify!(#id)
                    ),
                    ::rua::Span::empty(),
                ))?;
                if __tag == 0 {
                    ::std::result::Result::Ok({ #inner #id })
                } else {
                    let __e = vm.host_text(&__p).unwrap_or_default().to_string();
                    ::std::result::Result::Err(::std::convert::From::from(__e))
                }
            };
        });
    }
    let (pat, want) = match m {
        Map::Int => (quote!(::rua::Value::Int), "int"),
        Map::Float => (quote!(::rua::Value::Float), "float"),
        Map::Bool => (quote!(::rua::Value::Bool), "bool"),
        _ => {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                "parameters do not support this type form",
            ));
        }
    };
    Ok(quote! {
        let #pmut #id = match #at {
            #pat(v) => *v,
            other => return Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("parameter `{}` needs {}, got {:?}", ::std::stringify!(#id), #want, other.kind()),
                ::rua::Span::empty(),
            )),
        };
    })
}

fn ret_ty(out: &ReturnType) -> syn::Result<Option<Map>> {
    match out {
        ReturnType::Default => Ok(None),
        ReturnType::Type(_, t) => {
            let m = map_ty(t)?;
            if let Map::Str = m {
                return Err(syn::Error::new(
                    t.span(),
                    "return `String` instead (`&str` cannot borrow a string out of the GC heap)",
                ));
            }
            Ok(Some(m))
        }
    }
}

/// 函数返回值 → `Value`。
fn pack_ret(m: &Map, v: &Ts) -> Ts {
    match m {
        Map::Int => quote!(::rua::Value::Int(#v)),
        Map::Float => quote!(::rua::Value::Float(#v)),
        Map::Bool => quote!(::rua::Value::Bool(#v)),
        Map::Str | Map::OwnedStr => quote!(vm.host_string(&#v)),
        Map::Value => quote!(#v),
        Map::Ty(t) | Map::Handle(t) => quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?),
        Map::Seq(t, _) | Map::Dict(t, _) => {
            quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?)
        }
        Map::Opt(t) => {
            let inner = pack_ret(t, &quote!(x));
            quote!(match #v { ::std::option::Option::Some(x) => #inner, ::std::option::Option::None => ::rua::Value::None })
        }
        Map::Res(t) => {
            let inner = pack_ret(t, &quote!(x));
            // 到脚本侧是一个真 `Result` 值（`std.result` 的普通 enum），
            // 不是 panic —— 脚本可以 `match`，也可以照着 `Err(e)` 往外传。
            quote!(match #v {
                ::std::result::Result::Ok(x) => {
                    let __p = #inner;
                    vm.make_enum("Result", "Ok", ::std::option::Option::Some(__p))?
                }
                ::std::result::Result::Err(e) => {
                    let __s = ::std::format!("{e}");
                    let __m = vm.host_string(&__s);
                    vm.make_enum("Result", "Err", ::std::option::Option::Some(__m))?
                }
            })
        }
    }
}

// ---------------------------------------------------------------------------
// ty：Rust 类型导出成脚本 struct
// ---------------------------------------------------------------------------

#[proc_macro_attribute]
pub fn ty(attr: TokenStream, item: TokenStream) -> TokenStream {
    let it = syn::parse_macro_input!(item as syn::Item);
    let module = match parse_module_opt(attr, "`#[rua::ty]`") {
        Ok(m) => m,
        Err(e) => return e.into_compile_error().into(),
    };
    let r = match &it {
        syn::Item::Struct(s) => expand_ty(s, module.as_deref()),
        syn::Item::Enum(e) => expand_ty_enum(e, module.as_deref()),
        other => Err(syn::Error::new(
            other.span(),
            "`#[rua::ty]` supports only struct and enum",
        )),
    };
    match r {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `enum Color { Red, Rgb(i64, i64, i64), Named { tag: String } }` →
/// 交给分析器的 enum 形状 + `impl RuaTy for Color`。
///
/// **tag 按声明顺序从 0 编**，和脚本侧同一条规则（声明顺序即 ABI，重排变体
/// 等于改契约）。三种变体形态对应脚本侧的三种载荷：单元、`$0`/`$1` 位置、
/// 源码字段名。
fn expand_ty_enum(e: &syn::ItemEnum, module: Option<&str>) -> syn::Result<Ts> {
    let name = &e.ident;
    let script_name = script_type_name(module, &name.to_string());
    let reg_name = format_ident!("__rua_ty_{}", name);
    if !e.generics.params.is_empty() {
        return Err(syn::Error::new(
            e.generics.span(),
            "`#[rua::ty]` does not support generics: the only parameterized types in Rua are array/dict/Result",
        ));
    }

    let mut specs: Vec<Ts> = Vec::new();
    let mut to_arms: Vec<Ts> = Vec::new();
    let mut from_arms: Vec<Ts> = Vec::new();

    for (idx, v) in e.variants.iter().enumerate() {
        let vident = &v.ident;
        let vname = vident.to_string();
        let tag = idx as u32;
        // match 上的 tag 是 i64（`$tag` 存的是 `Value::Int`）
        let tag_i = idx as i64;

        match &v.fields {
            syn::Fields::Unit => {
                specs.push(quote!((#vname, #tag, (&[]) as &[&str])));
                to_arms.push(quote! {
                    Self::#vident => vm.make_enum(
                        <Self as ::rua::bridge::RuaTy>::NAME,
                        #vname,
                        ::core::option::Option::None,
                    )?,
                });
                from_arms.push(quote!(#tag_i => Self::#vident,));
            }
            syn::Fields::Unnamed(u) => {
                let mut ty_strs: Vec<Ts> = Vec::new();
                let mut binds: Vec<syn::Ident> = Vec::new();
                let mut payload: Vec<Ts> = Vec::new();
                let mut unpack: Vec<Ts> = Vec::new();
                for (i, f) in u.unnamed.iter().enumerate() {
                    let m = map_ty(&f.ty)?;
                    ty_strs.push(ty_str_expr(&m));
                    let b = format_ident!("__v{}", i);
                    binds.push(b.clone());
                    let slot = syn::LitStr::new(&format!("${i}"), proc_macro2::Span::call_site());
                    let packed = pack_field(&m, &quote!(*#b), &f.ty)?;
                    payload.push(quote!(__f.push((#slot, #packed));));
                    let got = quote!(__get(#slot)?);
                    unpack.push(unpack_field(&m, &got, name, &f.ty)?);
                }
                specs.push(quote!((#vname, #tag, (&[#(#ty_strs),*]) as &[&str])));
                to_arms.push(quote! {
                    Self::#vident(#(#binds),*) => {
                        // 先收进 Vec 再调：`pack_field` 里的 `host_string` 要 `&mut vm`，
                        // 直接写在实参里会和 `make_enum_fields` 的接收者借用打架
                        let mut __f: ::std::vec::Vec<(&'static str, ::rua::Value)> =
                            ::std::vec::Vec::new();
                        #(#payload)*
                        vm.make_enum_fields(
                            <Self as ::rua::bridge::RuaTy>::NAME,
                            #vname,
                            &__f,
                        )?
                    }
                });
                from_arms.push(quote!(#tag_i => Self::#vident(#(#unpack),*),));
            }
            syn::Fields::Named(n) => {
                let mut ty_strs: Vec<Ts> = Vec::new();
                let mut fids: Vec<syn::Ident> = Vec::new();
                let mut binds: Vec<syn::Ident> = Vec::new();
                let mut payload: Vec<Ts> = Vec::new();
                let mut unpack: Vec<Ts> = Vec::new();
                for f in n.named.iter() {
                    let fid = f.ident.as_ref().expect("a named field");
                    let m = map_ty(&f.ty)?;
                    let s = format!("{}:{}", fid, rua_ty(&m));
                    ty_strs.push(quote!(#s));
                    let b = format_ident!("__v_{}", fid);
                    fids.push(fid.clone());
                    binds.push(b.clone());
                    let slot = syn::LitStr::new(&fid.to_string(), proc_macro2::Span::call_site());
                    let packed = pack_field(&m, &quote!(*#b), &f.ty)?;
                    payload.push(quote!(__f.push((#slot, #packed));));
                    let got = quote!(__get(#slot)?);
                    let u = unpack_field(&m, &got, name, &f.ty)?;
                    unpack.push(quote!(#fid: #u));
                }
                specs.push(quote!((#vname, #tag, (&[#(#ty_strs),*]) as &[&str])));
                to_arms.push(quote! {
                    Self::#vident { #(#fids: #binds),* } => {
                        let mut __f: ::std::vec::Vec<(&'static str, ::rua::Value)> =
                            ::std::vec::Vec::new();
                        #(#payload)*
                        vm.make_enum_fields(
                            <Self as ::rua::bridge::RuaTy>::NAME,
                            #vname,
                            &__f,
                        )?
                    }
                });
                from_arms.push(quote!(#tag_i => Self::#vident { #(#unpack),* },));
            }
        }
    }

    Ok(quote! {
        #e

        /// 把 enum 的形状交给分析器：变体名、tag、载荷类型。
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #reg_name(ext: &mut ::rua::ExternalSymbols) {
            ext.declare_enum(#script_name, &[#(#specs),*]);
        }

        impl ::rua::bridge::RuaTy for #name {
            const NAME: &'static str = #script_name;

            fn to_value(
                &self,
                vm: &mut ::rua::Vm,
            ) -> ::std::result::Result<::rua::Value, ::rua::RuaError> {
                ::std::result::Result::Ok(match self {
                    #(#to_arms)*
                })
            }

            fn from_value(
                vm: &::rua::Vm,
                v: &::rua::Value,
            ) -> ::std::result::Result<Self, ::rua::RuaError> {
                let __get = |field: &str| {
                    vm.get_field(v, field).ok_or_else(|| {
                        ::rua::RuaError::new(
                            ::rua::ErrorKind::TypeMismatch,
                            ::std::format!(
                                "`{}` needs field `{field}`, got {:?}",
                                <Self as ::rua::bridge::RuaTy>::NAME,
                                v.kind()
                            ),
                            ::rua::Span::empty(),
                        )
                    })
                };
                let __tag = match vm.get_field(v, "$tag") {
                    ::core::option::Option::Some(::rua::Value::Int(t)) => t,
                    _ => {
                        return ::std::result::Result::Err(::rua::RuaError::new(
                            ::rua::ErrorKind::TypeMismatch,
                            ::std::format!(
                                "`{}` has a missing or non-int `$tag`",
                                <Self as ::rua::bridge::RuaTy>::NAME
                            ),
                            ::rua::Span::empty(),
                        ));
                    }
                };
                ::std::result::Result::Ok(match __tag {
                    #(#from_arms)*
                    other => {
                        return ::std::result::Result::Err(::rua::RuaError::new(
                            ::rua::ErrorKind::TypeMismatch,
                            ::std::format!(
                                "`{}` has no variant with tag {other}",
                                <Self as ::rua::bridge::RuaTy>::NAME
                            ),
                            ::rua::Span::empty(),
                        ));
                    }
                })
            }
        }
    })
}

/// `struct Point { x: i64, y: i64 }` →
/// 交给分析器的 `struct Point { x: int, y: int }` + `impl RuaTy for Point`。
///
/// **值语义**：`to_value` 拷字段，`from_value` 拷回来。脚本改字段不回写 Rust。
fn expand_ty(s: &syn::ItemStruct, module: Option<&str>) -> syn::Result<Ts> {
    let name = &s.ident;
    let script_name = script_type_name(module, &name.to_string());
    let claim = claim_ident(&script_name);
    let reg_name = format_ident!("__rua_ty_{}", name);
    let syn::Fields::Named(named) = &s.fields else {
        return Err(syn::Error::new(
            s.span(),
            "`#[rua::ty]` supports only structs with named fields (a Rua `struct` has no tuple form)",
        ));
    };
    if !s.generics.params.is_empty() {
        return Err(syn::Error::new(
            s.generics.span(),
            "`#[rua::ty]` does not support generics: the only parameterized types in Rua are array/dict/Result",
        ));
    }

    let mut field_strs: Vec<Ts> = Vec::new();
    let mut push: Vec<Ts> = Vec::new();
    let mut build: Vec<Ts> = Vec::new();
    for f in named.named.iter() {
        let fid = f.ident.as_ref().expect("a named field");
        let m = map_ty(&f.ty)?;
        let ty_s = ty_str_expr(&m);
        field_strs.push(quote!((::std::stringify!(#fid), #ty_s)));

        let packed = pack_field(&m, &quote!(self.#fid), &f.ty)?;
        push.push(quote!(__f.push((::std::stringify!(#fid), #packed));));

        let got = quote!(__get(::std::stringify!(#fid))?);
        let unpacked = unpack_field(&m, &got, name, &f.ty)?;
        build.push(quote!(#fid: #unpacked));
    }

    Ok(quote! {
        #s

        /// 脚本名占位：同一个脚本名只能有一个来源。
        ///
        /// `#[rua::handle]` 会生成**同名**常量，两者同时标上就是 `E0428`
        /// （rustc 报"重复定义"）。这是"一类型可两导，但脚本名必须不同"
        /// 这条规则唯一能落到编译期的检查点 —— 宏之间看不见彼此，
        /// 只能靠往同一个名字空间里放标记。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        const #claim: () = ();

        /// 把 struct 的形状交给分析器：脚本里 `p.x` 的类型推导靠这张表。
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #reg_name(ext: &mut ::rua::ExternalSymbols) {
            ext.declare_struct(#script_name, &[#(#field_strs),*]);
        }

        impl ::rua::bridge::RuaTy for #name {
            const NAME: &'static str = #script_name;

            fn to_value(
                &self,
                vm: &mut ::rua::Vm,
            ) -> ::std::result::Result<::rua::Value, ::rua::RuaError> {
                let mut __f: ::std::vec::Vec<(&'static str, ::rua::Value)> =
                    ::std::vec::Vec::new();
                #(#push)*
                vm.make_struct(<Self as ::rua::bridge::RuaTy>::NAME, &__f)
            }

            fn from_value(
                vm: &::rua::Vm,
                v: &::rua::Value,
            ) -> ::std::result::Result<Self, ::rua::RuaError> {
                let __get = |field: &str| {
                    vm.get_field(v, field).ok_or_else(|| {
                        ::rua::RuaError::new(
                            ::rua::ErrorKind::TypeMismatch,
                            ::std::format!(
                                "`{}` needs field `{field}`, got {:?}",
                                <Self as ::rua::bridge::RuaTy>::NAME,
                                v.kind()
                            ),
                            ::rua::Span::empty(),
                        )
                    })
                };
                ::std::result::Result::Ok(#name { #(#build),* })
            }
        }
    })
}

// ---------------------------------------------------------------------------
// impls：`impl Point { fn norm(&self) }` 里的方法导出成 `Point.norm`
// ---------------------------------------------------------------------------

#[proc_macro_attribute]
pub fn impls(attr: TokenStream, item: TokenStream) -> TokenStream {
    let imp = syn::parse_macro_input!(item as syn::ItemImpl);
    let module = match parse_module_opt(attr, "`#[rua::impls]`") {
        Ok(m) => m,
        Err(e) => return e.into_compile_error().into(),
    };
    match expand_impls(&imp, module.as_deref()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `#[rua::handle] impl File { … }`：把 Rust 对象以**引用**形式交给脚本。
///
/// 和 `#[rua::impls]` 的唯一差别是 `self` 怎么来：那边从脚本对象拷一份，这边
/// 借的是宿主那个真对象（`Rc<RefCell<T>>`）。方法签名、参数、返回值全一样。
///
/// 标在 `impl` 上而不是 `struct` 上：没有 `impl` 的句柄在脚本里什么也做不了
/// （不能构造、不能调方法），那一层没有存在的意义。
///
/// `struct` 自己不用改，也不需要 `#[rua::ty]` —— 句柄不摊字段，脚本侧看到的是
/// 一个 `<File#3>` 这样的引用。
#[proc_macro_attribute]
pub fn handle(attr: TokenStream, item: TokenStream) -> TokenStream {
    let imp = syn::parse_macro_input!(item as syn::ItemImpl);
    let module = match parse_module_opt(attr, "`#[rua::handle]`") {
        Ok(m) => m,
        Err(e) => return e.into_compile_error().into(),
    };
    if imp.generics.params.is_empty() {
        // 泛型 impl 与 `#[rua::impls]` 一样不支持，下面的展开会报。
    }
    match expand_impls_as(&imp, module.as_deref(), SelfMode::Handle) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `impl` 块里 `self` 从哪来：值投影（`RuaTy`）还是句柄（`RuaHandle`）。
///
/// 两者的差别只在这一处 —— 方法签名、参数拆包、返回装箱全一样。分开是因为
/// 语义完全不同：`RuaTy` 拷一份进来（方法里改了不回写），`RuaHandle` 借的是
/// 宿主那个真对象（改了就是改了）。
#[derive(Clone, Copy, PartialEq)]
enum SelfMode {
    /// `#[rua::impls]`：`self` 从脚本对象拷一份。
    Value,
    /// `#[rua::handle]`：`self` 是宿主对象，按 `RefCell` 借。
    Handle,
}

/// 作用在固有 `impl` 块上，把每个方法挂成脚本侧的 `Point.norm`。
///
/// 类型从 `impl` 的 self type 推出来，不用手写字符串 —— 这是它和
/// `#[rua::func(method = "…")]` 的分工：有 Rust 类型可挂就走这里。
///
/// **值语义**：`self` 从脚本对象拷一份进去（`RuaTy::from_value`），
/// 方法里改字段不回写脚本对象。要改脚本对象请走 `#[rua::interface]`。
fn expand_impls(imp: &syn::ItemImpl, module: Option<&str>) -> syn::Result<Ts> {
    expand_impls_as(imp, module, SelfMode::Value)
}

/// 两者的共同实现。`mode` 只影响 `self` 怎么绑，其余完全一样 —— 所以
/// `#[rua::handle]` 不用另抄一份 400 行的生成器。
fn expand_impls_as(
    imp: &syn::ItemImpl,
    module: Option<&str>,
    mode: SelfMode,
) -> syn::Result<Ts> {
    // 报错里点的必须是用户写的那一个宏：模式不同、错误相同，照着另一个宏去改
    // 只会白折腾一遍。
    let attr = match mode {
        SelfMode::Value => "`#[rua::impls]`",
        SelfMode::Handle => "`#[rua::handle]`",
    };
    if !imp.generics.params.is_empty() {
        return Err(syn::Error::new(
            imp.generics.span(),
            format!("{attr} does not support generic impls: the only parameterized types in Rua are array/dict/Result"),
        ));
    }
    let syn::Type::Path(tp) = &*imp.self_ty else {
        return Err(syn::Error::new(
            imp.self_ty.span(),
            format!("the self type of {attr} must be a simple path (`impl Point`)"),
        ));
    };
    let ty_ident = tp
        .path
        .segments
        .last()
        .map(|s| s.ident.clone())
        .ok_or_else(|| syn::Error::new(imp.self_ty.span(), "empty type path"))?;
    let ty_name = ty_ident.to_string();
    let script_ty = script_type_name(module, &ty_name);
    let ty_ty = &*imp.self_ty;

    // 句柄：多一份 `RuaHandle` 实现，并在分析器里登记"这是个句柄类型"
    // （不是 struct —— 脚本不能 `File { … }` 造一个出来）。
    //
    // `impl RuaHandle` 与脚本名占位常量**只由固有 impl 生成**：同一个类型可以有
    // 好几个标了 `#[rua::handle]` 的 impl（固有 + 若干 trait impl），每个都生成
    // 一份就成了"重复实现"/"重复定义"。固有 impl 是注册点，trait impl 只挂方法。
    // `declare_handle` 两边都调（幂等），这样只写 trait impl 也能让脚本认得类型名。
    let claim = claim_ident(&script_ty);
    let handle_impl = if mode == SelfMode::Handle && imp.trait_.is_none() {
        quote! {
            /// 脚本名占位，与 `#[rua::ty]` 生成的是同一个名字 ——
            /// 两者撞上就是编译期的"重复定义"，见 `#[rua::ty]` 那处注释。
            #[doc(hidden)]
            #[allow(non_upper_case_globals)]
            const #claim: () = ();

            impl ::rua::bridge::RuaHandle for #ty_ty {
                const NAME: &'static str = #script_ty;
            }
        }
    } else {
        quote!()
    };
    let handle_declare = if mode == SelfMode::Handle {
        quote!(ext.declare_handle(#script_ty);)
    } else {
        quote!()
    };

    // `impl Codec for Point` 也要能导出方法：Rust 侧已经写了一份实现，没必要再
    // 抄一遍固有 `impl`。方法挂到的还是 `Point`（脚本侧 `p.encode()`），trait 名
    // 只用来选调用形式（`<Point as Codec>::encode`）和区分生成的标识符 —— 同一
    // 类型既有固有 impl 又有 trait impl 时，两个宏各自生成的函数不能同名。
    let trait_path = imp.trait_.as_ref().map(|(_, p, _)| p);
    let trait_suffix = trait_path
        .and_then(|p| p.segments.last())
        .map(|s| format!("_{}", s.ident))
        .unwrap_or_default();

    let install = format_ident!("__rua_methods_{}{}", ty_ident, trait_suffix);
    let declare = format_ident!("__rua_methods_{}{}_declare", ty_ident, trait_suffix);
    let manifest = format_ident!("__RUA_METHODS_{}{}", ty_name.to_uppercase(), trait_suffix.to_uppercase());

    let mut wrappers: Vec<Ts> = Vec::new();
    let mut installs: Vec<Ts> = Vec::new();
    let mut declares: Vec<Ts> = Vec::new();
    let mut entries: Vec<Ts> = Vec::new();
    // 关联函数 `(脚本名, 参数个数)`：喂给 `Compiler::with_hosts`，宿主不用手抄。
    let mut assoc: Vec<Ts> = Vec::new();
    let hosts_manifest = format_ident!("__RUA_HOSTS_{}{}", ty_name.to_uppercase(), trait_suffix.to_uppercase());

    for item in &imp.items {
        let syn::ImplItem::Fn(m) = item else {
            return Err(syn::Error::new(
                item.span(),
                format!("{attr} supports methods only, not associated constants / types"),
            ));
        };
        if !m.sig.generics.params.is_empty() {
            return Err(syn::Error::new(
                m.sig.generics.span(),
                format!("{attr} does not support generic methods: Rua methods take no type parameters"),
            ));
        }
        let mname = &m.sig.ident;

        // 接收者三种形态，决定 `self` 怎么交给方法；**没有 `self` 就是关联函数**
        // （脚本里 `Point::origin(..)`）—— 它不在类型方法表里，走宿主函数表那条路。
        let mut recv: Option<&syn::Receiver> = None;
        let mut params: Vec<(syn::Ident, Type, Option<syn::token::Mut>)> = Vec::new();
        for (i, arg) in m.sig.inputs.iter().enumerate() {
            match arg {
                FnArg::Receiver(r) => {
                    if i != 0 {
                        return Err(syn::Error::new(r.span(), "`self` must be the first parameter"));
                    }
                    recv = Some(r);
                }
                FnArg::Typed(t) => {
                    let Pat::Ident(pi) = &*t.pat else {
                        return Err(syn::Error::new(
                            t.pat.span(),
                            "parameters must be written `name: type` (no pattern destructuring)",
                        ));
                    };
                    params.push((pi.ident.clone(), (*t.ty).clone(), pi.mutability));
                }
            }
        }

        let by_mut = recv.is_some_and(|r| r.reference.is_some() && r.mutability.is_some());
        // 关联函数没有接收者：`args[0]` 就是第一个显式参数。
        let base: usize = if recv.is_some() { 1 } else { 0 };
        if trait_path.is_some() && recv.is_none() {
            // trait 的方法一定有 `self`；写成关联函数只可能是想导出一个普通函数，
            // 那该用 `#[rua::func]` 或固有 `impl` —— 别在这里猜。
            return Err(syn::Error::new(
                m.sig.span(),
                "methods in a trait impl must take `self`; to export an associated function, use an inherent `impl` or `#[rua::func]`",
            ));
        }
        let bind = match (mode, recv) {
            (_, None) => quote!(),
            // 句柄：`self` 是宿主对象，借来用，不拷。`try_borrow_mut` 而不是
            // `borrow_mut` —— 脚本在方法里回调同一个对象时，这里会拿到一条
            // 明确的错误，而不是 panic。
            (SelfMode::Handle, Some(r)) => {
                if r.reference.is_none() {
                    return Err(syn::Error::new(
                        r.span(),
                        "methods on handle types must take `&self` or `&mut self`: taking the value by move drops the host object",
                    ));
                }
                let borrow = if by_mut {
                    quote!(__h.try_borrow_mut())
                } else {
                    quote!(__h.try_borrow())
                };
                let what = if by_mut { "a mutable borrow" } else { "a borrow" };
                let m = quote! {
                    let __h =
                        <#ty_ty as ::rua::bridge::RuaHandle>::from_handle(vm, &args[0])?;
                    let mut __self_ = #borrow.map_err(|_| ::rua::RuaError::new(
                        ::rua::ErrorKind::HostError,
                        ::std::format!("`{}` is already in use; cannot get {}", #script_ty, #what),
                        ::rua::Span::empty(),
                    ))?;
                };
                m
            }
            (SelfMode::Value, Some(_)) if by_mut => {
                quote!(let mut __self_ = <#ty_ty as ::rua::bridge::RuaTy>::from_value(vm, &args[0])?;)
            }
            (SelfMode::Value, Some(_)) => {
                quote!(let __self_ = <#ty_ty as ::rua::bridge::RuaTy>::from_value(vm, &args[0])?;)
            }
        };
        let give_self = match recv {
            None => quote!(),
            // 句柄按值取走要 `Clone`，那语义上又变回"拷一份"了 —— 拒绝。
            Some(_) if mode == SelfMode::Handle && by_mut => quote!(&mut *__self_),
            Some(_) if mode == SelfMode::Handle => quote!(&*__self_),
            Some(r) if r.reference.is_none() => quote!(__self_),
            Some(_) if by_mut => quote!(&mut __self_),
            Some(_) => quote!(&__self_),
        };

        let mut rua_params: Vec<Ts> = Vec::new();
        let mut param_names: Vec<Ts> = Vec::new();
        let mut unpack: Vec<Ts> = Vec::new();
        let mut call_args: Vec<Ts> = Vec::new();
        for (i, (id, ty, pmut)) in params.iter().enumerate() {
            let slot = syn::Index::from(i + base);
            let at = quote!(&args[#slot]);
            let mp = map_ty(ty)?;
            rua_params.push(ty_str_expr(&mp));
            param_names.push(quote!(stringify!(#id)));
            unpack.push(unpack_arg(&mp, id, pmut.as_ref(), &at)?);
            call_args.push(if let Map::Str = mp {
                quote!(&#id)
            } else {
                quote!(#id)
            });
        }

        // 关联函数没有接收者，调用里就不能留 `#give_self` 那个占位（会多一个逗号）。
        let call = match trait_path {
            // trait 方法走全限定形式：`Point::m` 只在内联可见且不歧义时成立，
            // `<Point as Codec>::m` 永远指向这一份实现。
            Some(path) => quote!(<#ty_ty as #path>::#mname(#give_self #(, #call_args)*)),
            None if recv.is_some() => quote!(#ty_ty::#mname(#give_self #(, #call_args)*)),
            None => quote!(#ty_ty::#mname(#(#call_args),*)),
        };

        let is_assoc = recv.is_none();
        let ret = ret_ty(&m.sig.output)?;
        // 构造器：无接收者、返回类型就是自己。`Counter { n: 5 }` 编成一次
        // `Counter::new(5)` —— 声明进 `handle_ctors`，不进宿主函数表（它返回的
        // 是句柄，不是脚本能自己装箱的值）。
        let is_ctor = is_assoc
            && mode == SelfMode::Handle
            && matches!(
                &m.sig.output,
                syn::ReturnType::Type(_, t)
                    if match &**t {
                        syn::Type::Path(p) => p.path.segments.last().is_some_and(
                            |s| s.ident == ty_ident || s.ident == "Self"
                        ),
                        _ => false,
                    }
            );
        let (ret_decl, finish) = if is_ctor {
            (
                quote!(::core::option::Option::<&str>::None),
                quote! {
                    let __out = #call;
                    Ok(<#ty_ty as ::rua::bridge::RuaHandle>::share_rc(
                        ::std::rc::Rc::new(::std::cell::RefCell::new(__out)),
                        vm,
                    ))
                },
            )
        } else {
            match &ret {
            None => (
                quote!(::core::option::Option::<&str>::None),
                quote! {
                    #call;
                    Ok(::rua::Value::None)
                },
            ),
            Some(mp) => {
                let r = ty_str_expr(mp);
                let packed = pack_ret(mp, &quote!(__out));
                (
                    quote!(::core::option::Option::Some(#r)),
                    quote! {
                        let __out = #call;
                        Ok(#packed)
                    },
                )
            }
        }
        };

        let wrapper = if is_assoc {
            format_ident!("__rua_assoc_{}_{}", ty_ident, mname)
        } else {
            format_ident!("__rua_method_{}_{}{}", ty_ident, mname, trait_suffix)
        };
        wrappers.push(quote! {
            #[doc(hidden)]
            #[allow(non_snake_case, unused_mut)]
            fn #wrapper(
                vm: &mut ::rua::Vm,
                args: &[::rua::Value],
            ) -> ::std::result::Result<::rua::Value, ::rua::RuaError> {
                #bind
                #(#unpack)*
                #finish
            }
        });

        let mname_s = mname.to_string();
        let arity = params.len();
        if is_assoc {
            // 关联函数进宿主函数表（`Point::origin` 就是它的脚本名），不进类型方法表。
            let full = format!("{script_ty}::{mname}");
            assoc.push(quote! { (#full, #arity) });
            installs.push(quote!(vm.register(#full, #wrapper);));
            declares.push(if is_ctor {
                quote! {
                    ext.declare_handle_ctor(#script_ty, #full, &[#(#param_names),*]);
                }
            } else {
                // 带名字声明：`render_rua` 才能印出可读签名（否则一律 `a0`）。
                quote! {
                    {
                        let __ps: ::std::vec::Vec<(&str, &str)> =
                            ::std::vec![#((#param_names, #rua_params)),*];
                        let __ret: ::core::option::Option<&str> = #ret_decl;
                        ext.declare_host_fn_named(#full, &__ps, __ret.as_deref());
                    }
                }
            });
        } else {
            entries.push(quote! { (#script_ty, #mname_s) });
            installs.push(quote! {
                vm.register_type_method(
                    #script_ty,
                    #mname_s,
                    #arity,
                    ::std::rc::Rc::new(#wrapper),
                );
            });
            declares.push(quote! {
                {
                    let __ps: ::std::vec::Vec<&str> =
                        ::std::vec![#(#rua_params),*];
                    let __ret: ::core::option::Option<&str> = #ret_decl;
                    ext.declare_builtin_method(
                        #script_ty,
                        #mname_s,
                        &__ps,
                        __ret.as_deref(),
                    );
                }
            });
        }
    }

    Ok(quote! {
        #imp

        #handle_impl

        #(#wrappers)*

        /// 挂上类型方法：脚本里 `p.norm()` 走的就是这里。
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #install(vm: &mut ::rua::Vm) {
            #(#installs)*
        }

        /// 把方法签名交给分析器（`declare_builtin_method`，参数不含接收者）。
        #[doc(hidden)]
        #[allow(non_snake_case)]
        pub fn #declare(ext: &mut ::rua::ExternalSymbols) {
            #handle_declare
            #(#declares)*
        }

        /// 这个方法列表，喂给 `Compiler::with_type_methods`。
        ///
        /// 编译器不知道宿主挂了哪些方法（descriptor 里没有它们），少了这份清单，
        /// 静态调用点会直接报"`Point` 没有方法 `norm`"而不是降级成动态分派。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #manifest: &[(&'static str, &'static str)] = &[#(#entries),*];

        /// 关联函数清单 `(脚本名, 参数个数)`，喂给 `Compiler::with_hosts`。
        ///
        /// 没有关联函数就是空切片 —— 统一形状，宿主不用分情况写。
        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #hosts_manifest: &[(&'static str, usize)] = &[#(#assoc),*];
    })
}

/// 字段：Rust 值 → `Value`。
fn pack_field(m: &Map, v: &Ts, ty: &Type) -> syn::Result<Ts> {
    Ok(match m {
        Map::Int => quote!(::rua::Value::Int(#v)),
        Map::Float => quote!(::rua::Value::Float(#v)),
        Map::Bool => quote!(::rua::Value::Bool(#v)),
        Map::OwnedStr => quote!(vm.host_string(&#v)),
        Map::Value => quote!(#v.clone()),
        Map::Ty(t) | Map::Handle(t) => quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?),
        Map::Seq(t, _) | Map::Dict(t, _) => {
            quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?)
        }
        Map::Str => {
            return Err(syn::Error::new(
                ty.span(),
                "use `String` for fields: `&str` cannot borrow from the object itself",
            ));
        }
        // 取引用再 `match`：`v` 可能是 `self.field`（借出去的字段），不能 move
        Map::Opt(t) => {
            let inner = pack_field(t, &quote!(*x), ty)?;
            quote!(match &#v {
                ::std::option::Option::Some(x) => #inner,
                ::std::option::Option::None => ::rua::Value::None,
            })
        }
        // `Result<T, E>` 到脚本侧是 `std.result` 的那个普通 enum：`Ok(x)` / `Err(消息)`。
        // `E` 只借 `Display`（和返回值的口径一致）。
        Map::Res(t) => {
            let inner = pack_field(t, &quote!(*x), ty)?;
            quote!(match &#v {
                ::std::result::Result::Ok(x) => {
                    let __p = #inner;
                    vm.make_enum("Result", "Ok", ::core::option::Option::Some(__p))?
                }
                ::std::result::Result::Err(e) => {
                    let __s = ::std::format!("{e}");
                    let __m = vm.host_string(&__s);
                    vm.make_enum("Result", "Err", ::core::option::Option::Some(__m))?
                }
            })
        }
    })
}

/// 字段：`Value` → Rust 值。
fn unpack_field(m: &Map, got: &Ts, tyname: &syn::Ident, ty: &Type) -> syn::Result<Ts> {
    let msg = format!("field of `{tyname}`");
    Ok(match m {
        Map::Int => quote!(match #got {
            ::rua::Value::Int(i) => i,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{} is not int, got {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::Float => quote!(match #got {
            ::rua::Value::Float(f) => f,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{} is not float, got {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::Bool => quote!(match #got {
            ::rua::Value::Bool(b) => b,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{} is not bool, got {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::OwnedStr => quote!(vm
            .host_text(&#got)
            .ok_or_else(|| ::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{} is not string", #msg),
                ::rua::Span::empty(),
            ))?
            .to_string()),
        Map::Value => quote!(#got),
        Map::Ty(t) | Map::Handle(t) => quote!(<#t as ::rua::bridge::RuaTy>::from_value(vm, &#got)?),
        Map::Seq(t, _) | Map::Dict(t, _) => {
            quote!(<#t as ::rua::bridge::RuaTy>::from_value(vm, &#got)?)
        }
        Map::Opt(t) => {
            let inner = unpack_field(t, &quote!(__v), tyname, ty)?;
            quote!(match #got {
                ::rua::Value::None => ::core::option::Option::None,
                __v => ::core::option::Option::Some(#inner),
            })
        }
        // 脚本侧的 `Result` 是普通 enum（`$tag` 0=Ok、1=Err，载荷在 `$0`）。
        // `Ok` 里的值按内层类型解；`Err` 是字符串，靠 `E: From<String>` 还原 ——
        // 宿主自己的错误类型不满足这条时会在 Rust 编译期报，比运行期猜要好。
        Map::Res(t) => {
            let inner = unpack_field(t, &quote!(__v), tyname, ty)?;
            quote!(match #got {
                __r => {
                    let __tag = match vm.get_field(&__r, "$tag") {
                        ::core::option::Option::Some(::rua::Value::Int(t)) => t,
                        _ => return ::std::result::Result::Err(::rua::RuaError::new(
                            ::rua::ErrorKind::TypeMismatch,
                            ::std::format!("{} is not a Result (no `$tag`)", #msg),
                            ::rua::Span::empty(),
                        )),
                    };
                    let __p = vm.get_field(&__r, "$0").ok_or_else(|| ::rua::RuaError::new(
                        ::rua::ErrorKind::TypeMismatch,
                        ::std::format!("the Result of {} has no payload `$0`", #msg),
                        ::rua::Span::empty(),
                    ))?;
                    if __tag == 0 {
                        let __v = __p;
                        ::std::result::Result::Ok(#inner)
                    } else {
                        let __e = vm.host_text(&__p).unwrap_or_default().to_string();
                        ::std::result::Result::Err(::std::convert::From::from(__e))
                    }
                }
            })
        }
        Map::Str => {
            return Err(syn::Error::new(
                ty.span(),
                "fields do not support `&str` yet (it cannot borrow from the object itself; use `String`)",
            ));
        }
    })
}


