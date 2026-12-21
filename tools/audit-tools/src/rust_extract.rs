//! Rust-экстрактор на `syn` (ТЗ v2.1 §4.3.2).
//!
//! Ловушки, которые здесь закрыты:
//! - span начинается с первого атрибута (doc-комментарии syn тоже считает атрибутами);
//! - cfg-ветки внутри тела (`#[cfg(mobile)] { Err(..) }` + `#[cfg(not(mobile))] { ... }`)
//!   анализируются отдельно: `install_or_update` НЕ заглушка, потому что не все ветки Err;
//! - `generate_handler!` парсится из токенов макроса (syn не раскрывает макросы);
//! - ОR-паттерны разворачиваются в альтернативы, wildcard `_` помечается отдельно;
//! - `include!`/`macro_rules!` — hazard, file-level доказательства живости ограничены.

use crate::ir::*;
use crate::model::Span;
use proc_macro2::{Span as PmSpan, TokenStream, TokenTree};
use std::collections::BTreeMap;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{Attribute, Expr, Item, Pat, Stmt, UseTree, Visibility};

/// Извлечь факты из исходника. Ошибка разбора не роняет прогон: файл честно
/// помечается `parse_error`, а discovery позже капнет его до advisory.
pub fn extract_rust(rel: &str, source: &str) -> RustFacts {
    let file = match syn::parse_file(source) {
        Ok(file) => file,
        Err(err) => {
            return RustFacts {
                parse_error: Some(format!("{rel}: {err}")),
                ..RustFacts::default()
            };
        }
    };

    let mut ctx = ExtractCtx {
        rel: rel.to_string(),
        facts: RustFacts::default(),
        in_test: false,
    };
    ctx.walk_items(&file.items, None);
    ctx.finish();
    ctx.facts
}

struct ExtractCtx {
    rel: String,
    facts: RustFacts,
    in_test: bool,
}

impl ExtractCtx {
    fn span(&self, sp: PmSpan) -> Span {
        Span::new(self.rel.clone(), sp.start().line as u32, sp.end().line as u32)
    }

    fn walk_items(&mut self, items: &[Item], in_impl: Option<String>) {
        for item in items {
            match item {
                Item::Fn(item_fn) => self.push_fn(item_fn, in_impl.clone()),
                Item::Mod(item_mod) => self.push_mod(item_mod),
                Item::Use(item_use) => self.push_use(item_use),
                Item::Const(item_const) => self.push_const(item_const),
                Item::Static(item_static) => self.push_static(item_static),
                Item::Enum(item_enum) => self.push_enum(item_enum),
                Item::Struct(item_struct) => self.facts.structs.push(ItemDef {
                    name: item_struct.ident.to_string(),
                    span: self.span(item_struct.span()),
                    cfg: cfgs(&item_struct.attrs),
                    is_pub: is_pub(&item_struct.vis),
                    allow_dead_code: allows_dead_code(&item_struct.attrs),
                }),
                Item::Trait(item_trait) => self.facts.traits.push(ItemDef {
                    name: item_trait.ident.to_string(),
                    span: self.span(item_trait.span()),
                    cfg: cfgs(&item_trait.attrs),
                    is_pub: is_pub(&item_trait.vis),
                    allow_dead_code: allows_dead_code(&item_trait.attrs),
                }),
                Item::Impl(item_impl) => self.push_impl(item_impl),
                Item::Type(item_type) => self.facts.structs.push(ItemDef {
                    name: item_type.ident.to_string(),
                    span: self.span(item_type.span()),
                    cfg: cfgs(&item_type.attrs),
                    is_pub: is_pub(&item_type.vis),
                    allow_dead_code: allows_dead_code(&item_type.attrs),
                }),
                Item::Macro(item_macro) => {
                    self.push_item_macro(item_macro);
                }
                _ => {}
            }
        }
    }

    fn push_fn(&mut self, item_fn: &syn::ItemFn, in_impl: Option<String>) {
        self.push_fn_like(
            item_fn.sig.ident.to_string(),
            &item_fn.attrs,
            &item_fn.vis,
            &item_fn.sig,
            &item_fn.block,
            item_fn.span(),
            in_impl,
        );
    }

