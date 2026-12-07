//! 过程宏：把 Rust 函数与 trait 导出成脚本可调用的绑定。
//!
//! 两个入口（原型）：
//! - `#[rua::interface]`：一个自定义 trait → Rua 的 `trait` 声明（`.ruai` 文本）
//!   + `impl Trait for RuaObj`（让脚本对象能当 Rust 侧的 `T: Trait` 用）。
//! - `#[rua::func]`：一个函数 → 宿主函数包装 + 声明（名字/参数类型/返回类型）
//!   + `install(vm)`。参数写成 `impl Trait` 或 `C: Trait` 时，包装里换成
//!   `RuaObj`，由 `interface` 生成的 impl 接住。
//!
//! 类型映射（原型只覆盖这几个）：
//! `i64 → int`、`f64 → float`、`bool → bool`、`&str / String → string`、
//! `Option<T> → T?`（返回值）、`Value → any`、`() → 无返回值`。
//! **返回值不支持 `Result`**：Rua 的错误通道就是 panic，`Err` 没有可恢复的地方。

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
pub fn interface(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let tr = syn::parse_macro_input!(item as ItemTrait);
    match expand_interface(&tr) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_interface(tr: &ItemTrait) -> syn::Result<Ts> {
    let name = &tr.ident;
    let stub_name = format_ident!("__RUA_STUB_{}", name.to_string().to_uppercase());

    // 三种语言里没有的东西，早点说清楚，别指望生成的 impl 报一句难懂的错。
    if tr.colon_token.is_some() {
        return Err(syn::Error::new(
            tr.span(),
            "`#[rua::interface]` 不支持超 trait：Rua 的 trait 没有继承",
        ));
    }
    if !tr.generics.params.is_empty() {
        return Err(syn::Error::new(
            tr.generics.span(),
            "`#[rua::interface]` 不支持泛型 trait：Rua 的类型参数只有 array/dict/Result 三种写法",
        ));
    }

    let mut stub = format!("pub trait {name} {{\n");
    let mut impl_methods = Vec::new();

    for item in &tr.items {
        let TraitItem::Fn(m) = item else {
            return Err(syn::Error::new(
                item.span(),
                "`#[rua::interface]` 只支持方法，不支持常量 / 类型项",
            ));
        };
        if m.default.is_some() {
            return Err(syn::Error::new(
                m.span(),
                "`#[rua::interface]` 暂不支持默认方法（Rua 侧的 trait 还没有默认实现语义）",
            ));
        }
        let mname = &m.sig.ident;

        if !m.sig.generics.params.is_empty() {
            return Err(syn::Error::new(
                m.sig.generics.span(),
                "`#[rua::interface]` 不支持泛型方法：Rua 的 trait 方法没有类型参数",
            ));
        }

        let mut params = Vec::new();
        let mut recv = None;
        for (i, arg) in m.sig.inputs.iter().enumerate() {
            match arg {
                FnArg::Receiver(r) => {
                    if i != 0 {
                        return Err(syn::Error::new(r.span(), "`self` 必须是第一个参数"));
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
                            "参数要写成 `名字: 类型`（不支持模式解构）",
                        ));
                    };
                    params.push((id.ident.clone(), (*t.ty).clone()));
                }
            }
        }
        let Some(recv) = recv else {
            return Err(syn::Error::new(
                m.sig.span(),
                "`#[rua::interface]` 只支持实例方法（第一个参数 `self`）",
            ));
        };

        // Rua 侧声明
        stub.push_str(&format!("    fn {mname}(self"));
        for (id, ty) in &params {
            let m = map_ty(ty)?;
            stub.push_str(&format!(", {}: {}", id, rua_ty(&m)));
        }
        stub.push(')');
        if let Some(r) = ret_ty(&m.sig.output)? {
            stub.push_str(&format!(" -> {}", rua_ty(&r)));
        }
        stub.push('\n');

        impl_methods.push(impl_method(name, mname, recv, &params, &m.sig.output)?);
    }
    stub.push_str("}\n");

    Ok(quote! {
        #tr

        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #stub_name: &str = #stub;

        impl #name for ::rua::bridge::RuaObj {
            #(#impl_methods)*
        }
    })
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
        if let Map::Ty(_) = m {
            return Err(syn::Error::new(
                ty.span(),
                "`#[rua::interface]` 的方法参数不支持宿主类型：`RuaTy` 的 `to_value` 要 `&mut Vm`，而 impl 里只有 `&self`",
            ));
        }
        pack.push(pack_arg(&m, id));
    }
    // 返回类型照抄 trait 声明 —— impl 的签名必须和 trait 逐字一致。
    let out_ty: Ts = match output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, t) => quote!(#t),
    };
    let ret_m = ret_ty(output)?;
    if let Some(Map::Res(_)) = ret_m {
        return Err(syn::Error::new(
            output.span(),
            "trait 方法不支持返回 `Result`：`impl` 的签名必须和 trait 逐字一致，`Err` 转不成任意 `E`",
        ));
    }
    if let Some(Map::Ty(_)) = ret_m {
        return Err(syn::Error::new(
            output.span(),
            "trait 方法不支持返回宿主类型：`RuaTy` 的 `from_value` 要 `&Vm`，impl 里借不到",
        ));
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
                .unwrap_or_else(|e| panic!("{}::{}{}", #tr_s, #mname_s, format!(" 在脚本里失败：{e}")));
            #unpack
        }
    })
}

