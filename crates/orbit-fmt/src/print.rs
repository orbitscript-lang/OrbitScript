//! The printer: a module's AST and its comments back to text, in the canonical layout
//! (docs/design/formatter.md).
//!
//! Every node first tries its one-line form ([`Printer::flat`]); when that is too wide, or
//! can't be one line (a block body, a comment inside), it breaks in the way its kind does:
//! lists one entry per line, operator chains before each operator, method chains before each
//! `.`. Comments are placed between the entries of a sequence (statements, list entries,
//! arms, fields); one anywhere else can't be placed yet, and the file is left alone.
//!
//! Printing is a loop over a stack of [`Todo`]s, so nesting has no limit but memory. A method
//! that prints a construct writes its text in order, and what it says of the parts (a nested
//! expression, a block) and after them waits on the stack until the method returns
//! ([`Printer::run`]). So a method can't see what its parts printed: one that has to know, or
//! that places comments after a part, is a [`Todo`] of its own. One-line forms are the
//! exception: they recurse, no deeper than a line is wide.

use std::borrow::Cow;

use orbit_hir::Span;
use orbit_orb_syntax::ast::*;
use orbit_orb_syntax::lexer::Lexer;
use orbit_orb_syntax::token::{Keyword, Punct, TokenKind};

/// Columns per line.
pub(crate) const WIDTH: usize = 100;
const INDENT: usize = 4;
/// The widest `if c { a } else { b }` kept on one line (rustfmt's
/// `single_line_if_else_max_width`).
const SHORT_IF: usize = 50;

pub(crate) struct Printer<'a> {
    src: &'a [u8],
    comments: &'a [Comment],
    used: Vec<bool>,
    /// The first construct the printer couldn't print, as an offset and a reason.
    pub(crate) failure: Option<(u32, &'static str)>,
    out: String,
    /// What is left to print, the next last.
    todo: Vec<Todo<'a>>,
    /// How many of `todo` the method that is running found there: the rest are its own, still
    /// in the order it said them.
    waiting: usize,
    /// The calls whose last argument is being printed from the call's line, while that line
    /// isn't complete.
    trials: Vec<Trial<'a>>,
}

/// Something left to print. `ind` is the indentation of the line it starts on, and `reserve`
/// the columns to leave free at its end, for what follows on its last line (`;`, `,`, `)`).
enum Todo<'a> {
    Text(Cow<'a, str>),
    Spaces(usize),
    Stmt {
        s: &'a Stmt,
        ind: usize,
    },
    Expr {
        e: &'a Expr,
        ind: usize,
        reserve: usize,
    },
    Block {
        b: &'a Block,
        ind: usize,
    },
    Link {
        link: Link<'a>,
        ind: usize,
        reserve: usize,
    },
    /// An operator and its right side, in a chain that is broken before each operator.
    Operand {
        op: BinOp,
        e: &'a Expr,
        ind: usize,
        reserve: usize,
        /// Whether it comes after the chain's first operand.
        second: bool,
    },
    List(List<'a>),
    /// The rest of a sequence.
    Seq(Box<Seq<'a>>),
    /// The `)` after a last argument printed from the call's line.
    TrialEnd,
}

/// `open entries close`, one entry per line.
struct List<'a> {
    open: &'static str,
    close: &'static str,
    els: Vec<El<'a>>,
    ind: usize,
    span: Span,
}

/// Entries printed one per line at indentation `ind`.
struct Seq<'a> {
    entries: std::vec::IntoIter<Placed<'a>>,
    ind: usize,
    /// Where the last entry ends.
    after: u32,
    /// Where the sequence ends.
    end: u32,
    /// The end of what was printed last.
    last: Option<u32>,
}

/// A call's arguments printed with the last one starting on the call's line. That stands when
/// the last one breaks and the line up to there fits; otherwise the arguments go one per line.
struct Trial<'a> {
    /// Where the arguments start in the output.
    out: usize,
    /// How much of `todo` comes after the arguments.
    todo: usize,
    instead: List<'a>,
}