    fn push_fn_like(
        &mut self,
        name: String,
        attrs_list: &[Attribute],
        vis: &Visibility,
        sig: &syn::Signature,
        block: &syn::Block,
        item_span: PmSpan,
        in_impl: Option<String>,
    ) {
        let mut visitor = BodyVisitor::new(self.rel.clone());
        visitor.fn_name = Some(name.clone());
        visitor.visit_block(block);
        let body = visitor.classify_block(block);
        let shadowed = visitor.shadowed_params(sig);
        let mut cfg = cfgs(attrs_list);
        cfg.extend(visitor.branch_cfgs);
        cfg.sort();
        cfg.dedup();
        let attrs = attrs_list
            .iter()
            .filter_map(|a| a.path().segments.last().map(|s| s.ident.to_string()))
            .collect();

        self.facts.fns.push(FnDef {
            name,
            span: self.span(item_span),
            is_test: self.in_test || cfg.iter().any(|c| c == "test"),
            cfg,
            is_pub: is_pub(vis),
            attrs,
            behavior: body,
            stub: None,
            shadowed_params: shadowed,
            in_impl: in_impl.clone(),
            allow_dead_code: allows_dead_code(attrs_list),
        });
        self.facts.refs.extend(visitor.refs);
        self.facts.match_arms.extend(visitor.arms);
        self.facts.conds.extend(visitor.conds);
        self.facts.hazards.extend(visitor.hazards);
        self.facts.handler_commands.extend(visitor.handler_commands);
    }

