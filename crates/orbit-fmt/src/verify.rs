//! The check that formatting changed only the layout: the input and the re-parsed output
//! must have the same AST once spans are left out, and the same comments.
//!
//! The comparison walks both trees side by side in a loop over a stack of nodes, so nesting has
//! no limit but memory. Names and strings are compared written out, since each parse interns
//! them in its own order. Every node type is taken apart without `..`, so a new field can't be
//! left out by accident. `use` lines are compared as sets within each run of them, since the
//! formatter sorts them.

use orbit_hir::{Span, StrId};
use orbit_orb_syntax::ast::*;

/// The offset in `src` of the first top-level statement whose meaning changed, if any.
pub(crate) fn first_difference(before: &Ast, after: &Ast) -> Option<u32> {
    let a = top_level(before);
    let b = top_level(after);
    let at = |i: usize| {
        before
            .body
            .stmts
            .get(i)
            .map_or(before.body.span.end, |s| s.span.start)
    };
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        let same = match (x, y) {
            (Entry::Use(x), Entry::Use(y)) => x == y,
            (Entry::Node(x), Entry::Node(y)) => same(before, *x, after, *y),
            _ => false,
        };
        if !same {
            return Some(at(i));
        }
    }
    (a.len() != b.len()).then(|| at(a.len().min(b.len())))
}

/// Whether both sides hold the same comments, as text, in any order.
pub(crate) fn same_comments(src: &[u8], before: &Ast, out: &[u8], after: &Ast) -> bool {
    let texts = |src: &[u8], ast: &Ast| {
        let mut v: Vec<Vec<u8>> = ast
            .comments
            .iter()
            .map(|c| {
                let s = &src[c.span.start as usize..c.span.end as usize];
                let end = s
                    .iter()
                    .rposition(|b| !b.is_ascii_whitespace())
                    .map_or(0, |i| i + 1);
                s[..end].to_vec()
            })
            .collect();
        v.sort();
        v
    };
    texts(src, before) == texts(out, after)
}

/// A top-level statement (or the tail).
enum Entry<'a> {
    Use(String),
    Node(Node<'a>),
}

/// The top-level statements and the tail, with each run of `use` lines sorted.
fn top_level(ast: &Ast) -> Vec<Entry<'_>> {
    let mut out: Vec<Entry> = Vec::new();
    let mut uses: Vec<String> = Vec::new();
    for stmt in &ast.body.stmts {
        if let Some(line) = use_line(ast, stmt) {
            uses.push(line);
            continue;
        }
        uses.sort();
        out.extend(uses.drain(..).map(Entry::Use));
        out.push(Entry::Node(Node::Stmt(stmt)));
    }
    uses.sort();
    out.extend(uses.into_iter().map(Entry::Use));
    out.extend(ast.body.tail.as_deref().map(|e| Entry::Node(Node::Expr(e))));
    out
}

/// A `use` line written out, its member names sorted.
fn use_line(ast: &Ast, stmt: &Stmt) -> Option<String> {
    let StmtKind::Item(item) = &stmt.kind else {
        return None;
    };
    let ItemKind::Use(u) = &item.kind else {
        return None;
    };
    let name = |n: &Name| ast.strings.display(n.sym).into_owned();
    let path: Vec<String> = u.path.iter().map(name).collect();
    let tail = match &u.tail {
        UseTail::Module { alias } => alias
            .as_ref()
            .map(|a| format!(" as {}", name(a)))
            .unwrap_or_default(),
        UseTail::Members(members) => {
            let mut names: Vec<String> = members
                .iter()
                .map(|(n, alias)| match alias {
                    Some(a) => format!("{} as {}", name(n), name(a)),
                    None => name(n),
                })
                .collect();
            names.sort();
            format!("::{{{}}}", names.join(", "))
        }
    };
    Some(format!(
        "{}use {}{tail} docs={}",
        if item.is_pub { "pub " } else { "" },
        path.join("::"),
        item.docs.len()
    ))
}