/// A link of a suffix chain, as [`Printer::expr`] prints it.
#[derive(Clone, Copy)]
enum Link<'a> {
    /// Right after what it applies to.
    Inline(&'a Expr),
    /// In a method chain, on a line of its own.
    Chained(&'a Expr),
}

/// One entry of a sequence printed one per line.
#[derive(Clone, Copy)]
enum El<'a> {
    Stmt(&'a Stmt),
    /// A block's final expression.
    Tail(&'a Expr),
    /// A list entry: an argument, an array or tuple element.
    Expr(&'a Expr),
    Entry(&'a MapEntry),
    Field(&'a FieldInit),
    FieldDecl(&'a FieldDecl),
    Variant(&'a Variant),
    Member(&'a Item),
    Arm(&'a Arm),
    Param(&'a Param),
    UseName(&'a (Name, Option<Name>)),
}

/// An entry with the comments that go with it, found in source order before any sorting.
struct Placed<'a> {
    el: El<'a>,
    span: Span,
    /// Where the gap before the entry starts: the end of the entry before it.
    lead_from: u32,
    /// Where the gap after the entry ends: the start of the entry after it.
    trail_to: u32,
    /// The comments on their own lines before the entry, each with whether a blank line
    /// comes before it.
    lead: Vec<(usize, bool)>,
    /// Whether a blank line comes just before the entry (after its comments).
    blank: bool,
    /// The comment after the entry on its last line.
    trail: Option<usize>,
}

fn width(s: &str) -> usize {
    s.chars().count()
}

/// The width of the last line of `s`. Columns only ever decide whether something fits in
/// [`WIDTH`], so any past it is `WIDTH + 1`, and only that much of `s` is read (a long chain can
/// make a very long line).
fn end_col(s: &str) -> usize {
    s.chars()
        .rev()
        .take(WIDTH + 1)
        .take_while(|&c| c != '\n')
        .count()
}

impl<'a> Printer<'a> {
    pub(crate) fn new(src: &'a [u8], comments: &'a [Comment]) -> Printer<'a> {
        Printer {
            src,
            comments,
            used: vec![false; comments.len()],
            failure: None,
            out: String::new(),
            todo: Vec::new(),
            waiting: 0,
            trials: Vec::new(),
        }
    }

    fn fail(&mut self, at: u32, why: &'static str) {
        self.failure.get_or_insert((at, why));
    }

    // ---- the walk -------------------------------------------------------------------------

    /// Prints everything left to print, and returns the text.
    fn run(&mut self) -> String {
        self.todo.reverse();
        while let Some(next) = self.todo.pop() {
            self.waiting = self.todo.len();
            let from = self.out.len();
            self.print(next);
            self.todo[self.waiting..].reverse();
            self.settle_trial(from);
            if self.out.len() > u32::MAX as usize {
                self.fail(0, "a module this large (over 4 GiB when formatted)");
                self.todo.clear();
            }
        }
        self.waiting = 0;
        std::mem::take(&mut self.out)
    }

    fn print(&mut self, next: Todo<'a>) {
        match next {
            Todo::Text(s) => self.out.push_str(&s),
            Todo::Spaces(n) => self.out.extend(std::iter::repeat(' ').take(n)),
            Todo::Stmt { s, ind } => self.stmt(s, ind),
            Todo::Expr { e, ind, reserve } => self.start_expr(e, ind, reserve),
            Todo::Block { b, ind } => self.start_block(b, ind),
            Todo::Link { link, ind, reserve } => self.link(link, ind, reserve),
            Todo::Operand {
                op,
                e,
                ind,
                reserve,
                second,
            } => self.operand(op, e, ind, reserve, second),
            Todo::List(list) => self.start_list(list),
            Todo::Seq(seq) => self.next_entry(seq),
            Todo::TrialEnd => match self.trials.pop() {
                // The last argument is on one line after all.
                Some(trial) => self.abandon(trial),
                None => self.say(")"),
            },
        }
    }

    /// Prints `next` after what the running method has said so far.
    fn then(&mut self, next: Todo<'a>) {
        self.todo.push(next);
    }

    fn say(&mut self, text: impl Into<Cow<'a, str>>) {
        let text = text.into();
        if self.todo.len() == self.waiting {
            self.out.push_str(&text);
        } else {
            self.then(Todo::Text(text));
        }
    }

    fn expr(&mut self, e: &'a Expr, ind: usize, reserve: usize) {
        self.then(Todo::Expr { e, ind, reserve });
    }

    fn block(&mut self, b: &'a Block, ind: usize) {
        self.then(Todo::Block { b, ind });
    }

    /// The column the output is at, or `WIDTH + 1` when it is past `WIDTH`. For a method that
    /// has only said text so far.
    fn col(&self) -> usize {
        debug_assert_eq!(
            self.todo.len(),
            self.waiting,
            "parts are still to be printed"
        );
        end_col(&self.out)
    }

    /// Once the line the trials are on is complete, which it is when there is a line break in
    /// the output after `from`: when the line fits, all of them stand, and when it doesn't, the
    /// innermost is abandoned, which makes the line shorter for the others.
    fn settle_trial(&mut self, from: usize) {
        if self.trials.is_empty() {
            return;
        }
        let Some(line) = self.out.get(from..).and_then(|new| new.find('\n')) else {
            return;
        };
        if end_col(&self.out[..from + line]) <= WIDTH {
            self.trials.clear();
        } else if let Some(trial) = self.trials.pop() {
            self.abandon(trial);
        }
    }

    fn abandon(&mut self, trial: Trial<'a>) {
        self.out.truncate(trial.out);
        self.todo.truncate(trial.todo);
        self.todo.push(Todo::List(trial.instead));
    }

    /// The first comment the printer never placed.
    pub(crate) fn unplaced(&self) -> Option<u32> {
        let i = self.used.iter().position(|u| !u)?;
        Some(self.comments[i].span.start)
    }

    fn text(&self, span: Span) -> &'a str {
        let bytes = &self.src[span.start as usize..span.end as usize];
        std::str::from_utf8(bytes).unwrap_or("")
    }

    fn name(&self, n: Name) -> &'a str {
        self.text(n.span)
    }

    /// Whether a comment lies inside `span`.
    fn has_comment(&self, span: Span) -> bool {
        self.comments
            .iter()
            .any(|c| c.span.start >= span.start && c.span.end <= span.end)
    }

    /// Whether the source between `from` and `to` holds an empty line.
    fn blank_between(&self, from: u32, to: u32) -> bool {
        if from >= to {
            return false;
        }
        let gap = &self.src[from as usize..to as usize];
        let mut newlines = 0;
        for &b in gap {
            match b {
                b'\n' => {
                    newlines += 1;
                    if newlines >= 2 {
                        return true;
                    }
                }
                b' ' | b'\t' | b'\r' => {}
                _ => newlines = 0,
            }
        }
        false
    }

    fn comment_text(&self, c: &Comment) -> &'a str {
        self.text(c.span).trim_end()
    }

    // ---- sequences ------------------------------------------------------------------------

    /// The module's top level, from `start` to `end`.
    pub(crate) fn module(
        &mut self,
        body: &'a Block,
        start: u32,
        end: u32,
        sort_uses: bool,
    ) -> String {
        let els = block_els(body);
        let mut placed = self.place(&els, start, end);
        if sort_uses {
            self.sort_use_runs(&mut placed);
        }
        self.seq(placed, 0, start, end);
        self.run()
    }

    /// The module's top-level entries that overlap `from..to`, and the source region they
    /// (and their comments) cover.
    pub(crate) fn module_part(
        &mut self,
        body: &'a Block,
        len: u32,
        from: u32,
        to: u32,
    ) -> Option<(Span, String)> {
        let els = block_els(body);
        let mut placed = self.place(&els, 0, len);
        let first = placed
            .iter()
            .position(|p| p.span.end >= from && p.trail_to > from)?;
        let mut last = first;
        while last + 1 < placed.len() && placed[last + 1].lead_from < to {
            last += 1;
        }
        // From the start of the first entry's first comment's line, to the end of the last
        // entry's line.
        let mut start = placed[first].span.start;
        if let Some(&(c, _)) = placed[first].lead.first() {
            start = self.comments[c].span.start;
        }
        placed[first].blank &= !placed[first].lead.is_empty();
        if let Some(c) = placed[first].lead.first_mut() {
            c.1 = false;
        }
        while start > 0 && !matches!(self.src[start as usize - 1], b'\n') {
            start -= 1;
        }
        let mut end = placed[last].span.end;
        while (end as usize) < self.src.len() && self.src[end as usize] != b'\n' {
            end += 1;
        }
        // Everything outside the region counts as placed.
        for (i, c) in self.comments.iter().enumerate() {
            if c.span.start < start || c.span.start >= end {
                self.used[i] = true;
            }
        }
        placed.truncate(last + 1);
        self.seq(placed.split_off(first), 0, start, end);
        let mut text = self.run();
        if text.ends_with('\n') {
            text.pop();
        }
        Some((Span::new(start, end), text))
    }

    /// Gives each entry the comments in the gaps around it, in source order: a comment on
    /// the entry's last line trails it, and the rest of the gap before it leads it.
    fn place(&self, els: &[El<'a>], start: u32, end: u32) -> Vec<Placed<'a>> {
        let spans: Vec<Span> = els.iter().map(|e| self.el_span(*e)).collect();
        let mut out: Vec<Placed<'a>> = Vec::with_capacity(els.len());
        let mut last: Option<u32> = None;
        let mut prev_trail = None;
        for i in 0..els.len() {
            let lead_from = if i == 0 { start } else { spans[i - 1].end };
            let trail_to = spans.get(i + 1).map_or(end, |s| s.start);
            let mut lead = Vec::new();
            for (c, comment) in self.comments.iter().enumerate() {
                let at = comment.span.start;
                if !self.used[c]
                    && Some(c) != prev_trail
                    && at >= lead_from.max(start)
                    && at < spans[i].start
                {
                    lead.push((c, last.is_some_and(|l| self.blank_between(l, at))));
                    last = Some(comment.span.end);
                }
            }
            let blank = last.is_some_and(|l| self.blank_between(l, spans[i].start));
            let trail = self.trailing(spans[i].end, trail_to.min(end));
            last = Some(trail.map_or(spans[i].end, |c| self.comments[c].span.end));
            prev_trail = trail;
            out.push(Placed {
                el: els[i],
                span: spans[i],
                lead_from,
                trail_to,
                lead,
                blank,
                trail,
            });
        }
        out
    }

    /// `open`, with a comment that follows it on its line (`{ // why`). `at` is where `open`
    /// starts in the source.
    fn opener(&mut self, open: &'static str, at: u32) {
        self.say(open);
        let from = at as usize + open.len();
        let found = (0..self.comments.len())
            .find(|&i| !self.used[i] && self.comments[i].span.start as usize >= from);
        if let Some(i) = found {
            let gap = &self.src[from.min(self.src.len())..self.comments[i].span.start as usize];
            if gap.iter().all(|b| matches!(b, b' ' | b'\t')) {
                self.say(" ");
                self.say(self.comment_text(&self.comments[i]));
                self.used[i] = true;
            }
        }
        self.say("\n");
    }

    /// Prints `entries` one per line at indentation `ind`, with the comments of
    /// `start..end` between them: each line ends in `\n`.
    fn seq(&mut self, entries: Vec<Placed<'a>>, ind: usize, start: u32, end: u32) {
        self.then(Todo::Seq(Box::new(Seq {
            after: entries.last().map_or(start, |p| p.span.end),
            entries: entries.into_iter(),
            ind,
            end,
            last: None,
        })));
    }

    fn next_entry(&mut self, mut seq: Box<Seq<'a>>) {
        let ind = seq.ind;
        let Some(p) = seq.entries.next() else {
            return self.last_comments(&seq);
        };
        for &(i, blank) in &p.lead {
            if self.used[i] {
                continue;
            }
            if blank {
                self.say("\n");
            }
            self.comment_line(i, ind);
        }
        if p.blank {
            self.say("\n");
        }
        if let Some(i) = p.trail {
            self.used[i] = true;
        }
        self.spaces(ind);
        let separator = self.separator(p.el, seq.entries.len() == 0);
        self.el(p.el, ind, separator.len());
        self.say(separator);
        seq.last = Some(p.span.end);
        if let Some(i) = p.trail {
            self.say(" ");
            self.say(self.comment_text(&self.comments[i]));
            seq.last = Some(self.comments[i].span.end);
        }
        self.say("\n");
        self.then(Todo::Seq(seq));
    }

    /// The comments after the last entry of `seq`; one inside an entry that its printing
    /// didn't place stays unplaced, and the module is refused.
    fn last_comments(&mut self, seq: &Seq<'a>) {
        let mut last = seq.last;
        for i in 0..self.comments.len() {
            let c = self.comments[i];
            if !self.used[i] && c.span.start >= seq.after && c.span.end <= seq.end {
                if last.is_some_and(|l| self.blank_between(l, c.span.start)) {
                    self.say("\n");
                }
                self.comment_line(i, seq.ind);
                last = Some(c.span.end);
            }
        }
    }

    fn comment_line(&mut self, i: usize, ind: usize) {
        self.spaces(ind);
        self.say(self.comment_text(&self.comments[i]));
        self.say("\n");
        self.used[i] = true;
    }

    fn spaces(&mut self, n: usize) {
        if self.todo.len() == self.waiting {
            self.out.extend(std::iter::repeat(' ').take(n));
        } else {
            self.then(Todo::Spaces(n));
        }
    }

    /// The comment after `from` on the same line, before `to`.
    fn trailing(&self, from: u32, to: u32) -> Option<usize> {
        let i = (0..self.comments.len()).find(|&i| {
            let c = self.comments[i].span;
            !self.used[i] && c.start >= from && c.start < to
        })?;
        let gap = &self.src[from as usize..self.comments[i].span.start as usize];
        (!gap.contains(&b'\n')).then_some(i)
    }

    fn separator(&self, el: El<'a>, last: bool) -> &'static str {
        match el {
            // Without its `;`, a block's last `loop { .. }` would be its value.
            El::Stmt(Stmt {
                kind: StmtKind::Expr(e),
                ..
            }) if last && e.kind.is_block_like() => ";",
            El::Stmt(_) | El::Tail(_) | El::Member(_) => "",
            El::Arm(a) if matches!(a.body.kind, ExprKind::Block(_)) => "",
            _ => ",",
        }
    }

    fn el_span(&self, el: El<'a>) -> Span {
        match el {
            El::Stmt(s) => match &s.kind {
                // A statement's span leaves out its `;`.
                StmtKind::Item(item) => item.span,
                _ => s.span,
            },
            El::Tail(e) | El::Expr(e) => e.span,
            El::Entry(entry) => match entry {
                MapEntry::Positional(e) => e.span,
                MapEntry::Named(_, key, v) => Span::new(key.start, v.span.end),
                MapEntry::Keyed(k, v) => Span::new(self.back_to(k.span.start, b'['), v.span.end),
            },
            El::Field(f) => Span::new(
                f.name.span.start,
                f.value.as_ref().map_or(f.name.span.end, |v| v.span.end),
            ),
            El::FieldDecl(f) => Span::new(
                f.name.span.start,
                f.ty.as_ref().map_or(f.name.span.end, |t| t.span.end),
            ),
            El::Variant(v) => v.span,
            El::Member(m) => m.span,
            El::Arm(a) => Span::new(a.pat.span.start, a.body.span.end),
            El::Param(p) => p.span,
            El::UseName((n, alias)) => {
                Span::new(n.span.start, alias.map_or(n.span.end, |a| a.span.end))
            }
        }
    }

    /// The offset of the `byte` before `at`, past whitespace.
    fn back_to(&self, mut at: u32, byte: u8) -> u32 {
        while at > 0 {
            at -= 1;
            if self.src[at as usize] == byte {
                return at;
            }
        }
        at
    }

    /// The entry, leaving `reserve` columns for its separator.
    fn el(&mut self, el: El<'a>, ind: usize, reserve: usize) {
        match el {
            El::Stmt(s) => self.stmt(s, ind),
            El::Tail(e) | El::Expr(e) => self.expr(e, ind, reserve),
            El::Entry(entry) => self.entry(entry, ind, reserve),
            El::Field(f) => self.field_init(f, ind, reserve),
            El::FieldDecl(f) => self.say(self.field_decl(f)),
            El::Variant(v) => self.variant(v, ind),
            El::Member(m) => self.item(m, ind),
            El::Arm(a) => self.arm(a, ind),
            El::Param(p) => self.say(self.param(p)),
            El::UseName(n) => self.say(self.use_name(n)),
        }
    }

    /// Sorts each run of `use` lines with no blank line between them.
    fn sort_use_runs(&self, placed: &mut [Placed<'a>]) {
        let mut i = 0;
        while i < placed.len() {
            if self.use_key(placed[i].el).is_none() {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < placed.len()
                && self.use_key(placed[j].el).is_some()
                && !self.blank_between(placed[j - 1].span.end, placed[j].span.start)
            {
                j += 1;
            }
            // The comments above the run stay above it.
            let header = std::mem::take(&mut placed[i].lead);
            let head_blank = std::mem::replace(&mut placed[i].blank, false);
            placed[i..j].sort_by_key(|p| self.use_key(p.el));
            let first = &mut placed[i];
            match first.lead.first_mut() {
                Some(c) => c.1 = head_blank,
                None => first.blank = head_blank,
            }
            let own = std::mem::replace(&mut first.lead, header);
            first.lead.extend(own);
            i = j;
        }
    }

    fn use_key(&self, el: El<'a>) -> Option<String> {
        let El::Stmt(s) = el else { return None };
        let StmtKind::Item(item) = &s.kind else {
            return None;
        };
        let ItemKind::Use(u) = &item.kind else {
            return None;
        };
        Some(use_path_key(self.src, u))
    }

    // ---- items ------------------------------------------------------------------------------

    fn item(&mut self, item: &'a Item, ind: usize) {
        if item.is_pub {
            self.say("pub ");
        }
        match &item.kind {
            ItemKind::Fn(f) => {
                self.say("fn ");
                self.say(self.name(f.name));
                self.say(self.generics(&f.generics));
                let body_at = f.body.as_ref().map(|b| b.span.start);
                self.signature(&f.sig, ind, item.span, body_at);
                match &f.body {
                    Some(body) => {
                        self.say(" ");
                        self.block(body, ind);
                    }
                    None => self.say(";"),
                }
            }
            ItemKind::Struct(s) => {
                self.say("struct ");
                self.say(self.name(s.name));
                self.say(self.generics(&s.generics));
                let els: Vec<El> = s.fields.iter().map(El::FieldDecl).collect();
                self.say(" ");
                self.braced(&els, ind, item.span);
            }
            ItemKind::Enum(e) => {
                self.say("enum ");
                self.say(self.name(e.name));
                self.say(self.generics(&e.generics));
                let els: Vec<El> = e.variants.iter().map(El::Variant).collect();
                self.say(" ");
                self.braced(&els, ind, item.span);
            }
            ItemKind::Impl(i) => {
                self.say("impl");
                self.say(self.generics(&i.generics));
                self.say(" ");
                self.say(self.name(i.target));
                if !i.target_args.is_empty() {
                    let args: Vec<String> = i.target_args.iter().map(|t| self.ty(t)).collect();
                    self.say("<");
                    self.say(args.join(", "));
                    self.say(">");
                }
                let els: Vec<El> = i.members.iter().map(El::Member).collect();
                self.say(" ");
                self.braced(&els, ind, item.span);
            }
            ItemKind::Use(u) => {
                self.say("use ");
                let path: Vec<&str> = u.path.iter().map(|n| self.name(*n)).collect();
                self.say(path.join("::"));
                match &u.tail {
                    UseTail::Module { alias } => {
                        if let Some(a) = alias {
                            self.say(" as ");
                            self.say(self.name(*a));
                        }
                    }
                    UseTail::Members(members) => {
                        let mut els: Vec<&'a (Name, Option<Name>)> = members.iter().collect();
                        if !self.has_comment(item.span) {
                            els.sort_by_key(|m| self.name(m.0));
                        }
                        let flat: Vec<String> = els.iter().map(|m| self.use_name(m)).collect();
                        let one = format!("::{{{}}};", flat.join(", "));
                        if !self.has_comment(item.span) && self.col() + width(&one) <= WIDTH {
                            return self.say(one);
                        }
                        let els: Vec<El> = els.into_iter().map(El::UseName).collect();
                        let open = self.back_to(members[0].0.span.start, b'{');
                        self.say("::");
                        self.opener("{", open);
                        let placed = self.place(&els, open, item.span.end);
                        self.seq(placed, ind + INDENT, open, item.span.end);
                        self.spaces(ind);
                        return self.say("};");
                    }
                }
                self.say(";");
            }
            ItemKind::Const { name, ty, value } => {
                self.say("const ");
                self.say(self.name(*name));
                if let Some(t) = ty {
                    self.say(": ");
                    self.say(self.ty(t));
                }
                if let Some(v) = value {
                    self.say(" = ");
                    self.expr(v, ind, 1);
                }
                self.say(";");
            }
            ItemKind::TypeAlias { name, generics, ty } => {
                self.say("type ");
                self.say(self.name(*name));
                self.say(self.generics(generics));
                self.say(" = ");
                self.say(self.ty(ty));
                self.say(";");
            }
            ItemKind::Global { name, value } => {
                self.say("global ");
                self.say(self.name(*name));
                self.say(" = ");
                self.expr(value, ind, 1);
                self.say(";");
            }
            ItemKind::Extern(names) => {
                self.say("extern ");
                let names: Vec<&str> = names.iter().map(|n| self.name(*n)).collect();
                self.say(names.join(", "));
                self.say(";");
            }
            ItemKind::Error => self.fail(item.span.start, "a broken item"),
        }
    }

    /// `{ entries }` of a struct, enum or `impl`, one entry per line (`{}` when empty).
    fn braced(&mut self, els: &[El<'a>], ind: usize, span: Span) {
        let open = self.brace_after(span);
        if els.is_empty() && !self.has_comment(Span::new(open, span.end)) {
            return self.say("{}");
        }
        self.opener("{", open);
        let placed = self.place(els, open, span.end);
        self.seq(placed, ind + INDENT, open, span.end);
        self.spaces(ind);
        self.say("}");
    }

    /// The offset of the first `{` of `span` that is a token (not in a comment or a type).
    fn brace_after(&self, span: Span) -> u32 {
        let text = &self.src[span.start as usize..span.end as usize];
        let mut lx = Lexer::new("", text);
        while let Ok(t) = lx.next_token() {
            match t.kind {
                TokenKind::Punct(Punct::LBrace) => return span.start + t.span.start,
                TokenKind::Eof => break,
                _ => {}
            }
        }
        span.start
    }

    fn generics(&self, generics: &[GenericParam]) -> String {
        if generics.is_empty() {
            return String::new();
        }
        let names: Vec<&str> = generics.iter().map(|g| self.name(g.name)).collect();
        format!("<{}>", names.join(", "))
    }

    /// `(params) -> ret`, on one line when it fits with the ` {` after it, else one parameter
    /// per line.
    fn signature(&mut self, sig: &'a FnSig, ind: usize, span: Span, body: Option<u32>) {
        let ret = sig
            .ret
            .as_ref()
            .map(|t| format!(" -> {}", self.ty(t)))
            .unwrap_or_default();
        let mut params = self.param_strings(sig);
        let flat = format!("({}){ret}", params.join(", "));
        let params_end = body.unwrap_or(span.end);
        let open = self.paren_after(span.start);
        let inside = Span::new(open, params_end);
        if self.col() + width(&flat) + 2 <= WIDTH && !self.has_comment(inside) {
            return self.say(flat);
        }
        self.opener("(", open);
        // `self` and the rest parameter aren't `Param`s; their comments go with the
        // neighbouring parameters.
        if sig.self_param.is_some() {
            self.spaces(ind + INDENT);
            self.say(params.remove(0));
            self.say(",\n");
        }
        let els: Vec<El> = sig.params.iter().map(El::Param).collect();
        let placed = self.place(&els, open, params_end);
        self.seq(placed, ind + INDENT, open, params_end);
        if let Some(rest) = params.pop().filter(|_| sig.rest.is_some()) {
            self.spaces(ind + INDENT);
            self.say(rest);
            self.say(",\n");
        }
        self.spaces(ind);
        self.say(")");
        self.say(ret);
    }

    fn paren_after(&self, at: u32) -> u32 {
        let mut i = at as usize;
        while i < self.src.len() && self.src[i] != b'(' {
            i += 1;
        }
        i as u32
    }

    fn param_strings(&self, sig: &'a FnSig) -> Vec<String> {
        let mut out = Vec::new();
        if sig.self_param.is_some() {
            out.push(match &sig.self_ty {
                Some(t) => format!("self: {}", self.ty(t)),
                None => "self".to_owned(),
            });
        }
        out.extend(sig.params.iter().map(|p| self.param(p)));
        if let Some(rest) = sig.rest {
            let mut s = format!("...{}", self.name(rest));
            if let Some(t) = &sig.rest_ty {
                s.push_str(": ");
                s.push_str(&self.ty(t));
            }
            out.push(s);
        }
        out
    }

    fn param(&self, p: &'a Param) -> String {
        let mut s = String::new();
        if p.mutable {
            s.push_str("mut ");
        }
        s.push_str(p.name.map_or("_", |n| self.name(n)));
        if let Some(t) = &p.ty {
            s.push_str(": ");
            s.push_str(&self.ty(t));
        }
        s
    }

    fn field_decl(&self, f: &'a FieldDecl) -> String {
        let mut s = String::new();
        if f.is_pub {
            s.push_str("pub ");
        }
        s.push_str(self.name(f.name));
        if let Some(t) = &f.ty {
            s.push_str(": ");
            s.push_str(&self.ty(t));
        }
        s
    }

    fn variant(&mut self, v: &'a Variant, ind: usize) {
        self.say(self.name(v.name));
        let Some(fields) = &v.fields else {
            return;
        };
        if fields.is_empty() {
            return self.say(" {}");
        }
        let flat: Vec<String> = fields.iter().map(|f| self.field_decl(f)).collect();
        let one = format!(" {{ {} }}", flat.join(", "));
        if !self.has_comment(v.span) && self.col() + width(&one) < WIDTH {
            return self.say(one);
        }
        let els: Vec<El> = fields.iter().map(El::FieldDecl).collect();
        self.say(" ");
        self.braced(&els, ind, v.span);
    }

    fn use_name(&self, n: &'a (Name, Option<Name>)) -> String {
        match n.1 {
            Some(alias) => format!("{} as {}", self.name(n.0), self.name(alias)),
            None => self.name(n.0).to_owned(),
        }
    }

    // ---- statements -------------------------------------------------------------------------

    fn stmt(&mut self, s: &'a Stmt, ind: usize) {
        match &s.kind {
            StmtKind::Let {
                scope,
                pat,
                ty,
                value,
            } => {
                self.say(if *scope { "let scope " } else { "let " });
                self.say(self.pat(pat));
                if let Some(t) = ty {
                    self.say(": ");
                    self.say(self.ty(t));
                }
                if let Some(v) = value {
                    self.say(" = ");
                    self.expr(v, ind, 1);
                }
                self.say(";");
            }
            StmtKind::Expr(e) if e.kind.is_block_like() => self.expr(e, ind, 0),
            StmtKind::Expr(e) => {
                self.expr(e, ind, 1);
                self.say(";");
            }
            StmtKind::Assign { targets, value } => {
                if let [target] = &targets[..] {
                    self.expr(target, ind, 0);
                } else {
                    self.say("(");
                    for (i, target) in targets.iter().enumerate() {
                        if i > 0 {
                            self.say(", ");
                        }
                        self.expr(target, ind, 0);
                    }
                    self.say(")");
                }
                self.say(" = ");
                self.expr(value, ind, 1);
                self.say(";");
            }
            StmtKind::CompoundAssign {
                op, target, value, ..
            } => {
                self.expr(target, ind, 0);
                self.say(" ");
                self.say(op.as_str());
                self.say("= ");
                self.expr(value, ind, 1);
                self.say(";");
            }
            StmtKind::Scope(s) => {
                self.say("scope ");
                self.then(Todo::Stmt { s, ind });
            }
            StmtKind::Item(item) => self.item(item, ind),
            StmtKind::Error => self.fail(s.span.start, "a broken statement"),
        }
    }

    fn start_block(&mut self, b: &'a Block, ind: usize) {
        self.start_list(List {
            open: "{",
            close: "}",
            els: block_els(b),
            ind,
            span: b.span,
        });
    }

    // ---- expressions ------------------------------------------------------------------------

    /// Prints `e`, one line if it fits, its later lines indented from `ind`.
    ///
    /// Suffix chains (`a.b(c)[d]?`) are trees as deep as they are long, so they are printed in
    /// a loop: down the chain to the first link that fits on one line or prints another way,
    /// then back up, appending each link's suffix (on a line of its own in a method chain).
    fn start_expr(&mut self, e: &'a Expr, ind: usize, top_reserve: usize) {
        let col = self.col();
        let mut links = Vec::new();
        let mut e = e;
        let mut reserve = top_reserve;
        // The method calls in the method chain from `e` down, when already counted.
        let mut calls = None;
        loop {
            let room = WIDTH.checked_sub(col + reserve);
            if let Some(flat) = room.and_then(|room| self.flat(e, room)) {
                self.say(flat);
                break;
            }
            match &e.kind {
                ExprKind::MethodCall { .. } | ExprKind::Field { .. } | ExprKind::Try(_) => {
                    let n = calls.unwrap_or_else(|| chain_calls(e));
                    if n >= 2 {
                        // A method chain broken before each `.`, down to its root.
                        while let ExprKind::MethodCall { obj: x, .. }
                        | ExprKind::Field { obj: x, .. }
                        | ExprKind::Try(x) = &e.kind
                        {
                            links.push(Link::Chained(e));
                            e = x;
                        }
                        calls = None;
                    } else {
                        links.push(Link::Inline(e));
                        let method = matches!(e.kind, ExprKind::MethodCall { .. });
                        calls = Some(n - usize::from(method));
                        e = e.chain_lhs().expect("a chain link");
                    }
                }
                ExprKind::Call { callee: x, .. }
                | ExprKind::Path { base: x, .. }
                | ExprKind::Index { obj: x, .. }
                | ExprKind::As { expr: x, .. } => {
                    links.push(Link::Inline(e));
                    calls = None;
                    e = x;
                }
                _ => {
                    self.unchained(e, ind, reserve);
                    break;
                }
            }
            reserve = 0;
        }
        for (i, link) in links.into_iter().enumerate().rev() {
            // Only the whole expression's last line has something after it.
            let reserve = if i == 0 { top_reserve } else { 0 };
            self.then(Todo::Link { link, ind, reserve });
        }
    }

    /// Appends a chain's `link` to what it applies to.
    fn link(&mut self, link: Link<'a>, mut ind: usize, reserve: usize) {
        let e = match link {
            Link::Inline(e) => e,
            Link::Chained(e) => {
                if !matches!(e.kind, ExprKind::Try(_)) {
                    ind += INDENT;
                    self.say("\n");
                    self.spaces(ind);
                }
                e
            }
        };
        match &e.kind {
            ExprKind::Call { args, args_at, .. } => {
                self.call_args(args, *args_at, e.span.end, ind, reserve);
            }
            ExprKind::MethodCall {
                name,
                args,
                args_at,
                ..
            } => {
                self.say(".");
                self.say(self.name(*name));
                self.call_args(args, *args_at, e.span.end, ind, reserve);
            }
            ExprKind::Field { name, .. } => {
                self.say(".");
                self.say(self.name(*name));
            }
            ExprKind::Path { name, .. } => {
                self.say("::");
                self.say(self.name(*name));
            }
            ExprKind::Index { key, .. } => {
                self.say("[");
                self.expr(key, ind, 0);
                self.say("]");
            }
            ExprKind::As { ty, optional, .. } => {
                self.say(if *optional { " as? " } else { " as " });
                self.say(self.ty(ty));
            }
            _ => self.say("?"),
        }
    }

    /// Prints `e`, which isn't a suffix chain's link, when it doesn't fit on one line.
    fn unchained(&mut self, e: &'a Expr, ind: usize, reserve: usize) {
        match &e.kind {
            ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::Field { .. }
            | ExprKind::Path { .. }
            | ExprKind::Index { .. }
            | ExprKind::As { .. }
            | ExprKind::Try(_) => unreachable!("printed by `start_expr`"),
            ExprKind::Closure(c) => {
                self.say(self.closure_params(&c.sig));
                if let Some(ret) = &c.sig.ret {
                    self.say(" -> ");
                    self.say(self.ty(ret));
                }
                self.say(" ");
                self.expr(&c.body, ind, 0);
            }
            ExprKind::Array(items) => {
                let els = items.iter().map(El::Expr).collect();
                self.list("[", "]", els, ind, e.span);
            }
            ExprKind::Map(entries) => {
                let els = entries.iter().map(El::Entry).collect();
                self.list("#{", "}", els, ind, e.span);
            }
            ExprKind::StructLit { path, fields } => {
                self.expr(path, ind, 0);
                self.say(" ");
                let els = fields.iter().map(El::Field).collect();
                let open = self.back_to_brace(path.span.end, e.span.end);
                self.list("{", "}", els, ind, Span::new(open, e.span.end));
            }
            ExprKind::Binary { .. } => self.binary(e, ind, reserve),
            ExprKind::Unary { op, expr } => {
                self.say(op.as_str());
                self.expr(expr, ind, 0);
            }
            ExprKind::Paren(inner) => {
                self.say("(");
                self.expr(inner, ind, 0);
                self.say(")");
            }
            ExprKind::Tuple(items) => {
                let els = items.iter().map(El::Expr).collect();
                self.list("(", ")", els, ind, e.span);
            }
            ExprKind::Spread(inner) => {
                self.say("...");
                self.expr(inner, ind, 0);
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                self.expr(start, ind, 0);
                self.say(if *inclusive { "..=" } else { ".." });
                self.expr(end, ind, 0);
            }
            ExprKind::If { .. } => self.if_expr(e, ind),
            ExprKind::Match { scrutinee, arms } => {
                self.say("match ");
                self.expr(scrutinee, ind, 0);
                self.say(" ");
                let els = arms.iter().map(El::Arm).collect();
                let open = self.back_to_brace(scrutinee.span.end, e.span.end);
                self.list("{", "}", els, ind, Span::new(open, e.span.end));
            }
            ExprKind::Block(b) => self.block(b, ind),
            ExprKind::Loop { label, body } => {
                self.say(self.label(*label));
                self.say("loop ");
                self.block(body, ind);
            }
            ExprKind::While { label, cond, body } => {
                self.say(self.label(*label));
                self.say("while ");
                self.expr(cond, ind, 0);
                self.say(" ");
                self.block(body, ind);
            }
            ExprKind::For {
                label,
                pat,
                iter,
                body,
            } => {
                self.say(self.label(*label));
                self.say("for ");
                self.say(self.pat(pat));
                self.say(" in ");
                self.expr(iter, ind, 0);
                self.say(" ");
                self.block(body, ind);
            }
            ExprKind::Return(Some(v)) => {
                self.say("return ");
                self.expr(v, ind, reserve);
            }
            ExprKind::Break {
                label,
                value: Some(v),
            } => {
                self.say("break ");
                if let Some(l) = label {
                    self.say(self.label_name(*l));
                    self.say(" ");
                }
                self.expr(v, ind, 0);
            }
            ExprKind::Error => self.fail(e.span.start, "a broken expression"),
            // Leaves, and forms whose one-line text is all there is.
            _ => {
                if self.has_comment(e.span) {
                    self.fail(e.span.start, "a comment inside an expression");
                }
                self.say(self.leaf(e));
            }
        }
    }

    /// The offset of the `{` between `from` and `to`.
    fn back_to_brace(&self, from: u32, to: u32) -> u32 {
        let mut i = from as usize;
        while i < to as usize && self.src[i] != b'{' {
            i += 1;
        }
        i as u32
    }

    /// Whether `e` is a string written over several lines, which stays as written: a call
    /// whose last argument it is keeps its parentheses around it (`f(r#"` ... `"#)`).
    fn multiline_string(&self, e: &Expr) -> bool {
        matches!(e.kind, ExprKind::Str(_) | ExprKind::Template(_))
            && self.text(e.span).contains('\n')
    }

    /// `(args)`: on one line; or with every argument but the last on the line and the last (a
    /// closure, a table, a `match`, a string over several lines, or a call that is the only
    /// argument) broken from there ([`Trial`]); or one argument per line.
    fn call_args(&mut self, args: &'a [Expr], args_at: u32, end: u32, ind: usize, reserve: usize) {
        let col = self.col();
        let region = Span::new(args_at, end);
        let instead = List {
            open: "(",
            close: ")",
            els: args.iter().map(El::Expr).collect(),
            ind,
            span: region,
        };
        if self.has_comment(region) {
            return self.start_list(instead);
        }
        let room = WIDTH.checked_sub(col + reserve + 2);
        if let Some(flat) = room.and_then(|room| self.flat_list(args, room)) {
            return self.say(format!("({flat})"));
        }
        if let Some((last, firsts)) = args.split_last() {
            if overflows(last)
                || self.multiline_string(last)
                || (firsts.is_empty() && matches!(last.kind, ExprKind::Call { .. }))
            {
                if let Some(mut firsts) = self.flat_list(firsts, WIDTH) {
                    if !firsts.is_empty() {
                        firsts.push_str(", ");
                    }
                    if col + 1 + width(&firsts) < WIDTH {
                        self.trials.push(Trial {
                            out: self.out.len(),
                            todo: self.waiting,
                            instead,
                        });
                        self.say("(");
                        self.say(firsts);
                        self.expr(last, ind, reserve + 1);
                        return self.then(Todo::TrialEnd);
                    }
                }
            }
        }
        self.start_list(instead);
    }

    /// `open entries close`, one entry per line (`open close` when empty).
    fn list(
        &mut self,
        open: &'static str,
        close: &'static str,
        els: Vec<El<'a>>,
        ind: usize,
        span: Span,
    ) {
        self.then(Todo::List(List {
            open,
            close,
            els,
            ind,
            span,
        }));
    }

    fn start_list(&mut self, list: List<'a>) {
        let List {
            open,
            close,
            els,
            ind,
            span,
        } = list;
        if els.is_empty() && !self.has_comment(span) {
            self.say(open);
            return self.say(close);
        }
        self.opener(open, span.start);
        let placed = self.place(&els, span.start, span.end);
        self.seq(placed, ind + INDENT, span.start, span.end);
        self.spaces(ind);
        self.say(close);
    }

    /// An operator chain broken before each operator of the loosest kind in it.
    fn binary(&mut self, e: &'a Expr, ind: usize, reserve: usize) {
        let ExprKind::Binary { op, .. } = &e.kind else {
            unreachable!()
        };
        let power = op.binding_power();
        // The operators and their right sides, from the last.
        let mut operands = Vec::new();
        let mut first = e;
        while let ExprKind::Binary { op, lhs, rhs, .. } = &first.kind {
            // `**` is right-associative: its chain runs down the right side, so only the first
            // operator is this one's.
            let left = power.0 < power.1;
            if op.binding_power() != power || !(left || operands.is_empty()) {
                break;
            }
            operands.push((*op, &**rhs));
            first = lhs;
        }
        self.expr(first, ind, 0);
        let count = operands.len();
        for (i, (op, e)) in operands.into_iter().enumerate().rev() {
            self.then(Todo::Operand {
                op,
                e,
                ind,
                reserve: if i == 0 { reserve } else { 0 },
                second: i + 1 == count,
            });
        }
    }

    fn operand(&mut self, op: BinOp, e: &'a Expr, ind: usize, reserve: usize, second: bool) {
        // `if c {\n..\n} else {\n..\n} * 2`: after a first operand that ends in a closing
        // brace of its own, the rest stays on that line when it fits.
        let line = self.out.rsplit('\n').next();
        if second && line.is_some_and(|l| l.trim() == "}") {
            let taken = self.col() + op.as_str().len() + 2 + reserve;
            let room = WIDTH.checked_sub(taken);
            if let Some(flat) = room.and_then(|room| self.flat(e, room)) {
                return self.say(format!(" {} {flat}", op.as_str()));
            }
        }
        self.say("\n");
        self.spaces(ind + INDENT);
        self.say(op.as_str());
        self.say(" ");
        self.expr(e, ind + INDENT, reserve);
    }

    fn closure_params(&self, sig: &'a FnSig) -> String {
        let params = self.param_strings(sig);
        if params.is_empty() {
            "||".to_owned()
        } else {
            format!("|{}|", params.join(", "))
        }
    }

    /// `if c { .. } else ..`. An `else if` chain nests to the right as deep as it is long, so
    /// its arms are printed in a loop.
    fn if_expr(&mut self, e: &'a Expr, ind: usize) {
        let mut arm = e;
        while let ExprKind::If { cond, then, else_ } = &arm.kind {
            self.say("if ");
            self.expr(cond, ind, 0);
            self.say(" ");
            self.block(then, ind);
            let Some(other) = else_ else {
                return;
            };
            self.say(" else ");
            arm = other;
        }
        match &arm.kind {
            ExprKind::Block(b) => self.block(b, ind),
            _ => self.expr(arm, ind, 0),
        }
    }

    fn arm(&mut self, a: &'a Arm, ind: usize) {
        self.say(self.pat(&a.pat));
        if let Some(g) = &a.guard {
            self.say(" if ");
            self.expr(g, ind, 0);
        }
        self.say(" => ");
        match &a.body.kind {
            ExprKind::Block(b) => self.block(b, ind),
            _ => self.expr(&a.body, ind, 0),
        }
    }

    fn entry(&mut self, entry: &'a MapEntry, ind: usize, reserve: usize) {
        match entry {
            MapEntry::Positional(e) => self.expr(e, ind, reserve),
            MapEntry::Named(_, key, v) => {
                self.say(self.text(*key));
                self.say(": ");
                self.expr(v, ind, reserve);
            }
            MapEntry::Keyed(k, v) => {
                self.say("[");
                self.expr(k, ind, 0);
                self.say("]: ");
                self.expr(v, ind, reserve);
            }
        }
    }

    fn field_init(&mut self, f: &'a FieldInit, ind: usize, reserve: usize) {
        self.say(self.name(f.name));
        if let Some(v) = &f.value {
            self.say(": ");
            self.expr(v, ind, reserve);
        }
    }

    fn label(&self, label: Option<Name>) -> String {
        match label {
            Some(l) => format!("{}: ", self.label_name(l)),
            None => String::new(),
        }
    }

    fn label_name(&self, l: Name) -> String {
        let t = self.text(l.span);
        if t.starts_with('\'') {
            t.to_owned()
        } else {
            format!("'{t}")
        }
    }

    /// `e` on one line, if it can be (no block bodies, no comments inside) and is at most `room`
    /// columns wide.
    ///
    /// This recurses, but every expression around another takes at least a column, so it goes
    /// no deeper than `room`.
    fn flat(&self, e: &'a Expr, room: usize) -> Option<String> {
        // The room for each part of `e`.
        let part = room.checked_sub(1)?;
        if self.has_comment(e.span) {
            return None;
        }
        let text = match &e.kind {
            ExprKind::Path { base, name } => {
                format!("{}::{}", self.flat(base, part)?, self.name(*name))
            }
            ExprKind::Field { obj, name } => {
                format!("{}.{}", self.flat(obj, part)?, self.name(*name))
            }
            ExprKind::Index { obj, key } => {
                format!("{}[{}]", self.flat(obj, part)?, self.flat(key, part)?)
            }
            ExprKind::Call { callee, args, .. } => format!(
                "{}({})",
                self.flat(callee, part)?,
                self.flat_list(args, part)?
            ),
            ExprKind::MethodCall {
                obj, name, args, ..
            } => format!(
                "{}.{}({})",
                self.flat(obj, part)?,
                self.name(*name),
                self.flat_list(args, part)?
            ),
            ExprKind::Closure(c) => {
                if c.sig.ret.is_some() || c.body.kind.is_block_like() {
                    return None;
                }
                format!(
                    "{} {}",
                    self.closure_params(&c.sig),
                    self.flat(&c.body, part)?
                )
            }
            ExprKind::Array(items) => format!("[{}]", self.flat_list(items, part)?),
            ExprKind::Map(entries) if entries.is_empty() => "#{}".to_owned(),
            ExprKind::Map(entries) => format!(
                "#{{ {} }}",
                join_flat(entries, part, |entry, room| self.flat_entry(entry, room))?
            ),
            ExprKind::StructLit { path, fields } => {
                let path = self.flat(path, part)?;
                if fields.is_empty() {
                    format!("{path} {{}}")
                } else {
                    let fields = join_flat(fields, part, |f, room| {
                        let name = self.name(f.name);
                        Some(match &f.value {
                            Some(v) => format!("{name}: {}", self.flat(v, room)?),
                            None => name.to_owned(),
                        })
                    })?;
                    format!("{path} {{ {fields} }}")
                }
            }
            ExprKind::Binary { op, lhs, rhs, .. } => format!(
                "{} {} {}",
                self.flat(lhs, part)?,
                op.as_str(),
                self.flat(rhs, part)?
            ),
            ExprKind::Unary { op, expr } => {
                format!("{}{}", op.as_str(), self.flat(expr, part)?)
            }
            ExprKind::Paren(inner) => format!("({})", self.flat(inner, part)?),
            ExprKind::As { expr, ty, optional } => format!(
                "{} as{} {}",
                self.flat(expr, part)?,
                if *optional { "?" } else { "" },
                self.ty(ty)
            ),
            ExprKind::Tuple(items) => format!("({})", self.flat_list(items, part)?),
            ExprKind::Spread(inner) => format!("...{}", self.flat(inner, part)?),
            ExprKind::Try(inner) => format!("{}?", self.flat(inner, part)?),
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => format!(
                "{}{}{}",
                self.flat(start, part)?,
                if *inclusive { "..=" } else { ".." },
                self.flat(end, part)?
            ),
            ExprKind::If { cond, then, else_ } => {
                // rustfmt's short form: `if c { a } else { b }`, each branch one expression.
                let ExprKind::Block(other) = &else_.as_ref()?.kind else {
                    return None;
                };
                let part = part.min(SHORT_IF);
                let a = self.short_branch(then, part)?;
                let b = self.short_branch(other, part)?;
                let s = format!("if {} {{ {a} }} else {{ {b} }}", self.flat(cond, part)?);
                if width(&s) > SHORT_IF {
                    return None;
                }
                s
            }
            ExprKind::Return(Some(v)) => format!("return {}", self.flat(v, part)?),
            ExprKind::Break {
                label,
                value: Some(v),
            } => {
                let label = label.map_or(String::new(), |l| format!("{} ", self.label_name(l)));
                format!("break {label}{}", self.flat(v, part)?)
            }
            ExprKind::Match { .. }
            | ExprKind::Block(_)
            | ExprKind::Loop { .. }
            | ExprKind::While { .. }
            | ExprKind::For { .. }
            | ExprKind::Error => return None,
            _ => self.leaf(e),
        };
        (width(&text) <= room).then_some(text)
    }

    /// An expression with no parts to print: a name, a literal, `return` alone.
    fn leaf(&self, e: &'a Expr) -> String {
        match &e.kind {
            ExprKind::Return(None) => "return".to_owned(),
            ExprKind::Break { label: Some(l), .. } => format!("break {}", self.label_name(*l)),
            ExprKind::Break { label: None, .. } => "break".to_owned(),
            ExprKind::Continue { label: Some(l) } => format!("continue {}", self.label_name(*l)),
            ExprKind::Continue { label: None } => "continue".to_owned(),
            _ => self.text(e.span).to_owned(),
        }
    }

    fn short_branch(&self, b: &'a Block, room: usize) -> Option<String> {
        if !b.stmts.is_empty() || self.has_comment(b.span) {
            return None;
        }
        let tail = b.tail.as_ref()?;
        if tail.kind.is_block_like() {
            return None;
        }
        self.flat(tail, room)
    }

    fn flat_list(&self, items: &'a [Expr], room: usize) -> Option<String> {
        join_flat(items, room, |e, room| self.flat(e, room))
    }

    fn flat_entry(&self, entry: &'a MapEntry, room: usize) -> Option<String> {
        Some(match entry {
            MapEntry::Positional(e) => self.flat(e, room)?,
            MapEntry::Named(_, key, v) => format!("{}: {}", self.text(*key), self.flat(v, room)?),
            MapEntry::Keyed(k, v) => {
                format!("[{}]: {}", self.flat(k, room)?, self.flat(v, room)?)
            }
        })
    }

    // ---- patterns and types -------------------------------------------------------------------

    fn pat(&self, p: &'a Pat) -> String {
        match &p.kind {
            PatKind::Wild => "_".to_owned(),
            PatKind::Bind { name, mutable } => {
                format!("{}{}", if *mutable { "mut " } else { "" }, self.name(*name))
            }
            PatKind::Lit(e) => self.text(e.span).to_owned(),
            PatKind::Range {
                start,
                end,
                inclusive,
            } => format!(
                "{}{}{}",
                self.text(start.span),
                if *inclusive { "..=" } else { ".." },
                self.text(end.span)
            ),
            PatKind::Or(ps) => {
                let parts: Vec<String> = ps.iter().map(|p| self.pat(p)).collect();
                parts.join(" | ")
            }
            PatKind::Tuple(ps) => {
                let parts: Vec<String> = ps.iter().map(|p| self.pat(p)).collect();
                format!("({})", parts.join(", "))
            }
            PatKind::Struct { path, fields, rest } => {
                let path = self.text(path.span);
                let mut parts: Vec<String> = fields
                    .iter()
                    .map(|f| match &f.pat {
                        Some(p) => format!("{}: {}", self.name(f.name), self.pat(p)),
                        None => self.name(f.name).to_owned(),
                    })
                    .collect();
                if *rest {
                    parts.push("..".to_owned());
                }
                if parts.is_empty() {
                    format!("{path} {{}}")
                } else {
                    format!("{path} {{ {} }}", parts.join(", "))
                }
            }
            PatKind::Path(e) => self.text(e.span).to_owned(),
        }
    }

    /// A type annotation's tokens, spaced canonically. The tokens come from the source, so
    /// parentheses the tree flattens (`(A | B)?`) stay.
    fn ty(&self, t: &'a Type) -> String {
        let text = self.text(t.span);
        if self.has_comment(t.span) {
            return text.to_owned();
        }
        let mut lx = Lexer::new("", text.as_bytes());
        let mut out = String::new();
        let mut prev: Option<TokenKind> = None;
        loop {
            let Ok(tok) = lx.next_token() else {
                return text.to_owned();
            };
            if tok.kind == TokenKind::Eof {
                break;
            }
            let piece = &text[tok.span.start as usize..tok.span.end as usize];
            if let Some(p) = prev {
                if space_between(p, tok.kind) {
                    out.push(' ');
                }
            }
            out.push_str(piece);
            prev = Some(tok.kind);
        }
        out
    }
}

/// The one-line forms of `items` with `, ` between them, if they are at most `room` columns
/// wide.
fn join_flat<'a, T>(
    items: &'a [T],
    room: usize,
    flat: impl Fn(&'a T, usize) -> Option<String>,
) -> Option<String> {
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&flat(item, room.checked_sub(width(&out))?)?);
    }
    (width(&out) <= room).then_some(out)
}

/// Whether a type's tokens `a` and `b` take a space between them.
fn space_between(a: TokenKind, b: TokenKind) -> bool {
    use TokenKind::Punct as P;
    let word = |k: TokenKind| {
        matches!(
            k,
            TokenKind::Ident(_) | TokenKind::Keyword(_) | TokenKind::Str(_)
        )
    };
    match (a, b) {
        (P(Punct::Comma | Punct::Colon), _) => true,
        (P(Punct::Pipe | Punct::Arrow), _) | (_, P(Punct::Pipe | Punct::Arrow)) => true,
        (P(Punct::HashBrace), P(Punct::RBrace)) => false,
        (P(Punct::HashBrace), _) | (_, P(Punct::RBrace)) => true,
        (TokenKind::Keyword(Keyword::Fn), P(Punct::LParen)) => false,
        _ => word(a) && word(b),
    }
}

/// How many method calls a chain ending in `e` holds.
fn chain_calls(e: &Expr) -> usize {
    let mut calls = 0;
    let mut e = e;
    loop {
        match &e.kind {
            ExprKind::MethodCall { obj, .. } => {
                calls += 1;
                e = obj;
            }
            ExprKind::Field { obj: x, .. } | ExprKind::Try(x) => e = x,
            _ => return calls,
        }
    }
}

/// Whether a last argument may break from the call's line: `f(a, |x| {`, `f(#{` or
/// `f(a, match x {`.
fn overflows(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::Closure(_)
            | ExprKind::Map(_)
            | ExprKind::Array(_)
            | ExprKind::StructLit { .. }
            | ExprKind::Match { .. }
    )
}

fn block_els(b: &Block) -> Vec<El<'_>> {
    let mut els: Vec<El> = b.stmts.iter().map(El::Stmt).collect();
    if let Some(t) = &b.tail {
        els.push(El::Tail(t));
    }
    els
}

/// The sort key of a `use` line: its path as written.
pub(crate) fn use_path_key(src: &[u8], u: &UseDecl) -> String {
    let text = |n: &Name| {
        String::from_utf8_lossy(&src[n.span.start as usize..n.span.end as usize]).into_owned()
    };
    let mut key: Vec<String> = u.path.iter().map(text).collect();
    if let UseTail::Module { alias: Some(a) } = &u.tail {
        key.push(format!(" as {}", text(a)));
    }
    key.join("::")
}