    fn push_mod(&mut self, item_mod: &syn::ItemMod) {
        let cfg = cfgs(&item_mod.attrs);
        let path_attr = item_mod
            .attrs
            .iter()
            .find(|a| a.path().is_ident("path"))
            .and_then(|a| match &a.meta {
                syn::Meta::NameValue(nv) => match &nv.value {
                    Expr::Lit(lit) => match &lit.lit {
                        syn::Lit::Str(s) => Some(s.value()),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            });
        self.facts.mods.push(ModDecl {
            name: item_mod.ident.to_string(),
            span: self.span(item_mod.span()),
            is_pub: is_pub(&item_mod.vis),
            cfg: cfg.clone(),
            path_attr,
            inline: item_mod.content.is_some(),
        });

        if let Some((_, items)) = &item_mod.content {
            let prev_test = self.in_test;
            self.in_test = prev_test || cfg.iter().any(|c| c == "test");
            self.walk_items(items, None);
            self.in_test = prev_test;
        }
    }

    fn push_use(&mut self, item_use: &syn::ItemUse) {
        let mut paths = Vec::new();
        flatten_use(&item_use.tree, &mut Vec::new(), &mut paths);
        paths.sort();
        paths.dedup();
        self.facts.uses.push(UseDecl {
            paths,
            span: self.span(item_use.span()),
            is_pub: is_pub(&item_use.vis),
            cfg: cfgs(&item_use.attrs),
        });
    }

    fn push_const(&mut self, item_const: &syn::ItemConst) {
        let mut strings = Vec::new();
        collect_string_literals(&item_const.expr, &mut strings);
        let items = self.const_items(&item_const.expr);
        let bool_value = bool_lit(&item_const.expr);
        self.facts.consts.push(ConstDef {
            name: item_const.ident.to_string(),
            span: self.span(item_const.span()),
            cfg: cfgs(&item_const.attrs),
            is_pub: is_pub(&item_const.vis),
            strings,
            bool_value,
            items,
            allow_dead_code: allows_dead_code(&item_const.attrs),
        });
    }

    fn push_static(&mut self, item_static: &syn::ItemStatic) {
        let mut strings = Vec::new();
        collect_string_literals(&item_static.expr, &mut strings);
        let items = self.const_items(&item_static.expr);
        let bool_value = bool_lit(&item_static.expr);
        self.facts.consts.push(ConstDef {
            name: item_static.ident.to_string(),
            span: self.span(item_static.span()),
            cfg: cfgs(&item_static.attrs),
            is_pub: is_pub(&item_static.vis),
            strings,
            bool_value,
            items,
            allow_dead_code: allows_dead_code(&item_static.attrs),
        });
    }

    /// Элементы array-литерала константы: строки и имена путей каждого элемента
    /// (`ROUTERS` → запись `"9router"` ← `RouterKind::NodeBundle`).
    fn const_items(&self, expr: &Expr) -> Vec<ConstItem> {
        let mut array = None;
        match expr {
            Expr::Array(array_expr) => array = Some(array_expr),
            Expr::Reference(reference) => {
                if let Expr::Array(array_expr) = reference.expr.as_ref() {
                    array = Some(array_expr);
                }
            }
            Expr::Paren(paren) => {
                if let Expr::Array(array_expr) = paren.expr.as_ref() {
                    array = Some(array_expr);
                }
            }
            _ => {}
        }
        let Some(array) = array else { return Vec::new() };
        array
            .elems
            .iter()
            .map(|elem| {
                let mut strings = Vec::new();
                collect_string_literals(elem, &mut strings);
                let mut paths = Vec::new();
                collect_path_names(elem, &mut paths);
                paths.sort();
                paths.dedup();
                ConstItem {
                    span: self.span(elem.span()),
                    strings,
                    paths,
                }
            })
            .collect()
    }

    fn push_enum(&mut self, item_enum: &syn::ItemEnum) {
        let mut variants: Vec<String> = item_enum
            .variants
            .iter()
            .map(|v| v.ident.to_string())
            .collect();
        variants.sort();
        self.facts.enums.push(EnumDef {
            name: item_enum.ident.to_string(),
            span: self.span(item_enum.span()),
            cfg: cfgs(&item_enum.attrs),
            is_pub: is_pub(&item_enum.vis),
            non_exhaustive: has_attr(&item_enum.attrs, "non_exhaustive"),
            variants,
            allow_dead_code: allows_dead_code(&item_enum.attrs),
        });
    }

    fn push_impl(&mut self, item_impl: &syn::ItemImpl) {
        let self_ty = type_name(&item_impl.self_ty);
        self.facts.impls.push(ImplDef {
            self_ty: self_ty.clone(),
            trait_: item_impl
                .trait_
                .as_ref()
                .map(|(_, path, _)| path_to_string(path)),
            span: self.span(item_impl.span()),
            cfg: cfgs(&item_impl.attrs),
            allow_dead_code: allows_dead_code(&item_impl.attrs),
        });
        for item in &item_impl.items {
            if let syn::ImplItem::Fn(method) = item {
                self.push_fn_like(
                    method.sig.ident.to_string(),
                    &method.attrs,
                    &method.vis,
                    &method.sig,
                    &method.block,
                    method.span(),
                    Some(self_ty.clone()),
                );
            }
        }
    }

    fn push_item_macro(&mut self, item_macro: &syn::ItemMacro) {
        let path = path_to_string(&item_macro.mac.path);
        if item_macro.mac.path.is_ident("macro_rules") {
            self.facts.hazards.push(Hazard {
                kind: HazardKind::MacroRules,
                detail: "macro_rules! может ссылаться на произвольные символы".to_string(),
                span: self.span(item_macro.span()),
            });
            return;
        }
        if last_segment(&item_macro.mac.path).as_deref() == Some("generate_handler") {
            self.facts
                .handler_commands
                .extend(macro_command_paths(item_macro.mac.tokens.clone()));
        }
        if is_include_macro(&path) {
            self.facts.hazards.push(Hazard {
                kind: HazardKind::Include,
                detail: format!("{path}! делает границы файла прозрачными"),
                span: self.span(item_macro.span()),
            });
        }
    }

    /// Постобработка: stub-детекторы требуют видеть ВСЕ cfg-варианты функции.
    fn finish(&mut self) {
        finalize_stubs(&mut self.facts.fns);
        self.facts.handler_commands.sort();
        self.facts.handler_commands.dedup();
        self.facts.refs.sort_by(|a, b| {
            (a.span.start_line, &a.path).cmp(&(b.span.start_line, &b.path))
        });
        self.facts
            .match_arms
            .sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
        self.facts.fns.sort_by(|a, b| {
            (a.span.start_line, &a.name).cmp(&(b.span.start_line, &b.name))
        });
        self.facts.consts.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
        self.facts.enums.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
        self.facts.uses.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
        self.facts.mods.sort_by(|a, b| a.span.start_line.cmp(&b.span.start_line));
    }
}

// ---------------------------------------------------------------------------
// Тело функции: поведение, cfg-ветки, ссылки, match, макросы
// ---------------------------------------------------------------------------

struct BodyVisitor {
    rel: String,
    refs: Vec<NameRef>,
    arms: Vec<MatchArm>,
    conds: Vec<CondSpan>,
    hazards: Vec<Hazard>,
    handler_commands: Vec<String>,
    branch_cfgs: Vec<String>,
    shadow_lets: Vec<String>,
    fn_name: Option<String>,
}

impl BodyVisitor {
    fn new(rel: String) -> Self {
        Self {
            rel,
            refs: Vec::new(),
            arms: Vec::new(),
            conds: Vec::new(),
            hazards: Vec::new(),
            handler_commands: Vec::new(),
            branch_cfgs: Vec::new(),
            shadow_lets: Vec::new(),
            fn_name: None,
        }
    }

    fn span(&self, sp: PmSpan) -> Span {
        Span::new(self.rel.clone(), sp.start().line as u32, sp.end().line as u32)
    }

    /// Классификация тела с учётом `#[cfg(..)]`-блоков: Real побеждает всегда.
    fn classify_block(&mut self, block: &syn::Block) -> Behavior {
        if block.stmts.is_empty() {
            return Behavior::Empty;
        }
        let mut saw_real = false;
        let mut saw_error = false;
        for stmt in &block.stmts {
            let cfgs = stmt_cfgs(stmt);
            let class = classify_stmt(stmt);
            if !cfgs.is_empty() {
                self.branch_cfgs.extend(cfgs);
            }
            match class {
                StmtClass::Real => saw_real = true,
                StmtClass::Error => saw_error = true,
                StmtClass::Neutral => {}
            }
        }
        if saw_real {
            Behavior::Real
        } else if saw_error {
            Behavior::ErrorOnly
        } else {
            // Одни лишь подготовки (`let ..`, `let _ = ..`) без Err/Ok — не заглушка.
            Behavior::Real
        }
    }

    /// Параметры, перекрытые `let <param> = ...` в теле (M10).
    fn shadowed_params(&self, sig: &syn::Signature) -> Vec<String> {
        let params: Vec<String> = sig
            .inputs
            .iter()
            .filter_map(|arg| match arg {
                syn::FnArg::Typed(pat_type) => simple_pat_name(&pat_type.pat),
                syn::FnArg::Receiver(_) => None,
            })
            .collect();
        // Тени собираются в visit_local; параметры фильтруются здесь.
        let mut out: Vec<String> = self
            .shadow_lets
            .iter()
            .filter(|name| params.contains(name))
            .cloned()
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StmtClass {
    Real,
    Error,
    Neutral,
}

fn classify_stmt(stmt: &Stmt) -> StmtClass {
    match stmt {
        // `let` — подготовка, а не эффект: `let id = s.parse()?; Err(..)` остаётся error-only.
        Stmt::Local(_) => StmtClass::Neutral,
        Stmt::Expr(expr, _) => classify_expr(expr),
        Stmt::Macro(_) | Stmt::Item(_) => StmtClass::Real,
    }
}

fn classify_expr(expr: &Expr) -> StmtClass {
    match expr {
        Expr::Block(block) => classify_block_expr(&block.block),
        Expr::Return(ret) => match ret.expr.as_deref() {
            Some(expr) => classify_expr(expr),
            None => StmtClass::Neutral,
        },
        Expr::Paren(paren) => classify_expr(&paren.expr),
        Expr::Tuple(tuple) if tuple.elems.is_empty() => StmtClass::Neutral,
        Expr::Call(call) if path_name(&call.func).as_deref() == Some("Err") => StmtClass::Error,
        _ => StmtClass::Real,
    }
}

fn classify_block_expr(block: &syn::Block) -> StmtClass {
    let mut saw_real = false;
    let mut saw_error = false;
    for stmt in &block.stmts {
        match classify_stmt(stmt) {
            StmtClass::Real => saw_real = true,
            StmtClass::Error => saw_error = true,
            StmtClass::Neutral => {}
        }
    }
    if saw_real {
        StmtClass::Real
    } else if saw_error {
        StmtClass::Error
    } else {
        StmtClass::Neutral
    }
}

impl<'ast> Visit<'ast> for BodyVisitor {
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        // Вложенная fn внутри тела — отдельный символ (в IR её нет), но ссылки в её
        // теле — реальные использования: хост зовёт `gateway_endpoint` из вложенной
        // `async fn build_cloud_endpoint` (идиома cfg-развилки). Без спуска такие
        // ссылки терялись и pub-контракт ложно уходил в D1. Собираем только refs,
        // не меняя классификацию поведения внешней fn.
        let mut nested = BodyVisitor::new(self.rel.clone());
        nested.fn_name = Some(node.sig.ident.to_string());
        for stmt in &node.block.stmts {
            nested.visit_stmt(stmt);
        }
        self.refs.extend(nested.refs);
    }

    /// `use` внутри тела функции (локальный импорт тяжёлого крейта — частый
    /// паттерн) тоже ссылка: без него dep, используемый только так, выглядит
    /// неиспользуемым при вырезании функции (what-if freed_deps, бэктест 6de12a8).
    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        let mut paths = Vec::new();
        flatten_use(&node.tree, &mut Vec::new(), &mut paths);
        for path in paths {
            let name = path.rsplit("::").next().unwrap_or(&path).to_string();
            self.refs.push(NameRef {
                path,
                name,
                span: self.span(node.span()),
                kind: RefKind::Path,
            });
        }
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        if let Pat::Ident(pat) = &node.pat {
            self.shadow_lets.push(pat.ident.to_string());
        }
        visit::visit_local(self, node);
    }

    /// syn 2 в дефолтном `visit_pat` для `Pat::Path` вызывает `visit_expr_path`:
    /// паттерны (`Kind::Old => ..`) попадали в refs как «использование». Паттерны —
    /// не ссылки; обходим только типы внутри (`x: Foo`), чтобы не терять RefKind::Type.
    fn visit_pat(&mut self, node: &'ast syn::Pat) {
        match node {
            syn::Pat::Type(pat_type) => self.visit_type(&pat_type.ty),
            syn::Pat::Reference(reference) => self.visit_pat(&reference.pat),
            syn::Pat::Paren(paren) => self.visit_pat(&paren.pat),
            syn::Pat::Tuple(tuple) => {
                for elem in &tuple.elems {
                    self.visit_pat(elem);
                }
            }
            syn::Pat::TupleStruct(tuple) => {
                for elem in &tuple.elems {
                    self.visit_pat(elem);
                }
            }
            syn::Pat::Struct(item) => {
                for field in &item.fields {
                    self.visit_pat(&field.pat);
                }
            }
            syn::Pat::Slice(slice) => {
                for elem in &slice.elems {
                    self.visit_pat(elem);
                }
            }
            syn::Pat::Or(or_pat) => {
                for case in &or_pat.cases {
                    self.visit_pat(case);
                }
            }
            _ => {}
        }
    }

    fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
        self.refs.push(NameRef {
            path: path_to_string(&node.path),
            name: node
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default(),
            span: self.span(node.span()),
            kind: RefKind::Path,
        });
        visit::visit_expr_path(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Some(name) = path_name(&node.func) {
            self.refs.push(NameRef {
                path: path_to_string(expr_path(&node.func)),
                name,
                span: self.span(node.span()),
                kind: RefKind::Call,
            });
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        self.refs.push(NameRef {
            path: node.method.to_string(),
            name: node.method.to_string(),
            span: self.span(node.span()),
            kind: RefKind::Method,
        });
        visit::visit_expr_method_call(self, node);
    }

    fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
        self.refs.push(NameRef {
            path: path_to_string(&node.path),
            name: node
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default(),
            span: self.span(node.span()),
            kind: RefKind::Type,
        });
        visit::visit_type_path(self, node);
    }

    fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
        if let Some(cond) = cond_text(&node.cond) {
            self.conds.push(CondSpan {
                cond,
                then_span: self.span(node.then_branch.span()),
                else_span: node
                    .else_branch
                    .as_ref()
                    .map(|(_, else_expr)| self.span(else_expr.span())),
            });
        }
        visit::visit_expr_if(self, node);
    }

    fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
        for arm in &node.arms {
            let mut alternatives = Vec::new();
            flatten_pat(&arm.pat, &mut alternatives);
            self.arms.push(MatchArm {
                alternatives,
                span: self.span(arm.span()),
                fn_name: self.fn_name.clone(),
            });
        }
        visit::visit_expr_match(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        let path = path_to_string(&node.path);
        if last_segment(&node.path).as_deref() == Some("generate_handler") {
            self.handler_commands
                .extend(macro_command_paths(node.tokens.clone()));
        }
        if is_include_macro(&path) {
            self.hazards.push(Hazard {
                kind: HazardKind::Include,
                detail: format!("{path}! делает границы файла прозрачными"),
                span: self.span(node.span()),
            });
        }
        for ident in macro_ident_refs(node.tokens.clone()) {
            self.refs.push(NameRef {
                path: ident.clone(),
                name: ident,
                span: self.span(node.span()),
                kind: RefKind::Macro,
            });
        }
        // Квалифицированные пути внутри макросов (`vec![Box::new(shell::Bash)]`,
        // `matches!(x, Kind::Variant)`, `json!({"k": fs::ReadFile})`): syn не
        // разбирает TokenStream макроса, поэтому достаём пути из токенов сами.
        for path in macro_path_refs(node.tokens.clone()) {
            let name = path.rsplit("::").next().unwrap_or(&path).to_string();
            self.refs.push(NameRef {
                path,
                name,
                span: self.span(node.span()),
                kind: RefKind::Path,
            });
        }
        visit::visit_macro(self, node);
    }
}

// ---------------------------------------------------------------------------
// Stub-детектор: группировка cfg-вариантов одной и той же функции
// ---------------------------------------------------------------------------

fn finalize_stubs(fns: &mut [FnDef]) {
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, f) in fns.iter().enumerate() {
        let key = format!("{}::{}", f.in_impl.clone().unwrap_or_default(), f.name);
        groups.entry(key).or_default().push(idx);
    }