/// `Value` → trait 方法声明的 Rust 返回类型。
fn unpack_expr(m: &Map, tr: &syn::Ident, mn: &syn::Ident) -> Ts {
    let msg = format!("{tr}::{mn} 的返回值");
    match m {
        Map::Int => quote!(match &__out {
            ::rua::Value::Int(i) => *i,
            other => panic!("{}不是 int，拿到 {:?}", #msg, other.kind()),
        }),
        Map::Float => quote!(match &__out {
            ::rua::Value::Float(f) => *f,
            other => panic!("{}不是 float，拿到 {:?}", #msg, other.kind()),
        }),
        Map::Bool => quote!(match &__out {
            ::rua::Value::Bool(b) => *b,
            other => panic!("{}不是 bool，拿到 {:?}", #msg, other.kind()),
        }),
        Map::OwnedStr | Map::Str => quote!(
            self.expect_text(&__out)
                .unwrap_or_else(|| panic!("{}不是 string", #msg))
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
                _ => quote!(v => panic!("trait 方法的嵌套 Option 暂不支持")),
            };
            quote!(match &__out {
                ::rua::Value::None => None,
                #arm,
                other => panic!("{}不是 {}?，拿到 {:?}", #msg, #want, other.kind()),
            })
        }
        Map::Res(_) => quote!(panic!("trait 方法返回 Result 暂不支持（错误即 panic）")),
        Map::Ty(_) => quote!(panic!("trait 方法的宿主类型返回值暂不支持")),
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
            Err(meta.error("未知选项（支持 name）"))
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
    let mod_ident = &m.ident;
    let tag = tag.map(str::to_string).unwrap_or_else(|| mod_ident.to_string());
    let declare = format_ident!("__rua_{}_declare", tag);
    let install = format_ident!("__rua_{}_install", tag);

    let Some((_, items)) = &m.content else {
        return Err(syn::Error::new(
            m.span(),
            "`#[rua::module]` 要跟内联 `mod x { ... }`：`mod x;` 的内容在别的文件里，宏看不到成员",
        ));
    };

    let mut decls = Vec::new();
    let mut calls = Vec::new();
    for it in items {
        let syn::Item::Fn(f) = it else { continue };
        let fid = &f.sig.ident;
        let cfg: Vec<&syn::Attribute> = f
            .attrs
            .iter()
            .filter(|a| a.path().is_ident("cfg"))
            .collect();
        let decl = format_ident!("__RUA_DECL_{}", fid.to_string().to_uppercase());
        let inst = format_ident!("__rua_install_{}", fid);
        decls.push(quote! {
            #(#cfg)*
            {
                let (n, p, r) = #mod_ident::#decl;
                ext.declare_host_fn_full(n, p, r);
            }
        });
        calls.push(quote! {
            #(#cfg)*
            #mod_ident::#inst(vm);
        });
    }

    Ok(quote! {
        #m

        #[doc(hidden)]
        #[allow(non_snake_case, unused_variables)]
        pub fn #declare(ext: &mut ::rua::ExternalSymbols) {
            #(#decls)*
        }

        #[doc(hidden)]
        #[allow(unused_variables)]
        pub fn #install(vm: &mut ::rua::Vm) {
            #(#calls)*
        }
    })
}

// ---------------------------------------------------------------------------
// func：函数导出
// ---------------------------------------------------------------------------

#[proc_macro_attribute]
pub fn func(attr: TokenStream, item: TokenStream) -> TokenStream {
    let f = syn::parse_macro_input!(item as ItemFn);
    let mut module: Option<String> = None;
    let mut rename: Option<String> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("module") {
            module = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else if meta.path.is_ident("name") {
            rename = Some(meta.value()?.parse::<syn::LitStr>()?.value());
            Ok(())
        } else {
            Err(meta.error("未知选项（支持 module / name）"))
        }
    });
    if let Err(e) = syn::parse::Parser::parse(parser, attr) {
        return e.to_compile_error().into();
    }
    match expand_func(&f, module.as_deref(), rename.as_deref()) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

fn expand_func(f: &ItemFn, module: Option<&str>, rename: Option<&str>) -> syn::Result<Ts> {
    let fname = &f.sig.ident;
    let script_name = rename.map(str::to_string).unwrap_or_else(|| fname.to_string());
    let host_name = match module {
        Some(m) => format!("__host_{m}_{script_name}"),
        None => format!("__host_{script_name}"),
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

    for (i, arg) in f.sig.inputs.iter().enumerate() {
        let FnArg::Typed(t) = arg else {
            return Err(syn::Error::new(arg.span(), "不支持 `self` 参数"));
        };
        let Pat::Ident(pi) = &*t.pat else {
            return Err(syn::Error::new(t.pat.span(), "参数要写成 `名字: 类型`"));
        };
        let id = &pi.ident;
        // 原函数的 `mut x: T` 要带过来：`&mut self` 的方法要在 by-value 参数上调。
        let pmut = pi.mutability;
        let slot = syn::Index::from(i);
        let at = quote!(&args[#slot]);

        // `impl Trait` 或泛型 `C: Trait` → RuaObj
        let trait_name = match &*t.ty {
            Type::ImplTrait(it) => it.bounds.iter().find_map(|b| match b {
                syn::TypeParamBound::Trait(tb) => tb.path.segments.last().map(|s| s.ident.clone()),
                _ => None,
            }),
            Type::Path(p) => p
                .path
                .segments
                .last()
                .map(|s| s.ident.clone())
                .and_then(|n| bounds.iter().find(|(g, _)| *g == n).map(|(_, tr)| tr.clone())),
            _ => None,
        };
        if let Some(tr) = trait_name {
            rua_params.push(format!("dyn {tr}"));
            unpack.push(quote! {
                let #pmut #id = ::rua::bridge::RuaObj::new(vm, args[#slot].clone())?;
            });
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

    Ok(quote! {
        #f

        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #decl: (&'static str, &'static [&'static str], Option<&'static str>) =
            (#host_name, &[#(#params_slice),*], #ret_decl);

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
        }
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
                "不支持的引用类型（原型只支持 `&str`）",
            ))
        }
        Type::Path(p) => {
            let seg = p
                .path
                .segments
                .last()
                .ok_or_else(|| syn::Error::new(p.span(), "空类型路径"))?;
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
                // 脚本只有 i64 / f64，这几个是最容易手滑的。
                "i8" | "i16" | "i32" | "u8" | "u16" | "u32" | "u64" | "isize" | "usize"
                | "f32" => Err(syn::Error::new(
                    seg.span(),
                    format!("脚本只有 `i64` / `f64`，`{}` 请换掉", seg.ident),
                )),
                // 其余一律当"用 `#[rua::ty]` 导出过的类型"：没实现 `RuaTy`
                // 会在编译期报未满足的 trait bound，指向的是真原因。
                _ => Ok(Map::Ty(ty.clone())),
            }
        }
        _ => Err(syn::Error::new(ty.span(), "不支持的类型")),
    }
}

fn first_generic(args: &PathArguments, span: proc_macro2::Span) -> syn::Result<&Type> {
    let PathArguments::AngleBracketed(ab) = args else {
        return Err(syn::Error::new(span, "缺少类型参数"));
    };
    ab.args
        .iter()
        .find_map(|a| match a {
            GenericArgument::Type(t) => Some(t),
            _ => None,
        })
        .ok_or_else(|| syn::Error::new(span, "缺少类型参数"))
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
    }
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

/// Rust 实参 → `Value`（trait impl 里用，`self` 是 `RuaObj`）。
fn pack_arg(m: &Map, id: &syn::Ident) -> Ts {
    match m {
        Map::Int => quote!(::rua::Value::Int(#id)),
        Map::Float => quote!(::rua::Value::Float(#id)),
        Map::Bool => quote!(::rua::Value::Bool(#id)),
        Map::Str => quote!(self.str_value(#id)),
        Map::OwnedStr => quote!(self.str_value(&#id)),
        Map::Value => quote!(#id.clone()),
        Map::Opt(_) | Map::Res(_) => quote!(panic!("trait 方法的 Option/Result 参数暂不支持")),
        Map::Ty(_) => quote!(panic!("trait 方法的宿主类型参数暂不支持")),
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
                    ::std::format!("参数 `{}` 需要 string", ::std::stringify!(#id)),
                    ::rua::Span::empty(),
                ))?
                .to_string();
        });
    }
    if let Map::Value = m {
        return Ok(quote! { let #pmut #id = #at.clone(); });
    }
    if let Map::Ty(t) = m {
        return Ok(quote! {
            let #pmut #id: #t = <#t as ::rua::bridge::RuaTy>::from_value(vm, #at)?;
        });
    }
    let (pat, want) = match m {
        Map::Int => (quote!(::rua::Value::Int), "int"),
        Map::Float => (quote!(::rua::Value::Float), "float"),
        Map::Bool => (quote!(::rua::Value::Bool), "bool"),
        _ => {
            return Err(syn::Error::new(
                proc_macro2::Span::call_site(),
                "参数暂不支持 Option / Result（原型只支持返回值）",
            ));
        }
    };
    Ok(quote! {
        let #pmut #id = match #at {
            #pat(v) => *v,
            other => return Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("参数 `{}` 需要 {}，拿到 {:?}", ::std::stringify!(#id), #want, other.kind()),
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
                    "返回值请用 `String`（`&str` 借不出 GC 堆里的字符串）",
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
        Map::Ty(t) => quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?),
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
pub fn ty(_attr: TokenStream, item: TokenStream) -> TokenStream {
    let s = syn::parse_macro_input!(item as syn::ItemStruct);
    match expand_ty(&s) {
        Ok(ts) => ts.into(),
        Err(e) => e.to_compile_error().into(),
    }
}

/// `struct Point { x: i64, y: i64 }` →
/// `.ruai` 里的 `pub struct Point { x: int, y: int }` + `impl RuaTy for Point`。
///
/// **值语义**：`to_value` 拷字段，`from_value` 拷回来。脚本改字段不回写 Rust。
fn expand_ty(s: &syn::ItemStruct) -> syn::Result<Ts> {
    let name = &s.ident;
    let stub_name = format_ident!("__RUA_STUB_{}", name.to_string().to_uppercase());
    let syn::Fields::Named(named) = &s.fields else {
        return Err(syn::Error::new(
            s.span(),
            "`#[rua::ty]` 只支持具名字段的 struct（Rua 的 `struct` 没有元组形式）",
        ));
    };
    if !s.generics.params.is_empty() {
        return Err(syn::Error::new(
            s.generics.span(),
            "`#[rua::ty]` 不支持泛型：Rua 的类型参数只有 array/dict/Result 三种写法",
        ));
    }

    let mut stub = format!("pub struct {name} {{");
    let mut push: Vec<Ts> = Vec::new();
    let mut build: Vec<Ts> = Vec::new();
    for (i, f) in named.named.iter().enumerate() {
        let fid = f.ident.as_ref().expect("具名字段");
        let m = map_ty(&f.ty)?;
        if i > 0 {
            stub.push(',');
        }
        stub.push_str(&format!(" {fid}: {}", rua_ty(&m)));

        let packed = pack_field(&m, &quote!(self.#fid), &f.ty)?;
        push.push(quote!(__f.push((::std::stringify!(#fid), #packed));));

        let got = quote!(__get(::std::stringify!(#fid))?);
        let unpacked = unpack_field(&m, &got, name, &f.ty)?;
        build.push(quote!(#fid: #unpacked));
    }
    stub.push_str(" }");

    Ok(quote! {
        #s

        #[doc(hidden)]
        #[allow(non_upper_case_globals)]
        pub const #stub_name: &str = #stub;

        impl ::rua::bridge::RuaTy for #name {
            const NAME: &'static str = ::std::stringify!(#name);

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
                                "`{}` 需要字段 `{field}`，拿到 {:?}",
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

/// 字段：Rust 值 → `Value`。
fn pack_field(m: &Map, v: &Ts, ty: &Type) -> syn::Result<Ts> {
    Ok(match m {
        Map::Int => quote!(::rua::Value::Int(#v)),
        Map::Float => quote!(::rua::Value::Float(#v)),
        Map::Bool => quote!(::rua::Value::Bool(#v)),
        Map::OwnedStr => quote!(vm.host_string(&#v)),
        Map::Value => quote!(#v.clone()),
        Map::Ty(t) => quote!(<#t as ::rua::bridge::RuaTy>::to_value(&#v, vm)?),
        Map::Str => {
            return Err(syn::Error::new(
                ty.span(),
                "字段用 `String`：`&str` 借不到自己身上",
            ));
        }
        Map::Opt(_) | Map::Res(_) => {
            return Err(syn::Error::new(
                ty.span(),
                "字段暂不支持 `Option` / `Result`（原型只做平铺字段）",
            ));
        }
    })
}

/// 字段：`Value` → Rust 值。
fn unpack_field(m: &Map, got: &Ts, tyname: &syn::Ident, ty: &Type) -> syn::Result<Ts> {
    let msg = format!("`{tyname}` 的字段");
    Ok(match m {
        Map::Int => quote!(match #got {
            ::rua::Value::Int(i) => i,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{}不是 int，拿到 {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::Float => quote!(match #got {
            ::rua::Value::Float(f) => f,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{}不是 float，拿到 {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::Bool => quote!(match #got {
            ::rua::Value::Bool(b) => b,
            other => return ::std::result::Result::Err(::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{}不是 bool，拿到 {:?}", #msg, other.kind()),
                ::rua::Span::empty(),
            )),
        }),
        Map::OwnedStr => quote!(vm
            .host_text(&#got)
            .ok_or_else(|| ::rua::RuaError::new(
                ::rua::ErrorKind::TypeMismatch,
                ::std::format!("{}不是 string", #msg),
                ::rua::Span::empty(),
            ))?
            .to_string()),
        Map::Value => quote!(#got),
        Map::Ty(t) => quote!(<#t as ::rua::bridge::RuaTy>::from_value(vm, &#got)?),
        Map::Str | Map::Opt(_) | Map::Res(_) => {
            return Err(syn::Error::new(
                ty.span(),
                "字段暂不支持 `&str` / `Option` / `Result`",
            ));
        }
    })
}