/// What a [`Walk`] goes to.
#[derive(Clone, Copy)]
enum Node<'a> {
    Expr(&'a Expr),
    Block(&'a Block),
    Stmt(&'a Stmt),
    Item(&'a Item),
    Type(&'a Type),
    Pat(&'a Pat),
}

fn same<'a>(before: &'a Ast, x: Node<'a>, after: &'a Ast, y: Node<'a>) -> bool {
    let mut a = Walk::new(before, x);
    let mut b = Walk::new(after, y);
    loop {
        let more = a.step();
        if more != b.step() || a.text != b.text {
            return false;
        }
        if !more {
            return true;
        }
    }
}

/// A walk over a tree that writes out one node at a time: its kind and what it holds, with a
/// letter for each node in it, which comes later.
struct Walk<'a> {
    ast: &'a Ast,
    todo: Vec<Node<'a>>,
    /// The node of the last step.
    text: String,
}

impl<'a> Walk<'a> {
    fn new(ast: &'a Ast, node: Node<'a>) -> Self {
        Walk {
            ast,
            todo: vec![node],
            text: String::new(),
        }
    }

    /// Writes the next node to `text`, or returns false when there is none left.
    fn step(&mut self) -> bool {
        self.text.clear();
        let Some(node) = self.todo.pop() else {
            return false;
        };
        match node {
            Node::Expr(Expr { kind, span: _ }) => self.expr_kind(kind),
            Node::Block(b) => self.block_parts(b),
            Node::Stmt(Stmt { kind, span: _ }) => self.stmt_kind(kind),
            Node::Item(i) => self.item_parts(i),
            Node::Type(Type { span: _, kind }) => match kind {
                Some(kind) => self.type_kind(kind),
                None => self.word("no tree"),
            },
            Node::Pat(Pat { kind, span: _ }) => self.pat_kind(kind),
        }
        true
    }

    fn word(&mut self, word: &str) {
        self.text.push_str(word);
        self.text.push(' ');
    }

    fn value(&mut self, value: impl std::fmt::Debug) {
        self.word(&format!("{value:?}"));
    }

    fn string(&mut self, s: StrId) {
        self.value(self.ast.strings.display(s));
    }

    fn name(&mut self, Name { sym, span: _ }: &Name) {
        self.string(*sym);
    }

    /// `each` on everything in `items`, between brackets.
    fn all<T: 'a>(&mut self, items: impl IntoIterator<Item = &'a T>, each: fn(&mut Self, &'a T)) {
        self.text.push('[');
        for item in items {
            each(self, item);
        }
        self.word("]");
    }

    fn expr(&mut self, e: &'a Expr) {
        self.text.push('e');
        self.todo.push(Node::Expr(e));
    }

    fn block(&mut self, b: &'a Block) {
        self.text.push('b');
        self.todo.push(Node::Block(b));
    }

    fn stmt(&mut self, s: &'a Stmt) {
        self.text.push('s');
        self.todo.push(Node::Stmt(s));
    }

    fn item(&mut self, i: &'a Item) {
        self.text.push('i');
        self.todo.push(Node::Item(i));
    }

    fn ty(&mut self, t: &'a Type) {
        self.text.push('t');
        self.todo.push(Node::Type(t));
    }

    fn pat(&mut self, p: &'a Pat) {
        self.text.push('p');
        self.todo.push(Node::Pat(p));
    }

    fn block_parts(&mut self, b: &'a Block) {
        let Block {
            stmts,
            tail,
            span: _,
        } = b;
        self.all(stmts, Self::stmt);
        self.all(tail.as_deref(), Self::expr);
    }

    fn stmt_kind(&mut self, kind: &'a StmtKind) {
        match kind {
            StmtKind::Let {
                scope,
                pat,
                ty,
                value,
            } => {
                self.word("let");
                self.value(scope);
                self.pat(pat);
                self.all(ty, Self::ty);
                self.all(value, Self::expr);
            }
            StmtKind::Expr(e) => {
                self.word("expr");
                self.expr(e);
            }
            StmtKind::Assign { targets, value } => {
                self.word("assign");
                self.all(targets, Self::expr);
                self.expr(value);
            }
            StmtKind::CompoundAssign {
                op,
                op_at: _,
                target,
                value,
            } => {
                self.word("compound");
                self.value(op);
                self.expr(target);
                self.expr(value);
            }
            StmtKind::Scope(s) => {
                self.word("scope");
                self.stmt(s);
            }
            StmtKind::Item(i) => {
                self.word("item");
                self.item(i);
            }
            StmtKind::Error => self.word("error"),
        }
    }

    fn item_parts(&mut self, item: &'a Item) {
        let Item {
            is_pub,
            kind,
            span: _,
            docs,
        } = item;
        self.value(is_pub);
        self.value(docs.len());
        match kind {
            ItemKind::Fn(FnDecl {
                name,
                generics,
                sig,
                body,
                span: _,
            }) => {
                self.word("fn");
                self.name(name);
                self.all(generics, Self::generic);
                self.sig(sig);
                self.all(body, Self::block);
            }
            ItemKind::Struct(StructDecl {
                name,
                generics,
                fields,
            }) => {
                self.word("struct");
                self.name(name);
                self.all(generics, Self::generic);
                self.all(fields, Self::field_decl);
            }
            ItemKind::Enum(EnumDecl {
                name,
                generics,
                variants,
            }) => {
                self.word("enum");
                self.name(name);
                self.all(generics, Self::generic);
                self.all(variants, |w, v| {
                    let Variant {
                        name,
                        fields,
                        span: _,
                    } = v;
                    w.name(name);
                    w.all(fields, |w, fields| w.all(fields, Self::field_decl));
                });
            }
            ItemKind::Impl(ImplDecl {
                generics,
                target,
                target_args,
                members,
            }) => {
                self.word("impl");
                self.all(generics, Self::generic);
                self.name(target);
                self.all(target_args, Self::ty);
                self.all(members, Self::item);
            }
            ItemKind::Use(UseDecl { path, tail }) => {
                self.word("use");
                self.all(path, Self::name);
                match tail {
                    UseTail::Module { alias } => self.all(alias, Self::name),
                    UseTail::Members(members) => {
                        self.word("members");
                        self.all(members, |w, (name, alias)| {
                            w.name(name);
                            w.all(alias, Self::name);
                        });
                    }
                }
            }
            ItemKind::Const { name, ty, value } => {
                self.word("const");
                self.name(name);
                self.all(ty, Self::ty);
                self.all(value, Self::expr);
            }
            ItemKind::TypeAlias { name, generics, ty } => {
                self.word("type");
                self.name(name);
                self.all(generics, Self::generic);
                self.ty(ty);
            }
            ItemKind::Global { name, value } => {
                self.word("global");
                self.name(name);
                self.expr(value);
            }
            ItemKind::Extern(names) => {
                self.word("extern");
                self.all(names, Self::name);
            }
            ItemKind::Error => self.word("error"),
        }
    }

    fn generic(&mut self, GenericParam { name }: &'a GenericParam) {
        self.name(name);
    }

    fn field_decl(&mut self, field: &'a FieldDecl) {
        let FieldDecl { is_pub, name, ty } = field;
        self.value(is_pub);
        self.name(name);
        self.all(ty, Self::ty);
    }

    fn sig(&mut self, sig: &'a FnSig) {
        let FnSig {
            self_param,
            self_ty,
            params,
            rest,
            rest_ty,
            ret,
        } = sig;
        self.value(self_param.is_some());
        self.all(self_ty, Self::ty);
        self.all(params, |w, p| {
            let Param {
                name,
                mutable,
                ty,
                span: _,
            } = p;
            w.all(name, Self::name);
            w.value(mutable);
            w.all(ty, Self::ty);
        });
        self.all(rest, Self::name);
        self.all(rest_ty, Self::ty);
        self.all(ret, Self::ty);
    }

    fn expr_kind(&mut self, kind: &'a ExprKind) {
        match kind {
            ExprKind::Nil => self.word("nil"),
            ExprKind::True => self.word("true"),
            ExprKind::False => self.word("false"),
            ExprKind::Int(i) => self.value(i),
            ExprKind::Float(x) => {
                self.word("float");
                self.value(x.to_bits());
            }
            ExprKind::Str(s) => {
                self.word("string");
                self.string(*s);
            }
            ExprKind::Template(pieces) => {
                self.word("template");
                self.all(pieces, |w, piece| match piece {
                    TemplatePiece::Text(text) => w.value(text),
                    TemplatePiece::Hole { expr, spec } => {
                        w.expr(expr);
                        w.all(spec, |w, FormatSpec { text, span: _ }| w.value(text));
                    }
                });
            }
            ExprKind::Name(s) => {
                self.word("name");
                self.string(*s);
            }
            ExprKind::SelfValue => self.word("self"),
            ExprKind::SelfType => self.word("Self"),
            ExprKind::Path { base, name } => {
                self.word("path");
                self.expr(base);
                self.name(name);
            }
            ExprKind::Field { obj, name } => {
                self.word("field");
                self.expr(obj);
                self.name(name);
            }
            ExprKind::Index { obj, key } => {
                self.word("index");
                self.expr(obj);
                self.expr(key);
            }
            ExprKind::Call {
                callee,
                args,
                args_at: _,
            } => {
                self.word("call");
                self.expr(callee);
                self.all(args, Self::expr);
            }
            ExprKind::MethodCall {
                obj,
                name,
                args,
                args_at: _,
            } => {
                self.word("method");
                self.expr(obj);
                self.name(name);
                self.all(args, Self::expr);
            }
            ExprKind::Closure(c) => {
                let Closure { sig, body, span: _ } = &**c;
                self.word("closure");
                self.sig(sig);
                self.expr(body);
            }
            ExprKind::Array(items) => {
                self.word("array");
                self.all(items, Self::expr);
            }
            ExprKind::Map(entries) => {
                self.word("map");
                self.all(entries, |w, entry| match entry {
                    MapEntry::Positional(v) => {
                        w.word("positional");
                        w.expr(v);
                    }
                    MapEntry::Named(name, Span { .. }, v) => {
                        w.word("named");
                        w.string(*name);
                        w.expr(v);
                    }
                    MapEntry::Keyed(k, v) => {
                        w.word("keyed");
                        w.expr(k);
                        w.expr(v);
                    }
                });
            }
            ExprKind::StructLit { path, fields } => {
                self.word("struct");
                self.expr(path);
                self.all(fields, |w, FieldInit { name, value }| {
                    w.name(name);
                    w.all(value, Self::expr);
                });
            }
            ExprKind::Binary {
                op,
                op_at: _,
                lhs,
                rhs,
            } => {
                self.word("binary");
                self.value(op);
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Unary { op, expr } => {
                self.word("unary");
                self.value(op);
                self.expr(expr);
            }
            ExprKind::Paren(e) => {
                self.word("paren");
                self.expr(e);
            }
            ExprKind::As { expr, ty, optional } => {
                self.word("as");
                self.expr(expr);
                self.ty(ty);
                self.value(optional);
            }
            ExprKind::Tuple(items) => {
                self.word("tuple");
                self.all(items, Self::expr);
            }
            ExprKind::Spread(e) => {
                self.word("spread");
                self.expr(e);
            }
            ExprKind::Try(e) => {
                self.word("try");
                self.expr(e);
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                self.word("range");
                self.expr(start);
                self.expr(end);
                self.value(inclusive);
            }
            ExprKind::If { cond, then, else_ } => {
                self.word("if");
                self.expr(cond);
                self.block(then);
                self.all(else_.as_deref(), Self::expr);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.word("match");
                self.expr(scrutinee);
                self.all(arms, |w, arm| {
                    let Arm {
                        pat,
                        guard,
                        body,
                        span: _,
                    } = arm;
                    w.pat(pat);
                    w.all(guard, Self::expr);
                    w.expr(body);
                });
            }
            ExprKind::Block(b) => {
                self.word("block");
                self.block(b);
            }
            ExprKind::Loop { label, body } => {
                self.word("loop");
                self.all(label, Self::name);
                self.block(body);
            }
            ExprKind::While { label, cond, body } => {
                self.word("while");
                self.all(label, Self::name);
                self.expr(cond);
                self.block(body);
            }
            ExprKind::For {
                label,
                pat,
                iter,
                body,
            } => {
                self.word("for");
                self.all(label, Self::name);
                self.pat(pat);
                self.expr(iter);
                self.block(body);
            }
            ExprKind::Break { label, value } => {
                self.word("break");
                self.all(label, Self::name);
                self.all(value.as_deref(), Self::expr);
            }
            ExprKind::Continue { label } => {
                self.word("continue");
                self.all(label, Self::name);
            }
            ExprKind::Return(value) => {
                self.word("return");
                self.all(value.as_deref(), Self::expr);
            }
            ExprKind::Error => self.word("error"),
        }
    }

    fn type_kind(&mut self, kind: &'a TypeKind) {
        match kind {
            TypeKind::Path { segments, args } => {
                self.word("path");
                self.all(segments, Self::name);
                self.all(args, Self::ty);
            }
            TypeKind::Nil => self.word("nil"),
            TypeKind::SelfType => self.word("Self"),
            TypeKind::Optional(t) => {
                self.word("optional");
                self.ty(t);
            }
            TypeKind::Union(types) => {
                self.word("union");
                self.all(types, Self::ty);
            }
            TypeKind::Array(t) => {
                self.word("array");
                self.ty(t);
            }
            TypeKind::Map { key, value } => {
                self.word("map");
                self.ty(key);
                self.ty(value);
            }
            TypeKind::Record(fields) => {
                self.word("record");
                self.all(fields, |w, RecordField { name, ty }| {
                    w.name(name);
                    w.ty(ty);
                });
            }
            TypeKind::Tuple(types) => {
                self.word("tuple");
                self.all(types, Self::ty);
            }
            TypeKind::Fn { params, rest, ret } => {
                self.word("fn");
                self.all(params, Self::ty);
                self.all(rest, Self::ty);
                self.all(ret, Self::ty);
            }
            TypeKind::Rest(t) => {
                self.word("rest");
                self.ty(t);
            }
            TypeKind::Error => self.word("error"),
        }
    }

    fn pat_kind(&mut self, kind: &'a PatKind) {
        match kind {
            PatKind::Wild => self.word("_"),
            PatKind::Bind { name, mutable } => {
                self.word("bind");
                self.name(name);
                self.value(mutable);
            }
            PatKind::Lit(e) => {
                self.word("literal");
                self.expr(e);
            }
            PatKind::Range {
                start,
                end,
                inclusive,
            } => {
                self.word("range");
                self.expr(start);
                self.expr(end);
                self.value(inclusive);
            }
            PatKind::Or(pats) => {
                self.word("or");
                self.all(pats, Self::pat);
            }
            PatKind::Tuple(pats) => {
                self.word("tuple");
                self.all(pats, Self::pat);
            }
            PatKind::Struct { path, fields, rest } => {
                self.word("struct");
                self.expr(path);
                self.all(fields, |w, FieldPat { name, pat }| {
                    w.name(name);
                    w.all(pat, Self::pat);
                });
                self.value(rest);
            }
            PatKind::Path(e) => {
                self.word("path");
                self.expr(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, parse};

    fn differ(a: &str, b: &str) -> bool {
        let parse = |src: &str| parse(src.as_bytes(), Options::default()).unwrap();
        first_difference(&parse(a), &parse(b)).is_some()
    }

    #[test]
    fn layout_is_no_difference() {
        for (a, b) in [
            ("let a = [1, 2];", "let a = [\n    1,\n    2,\n];"),
            ("use b; use a; f();", "use a;\nuse b;\nf();"),
            ("use a::{c, b};", "use a::{b, c};"),
        ] {
            assert!(!differ(a, b), "{a} / {b}");
        }
    }

    #[test]
    fn every_other_change_is_a_difference() {
        for (a, b) in [
            ("let a = 1;", "let a = 2;"),
            ("let a = 0.0;", "let a = -0.0;"),
            ("let a = b;", "let a = c;"),
            ("let a = b;", "let a = \"b\";"),
            ("let a = b;", "let mut a = b;"),
            ("let a = b.c;", "let a = b::c;"),
            ("let a = b.c();", "let a = b::c();"),
            ("let a = (b);", "let a = b;"),
            ("let a = [1, [2]];", "let a = [[1], 2];"),
            ("let a = b - c - d;", "let a = b - (c - d);"),
            ("let a: int = 1;", "let a: int? = 1;"),
            ("let a: [int?] = b;", "let a: [int]? = b;"),
            ("let a = b as int;", "let a = b as? int;"),
            ("fn f() { a() }", "fn f() { a(); }"),
            ("fn f() {}", "pub fn f() {}"),
            ("fn f(a) {}", "fn f(...a) {}"),
            ("if a {} else {}", "if a {}"),
            ("match a { b => {} }", "match a { mut b => {} }"),
            ("f(); g();", "g(); f();"),
            ("f(); g();", "f();"),
            ("use a; f(); use b;", "use a; use b; f();"),
            ("let a = f\"{b}\";", "let a = f\"{b:x}\";"),
        ] {
            assert!(differ(a, b), "{a} / {b}");
        }
    }
}