    for idxs in groups.values() {
        let any_real = idxs.iter().any(|&i| fns[i].behavior == Behavior::Real);
        let any_test = idxs.iter().any(|&i| fns[i].is_test);
        if any_real || any_test {
            for &i in idxs {
                fns[i].stub = None;
            }
            continue;
        }
        let unconditional = idxs.iter().any(|&i| fns[i].cfg.is_empty());
        let complementary = idxs.iter().any(|&i| {
            fns[i]
                .cfg
                .iter()
                .any(|c| c.strip_prefix("not(").and_then(|x| x.strip_suffix(')')).is_some())
        });
        if !unconditional && !complementary {
            // Только `#[cfg(mobile)]`-ветка: это не доказанная заглушка на всех платформах.
            for &i in idxs {
                fns[i].stub = None;
            }
            continue;
        }
        for &i in idxs {
            fns[i].stub = match fns[i].behavior {
                Behavior::ErrorOnly => Some(StubKind::ErrorOnly),
                Behavior::Empty if fns[i].is_pub => Some(StubKind::EmptyNoop),
                _ => None,
            };
        }
    }
}

// ---------------------------------------------------------------------------
// Хелперы синтаксиса
// ---------------------------------------------------------------------------

fn is_pub(vis: &Visibility) -> bool {
    matches!(vis, Visibility::Public(_))
}

