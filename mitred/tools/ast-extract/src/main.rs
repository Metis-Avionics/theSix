//! ast-extract — Rust AST extraction for the mitred PoC (GENERIC core).
//! Walks a repo, parses each .rs file with syn, emits JSON:
//!   modules: {id, file, uses: [{path, symbols}], mods: [child modules]}
//!   functions: {id, module, name, line, is_pub, is_async, is_unsafe,
//!               calls: [callee paths], markers: [authz|db|ffi|unsafe|...]}
//! A hyperedge (function -> callers/inputs/authz/db) is built downstream.
//! Files that fail to parse are reported in `parse_errors`, never fatal.
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use syn::spanned::Spanned;
use syn::visit::Visit;

#[derive(Serialize)]
struct Output {
    repo: String,
    modules: Vec<Module>,
    functions: Vec<Function>,
    parse_errors: Vec<String>,
}

#[derive(Serialize)]
struct Module {
    id: String,
    file: String,
    uses: Vec<Use>,
    mods: Vec<String>,
}

#[derive(Serialize)]
struct Use {
    path: String,
    symbols: Vec<String>,
    is_pub: bool,
}

#[derive(Serialize)]
struct Function {
    id: String,
    module: String,
    name: String,
    line: usize,
    is_pub: bool,
    is_async: bool,
    is_unsafe: bool,
    is_test: bool,
    calls: Vec<String>,
    markers: Vec<String>,
}

struct FnVisitor<'a> {
    fns: &'a mut Vec<Function>,
    module: String,
    current: Option<usize>,
}

fn path_str(p: &syn::Path) -> String {
    p.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

impl<'a> Visit<'a> for FnVisitor<'a> {
    fn visit_item_fn(&mut self, node: &'a syn::ItemFn) {
        let name = node.sig.ident.to_string();
        let is_test = node.attrs.iter().any(|a| {
            a.path()
                .segments
                .last()
                .map(|s| s.ident == "test")
                .unwrap_or(false)
        });
        let id = format!("{}::{}", self.module, name);
        self.fns.push(Function {
            id: id.clone(),
            module: self.module.clone(),
            name,
            line: node.sig.ident.span().start().line,
            is_pub: matches!(node.vis, syn::Visibility::Public(_)),
            is_async: node.sig.asyncness.is_some(),
            is_unsafe: node.sig.unsafety.is_some(),
            is_test,
            calls: vec![],
            markers: vec![],
        });
        let idx = self.fns.len() - 1;
        let prev = self.current.replace(idx);
        syn::visit::visit_block(self, &node.block);
        self.current = prev;
    }

    fn visit_impl_item_fn(&mut self, node: &'a syn::ImplItemFn) {
        let name = node.sig.ident.to_string();
        let id = format!("{}::{}", self.module, name);
        self.fns.push(Function {
            id,
            module: self.module.clone(),
            name,
            line: node.sig.ident.span().start().line,
            is_pub: matches!(node.vis, syn::Visibility::Public(_)),
            is_async: node.sig.asyncness.is_some(),
            is_unsafe: node.sig.unsafety.is_some(),
            is_test: false,
            calls: vec![],
            markers: vec![],
        });
        let idx = self.fns.len() - 1;
        let prev = self.current.replace(idx);
        syn::visit::visit_block(self, &node.block);
        self.current = prev;
    }

    fn visit_expr_call(&mut self, node: &'a syn::ExprCall) {
        if let Some(idx) = self.current {
            let callee = match &*node.func {
                syn::Expr::Path(p) => path_str(&p.path),
                syn::Expr::MethodCall(m) => format!(".{}", m.method),
                _ => String::new(),
            };
            if !callee.is_empty() {
                let f = &mut self.fns[idx];
                if !f.calls.contains(&callee) {
                    f.calls.push(callee.clone());
                }
                let low = callee.to_lowercase();
                let mut mark = |m: &str| {
                    if !f.markers.contains(&m.to_string()) {
                        f.markers.push(m.to_string());
                    }
                };
                if low.contains("authoriz") || low.contains("validate") || low.contains("subject") || low.contains("verify") {
                    mark("authz");
                }
                if low.contains("query") || low.contains("cypher") || low.contains("sparql")
                    || low.contains("sqlx") || low.contains("execute") || low.contains("fetch")
                {
                    mark("db");
                }
                if low.contains("extern") || low.contains("unsafe") || low.contains("from_raw")
                    || low.contains("as_ptr") || low.contains("as_mut_ptr")
                {
                    mark("ffi");
                }
            }
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'a syn::ExprMethodCall) {
        if let Some(idx) = self.current {
            let callee = format!(".{}", node.method);
            let f = &mut self.fns[idx];
            if !f.calls.contains(&callee) {
                f.calls.push(callee.clone());
            }
            let low = callee.to_lowercase();
            let mut mark = |m: &str| {
                if !f.markers.contains(&m.to_string()) {
                    f.markers.push(m.to_string());
                }
            };
            if low.contains("authoriz") || low.contains("validate") || low.contains("verify") {
                mark("authz");
            }
            if low.contains("query") || low.contains("cypher") || low.contains("sparql")
                || low.contains("execute") || low.contains("fetch") || low.contains("get")
                || low.contains("insert") || low.contains("remove")
            {
                mark("db");
            }
        }
        syn::visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_unsafe(&mut self, node: &'a syn::ExprUnsafe) {
        if let Some(idx) = self.current {
            let f = &mut self.fns[idx];
            if !f.markers.contains(&"unsafe-block".to_string()) {
                f.markers.push("unsafe-block".to_string());
            }
        }
        syn::visit::visit_expr_unsafe(self, node);
    }
}

fn use_symbols(tree: &syn::UseTree) -> Vec<String> {
    match tree {
        syn::UseTree::Name(n) => vec![n.ident.to_string()],
        syn::UseTree::Rename(r) => vec![r.rename.to_string()],
        syn::UseTree::Glob(_) => vec!["*".to_string()],
        syn::UseTree::Group(g) => g.items.iter().flat_map(use_symbols).collect(),
        syn::UseTree::Path(p) => use_symbols(&p.tree),
    }
}

fn use_prefix(tree: &syn::UseTree) -> String {
    match tree {
        syn::UseTree::Path(p) => format!("{}::{}", p.ident, use_prefix(&p.tree)),
        syn::UseTree::Name(n) => n.ident.to_string(),
        syn::UseTree::Rename(r) => r.ident.to_string(),
        syn::UseTree::Glob(_) => "*".to_string(),
        syn::UseTree::Group(_) => String::new(),
    }
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if name == "target" || name == "node_modules" || name == ".git" {
                    continue;
                }
                collect_files(&p, out);
            } else if p.extension().map(|x| x == "rs").unwrap_or(false) {
                out.push(p);
            }
        }
    }
}