fn has_attr(attrs: &[Attribute], name: &str) -> bool {
    attrs.iter().any(|a| a.path().is_ident(name))
}

/// `#[allow(dead_code)]` / `#[allow(unused, dead_code)]` — аргументы allow
/// лежат в Meta::List tokens; ищем идентификатор `dead_code` в дереве токенов.
fn allows_dead_code(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("allow") {
            return false;
        }
        let syn::Meta::List(list) = &attr.meta else {
            return false;
        };
        list.tokens.clone().into_iter().any(|tt| match tt {
            proc_macro2::TokenTree::Ident(ident) => ident == "dead_code",
            proc_macro2::TokenTree::Group(group) => group.stream().into_iter().any(|inner| {
                matches!(inner, proc_macro2::TokenTree::Ident(ident) if ident == "dead_code")
            }),
            _ => false,
        })
    })
}

/// Нормализованные cfg-теги: `mobile`, `not(mobile)`, `feature="x"`, `all(...)`.
fn cfgs(attrs: &[Attribute]) -> Vec<String> {
    let mut out = Vec::new();
    for attr in attrs {
        if !attr.path().is_ident("cfg") {
            continue;
        }
        if let syn::Meta::List(list) = &attr.meta {
            out.push(list.tokens.to_string().replace(' ', ""));
        }
    }
    out.sort();
    out.dedup();
    out
}

fn stmt_cfgs(stmt: &Stmt) -> Vec<String> {
    match stmt {
        Stmt::Expr(expr, _) => match expr {
            Expr::Block(block) => cfgs(&block.attrs),
            Expr::If(expr_if) => cfgs(&expr_if.attrs),
            Expr::Match(expr_match) => cfgs(&expr_match.attrs),
            Expr::ForLoop(expr_for) => cfgs(&expr_for.attrs),
            Expr::While(expr_while) => cfgs(&expr_while.attrs),
            Expr::Loop(expr_loop) => cfgs(&expr_loop.attrs),
            Expr::Return(expr_ret) => cfgs(&expr_ret.attrs),
            Expr::Call(call) => cfgs(&call.attrs),
            Expr::MethodCall(call) => cfgs(&call.attrs),
            Expr::Assign(assign) => cfgs(&assign.attrs),
            Expr::Macro(mac) => cfgs(&mac.attrs),
            _ => Vec::new(),
        },
        Stmt::Local(local) => cfgs(&local.attrs),
        Stmt::Item(item) => item_cfgs(item),
        Stmt::Macro(mac) => cfgs(&mac.attrs),
    }
}

fn item_cfgs(item: &Item) -> Vec<String> {
    match item {
        Item::Fn(item) => cfgs(&item.attrs),
        Item::Const(item) => cfgs(&item.attrs),
        Item::Static(item) => cfgs(&item.attrs),
        Item::Struct(item) => cfgs(&item.attrs),
        Item::Enum(item) => cfgs(&item.attrs),
        Item::Use(item) => cfgs(&item.attrs),
        Item::Mod(item) => cfgs(&item.attrs),
        Item::Macro(item) => cfgs(&item.attrs),
        _ => Vec::new(),
    }
}

fn path_to_string(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn last_segment(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

fn path_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        Expr::Paren(paren) => path_name(&paren.expr),
        _ => None,
    }
}