fn module_id(repo_root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(repo_root).unwrap_or(file);
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    if parts.last().map(|s| s.as_str()) == Some("mod") {
        parts.pop();
    }
    if let Some(last) = parts.last_mut() {
        let v = last.trim_end_matches(".rs").to_string();
        *last = if v == "lib" || v == "main" { "crate".to_string() } else { v };
    }
    parts.join("::")
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let repo_root = PathBuf::from(&args[1]);
    let repo_name = args[2].clone();
    let mut files = vec![];
    collect_files(&repo_root, &mut files);
    files.sort();
    let mut modules = vec![];
    let mut functions = vec![];
    let mut parse_errors = vec![];
    for file in files {
        let src = match std::fs::read_to_string(&file) {
            Ok(s) => s,
            Err(e) => {
                parse_errors.push(format!("{}: read error {}", file.display(), e));
                continue;
            }
        };
        let parsed = match syn::parse_file(&src) {
            Ok(p) => p,
            Err(e) => {
                parse_errors.push(format!("{}: parse error {}", file.display(), e));
                continue;
            }
        };
        let mid = module_id(&repo_root, &file);
        let mut uses = vec![];
        let mut mods = vec![];
        for item in &parsed.items {
            match item {
                syn::Item::Use(u) => {
                    let prefix = use_prefix(&u.tree);
                    let symbols = use_symbols(&u.tree);
                    uses.push(Use {
                        path: prefix,
                        symbols,
                        is_pub: matches!(u.vis, syn::Visibility::Public(_)),
                    });
                }
                syn::Item::Mod(m) => {
                    mods.push(m.ident.to_string());
                }
                _ => {}
            }
        }
        modules.push(Module {
            id: mid.clone(),
            file: file.strip_prefix(&repo_root).unwrap_or(&file).to_string_lossy().to_string(),
            uses,
            mods,
        });
        let mut v = FnVisitor { fns: &mut functions, module: mid, current: None };
        v.visit_file(&parsed);
    }
    // post-pass: mark functions whose body calls an authz/db marker via transitive call names
    let out = Output { repo: repo_name, modules, functions, parse_errors };
    println!("{}", serde_json::to_string(&out).unwrap());
}