fn expr_path(expr: &Expr) -> &syn::Path {
    match expr {
        Expr::Path(path) => &path.path,
        Expr::Paren(paren) => expr_path(&paren.expr),
        _ => unreachable!("expr_path вызван не для пути"),
    }
}

fn type_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path_to_string(&path.path),
        syn::Type::Reference(reference) => type_name(&reference.elem),
        syn::Type::Paren(paren) => type_name(&paren.elem),
        _ => "?".to_string(),
    }
}

fn simple_pat_name(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(ident) => Some(ident.ident.to_string()),
        Pat::Type(pat_type) => simple_pat_name(&pat_type.pat),
        _ => None,
    }
}

fn flatten_use(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<String>) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            flatten_use(&path.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Name(name) => {
            // `use crate::router::client::{self, X}` → путь модуля без хвоста
            // `::self`; иначе резолвер не узнаёт импорт самого модуля.
            if name.ident == "self" && !prefix.is_empty() {
                out.push(prefix.join("::"));
            } else {
                prefix.push(name.ident.to_string());
                out.push(prefix.join("::"));
                prefix.pop();
            }
        }
        UseTree::Rename(rename) => {
            prefix.push(rename.ident.to_string());
            out.push(prefix.join("::"));
            prefix.pop();
        }
        UseTree::Glob(_) => {
            prefix.push("*".to_string());
            out.push(prefix.join("::"));
            prefix.pop();
        }
        UseTree::Group(group) => {
            for item in &group.items {
                flatten_use(item, prefix, out);
            }
        }
    }
}

fn collect_string_literals(expr: &Expr, out: &mut Vec<String>) {
    struct LitVisitor<'a>(&'a mut Vec<String>);
    impl<'ast> Visit<'ast> for LitVisitor<'_> {
        fn visit_lit_str(&mut self, node: &'ast syn::LitStr) {
            self.0.push(node.value());
        }
    }
    LitVisitor(out).visit_expr(expr);
}

/// `true`/`false`, если значение — булев литерал (возможно, в скобках).
fn bool_lit(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Bool(value) => Some(value.value),
            _ => None,
        },
        Expr::Paren(paren) => bool_lit(&paren.expr),
        Expr::Reference(reference) => bool_lit(&reference.expr),
        _ => None,
    }
}

/// Имена последнего сегмента всех путей в выражении (`RouterKind::NodeBundle` → `NodeBundle`).
fn collect_path_names(expr: &Expr, out: &mut Vec<String>) {
    struct PathVisitor<'a>(&'a mut Vec<String>);
    impl<'ast> Visit<'ast> for PathVisitor<'_> {
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            if let Some(seg) = node.path.segments.last() {
                self.0.push(seg.ident.to_string());
            }
            visit::visit_expr_path(self, node);
        }

        fn visit_expr_struct(&mut self, node: &'ast syn::ExprStruct) {
            if let Some(seg) = node.path.segments.last() {
                self.0.push(seg.ident.to_string());
            }
            visit::visit_expr_struct(self, node);
        }

        fn visit_type_path(&mut self, node: &'ast syn::TypePath) {
            if let Some(seg) = node.path.segments.last() {
                self.0.push(seg.ident.to_string());
            }
            visit::visit_type_path(self, node);
        }
    }
    PathVisitor(out).visit_expr(expr);
}

/// Текст `if`-условия (пути + имена методов + маркер отрицания) — для сопоставления
/// с вариантом enum: `!id.is_native_gateway()` → `"not is_native_gateway"`.
fn cond_text(cond: &Expr) -> Option<String> {
    struct TextVisitor {
        parts: Vec<String>,
    }
    impl<'ast> Visit<'ast> for TextVisitor {
        fn visit_expr_path(&mut self, node: &'ast syn::ExprPath) {
            self.parts.push(path_to_string(&node.path));
            visit::visit_expr_path(self, node);
        }

        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            self.parts.push(node.method.to_string());
            visit::visit_expr_method_call(self, node);
        }
    }
    if let Expr::Lit(lit) = cond {
        if let syn::Lit::Bool(value) = &lit.lit {
            return Some(value.value.to_string());
        }
    }
    let mut visitor = TextVisitor { parts: Vec::new() };
    visitor.visit_expr(cond);
    if visitor.parts.is_empty() {
        return None;
    }
    let negated = matches!(cond, Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Not(_)));
    let mut text = String::new();
    if negated {
        text.push_str("not ");
    }
    text.push_str(&visitor.parts.join(" "));
    Some(text)
}

fn is_include_macro(path: &str) -> bool {
    matches!(
        path,
        "include" | "include_str" | "include_bytes" | "std::include" | "core::include"
    )
}

/// Команды из токенов `generate_handler![a, b::c, ...]` — последний сегмент каждого элемента.
fn macro_command_paths(tokens: TokenStream) -> Vec<String> {
    let mut out = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for token in tokens {
        match token {
            TokenTree::Ident(ident) => current.push(ident.to_string()),
            TokenTree::Punct(punct) if punct.as_char() == ',' => {
                if let Some(last) = current.pop() {
                    out.push(last);
                }
                current.clear();
            }
            TokenTree::Punct(_) => {}
            TokenTree::Literal(_) => current.clear(),
            TokenTree::Group(group) => {
                if let Some(last) = macro_command_paths(group.stream()).pop() {
                    out.push(last);
                }
            }
        }
    }
    if let Some(last) = current.pop() {
        out.push(last);
    }
    out
}

/// Идентификаторы внутри токенов макроса: потенциальные ссылки на локальные символы.
fn macro_ident_refs(tokens: TokenStream) -> Vec<String> {    fn walk(tokens: TokenStream, out: &mut Vec<String>) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => {
                    let name = ident.to_string();
                    if !matches!(
                        name.as_str(),
                        "format" | "println" | "print" | "eprintln" | "eprint" | "vec" | "write"
                            | "writeln" | "concat" | "matches" | "json" | "include" | "include_str"
                            | "include_bytes" | "env" | "option_env" | "stringify" | "true" | "false"
                    ) {
                        out.push(name);
                    }
                }
                TokenTree::Group(group) => walk(group.stream(), out),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(tokens, &mut out);
    out.sort();
    out.dedup();
    out
}

/// Квалифицированные пути в токенах макроса: `fs::ReadFile` → `["fs::ReadFile"]`.
fn macro_path_refs(tokens: TokenStream) -> Vec<String> {
    fn is_colon(token: &TokenTree) -> bool {
        matches!(token, TokenTree::Punct(p) if p.as_char() == ':')
    }
    fn walk(tokens: TokenStream, out: &mut Vec<String>) {
        let flat: Vec<TokenTree> = tokens.into_iter().collect();
        let mut i = 0;
        while i < flat.len() {
            if let TokenTree::Ident(ident) = &flat[i] {
                let mut path = ident.to_string();
                let mut j = i + 1;
                let mut segs = 1;
                while j + 2 < flat.len() && is_colon(&flat[j]) && is_colon(&flat[j + 1]) {
                    let TokenTree::Ident(next) = &flat[j + 2] else {
                        break;
                    };
                    path.push_str("::");
                    path.push_str(&next.to_string());
                    j += 3;
                    segs += 1;
                }
                if segs > 1 {
                    out.push(path);
                    i = j;
                    continue;
                }
            }
            if let TokenTree::Group(group) = &flat[i] {
                walk(group.stream(), out);
            }
            i += 1;
        }
    }
    let mut out = Vec::new();
    walk(tokens, &mut out);
    out.sort();
    out.dedup();
    out
}

fn flatten_pat(pat: &Pat, out: &mut Vec<PatAlt>) {
    match pat {
        Pat::Or(or_pat) => {
            for case in &or_pat.cases {
                flatten_pat(case, out);
            }
        }
        Pat::Path(path) => out.push(PatAlt {
            path: Some(path_to_string(&path.path)),
            bindings: Vec::new(),
            wildcard: false,
        }),
        Pat::TupleStruct(tuple) => out.push(PatAlt {
            path: Some(path_to_string(&tuple.path)),
            bindings: Vec::new(),
            wildcard: false,
        }),
        Pat::Struct(item) => out.push(PatAlt {
            path: Some(path_to_string(&item.path)),
            bindings: Vec::new(),
            wildcard: false,
        }),
        Pat::Tuple(tuple) => {
            for elem in &tuple.elems {
                flatten_pat(elem, out);
            }
        }
        Pat::Ident(ident) => out.push(PatAlt {
            path: Some(ident.ident.to_string()),
            bindings: vec![ident.ident.to_string()],
            wildcard: false,
        }),
        Pat::Wild(_) => out.push(PatAlt {
            path: None,
            bindings: Vec::new(),
            wildcard: true,
        }),
        Pat::Reference(reference) => flatten_pat(&reference.pat, out),
        Pat::Paren(paren) => flatten_pat(&paren.pat, out),
        Pat::Type(pat_type) => flatten_pat(&pat_type.pat, out),
        _ => out.push(PatAlt {
            path: None,
            bindings: Vec::new(),
            wildcard: false,
        }),
    }
}