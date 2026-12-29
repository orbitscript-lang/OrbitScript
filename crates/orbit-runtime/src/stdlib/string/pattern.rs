//! Lua patterns (manual §6.4.1): a backtracking matcher that interprets the
//! pattern bytes directly. Pure: no VM access.

use std::fmt;

use crate::locale::{CharTables, class};

/// Most captures one pattern may have.
pub(crate) const MAX_CAPTURES: usize = 32;

/// How many choices a match may leave open before `pattern too complex`; the
/// reference accepts `string.rep("a?", 199)` and rejects 200.
const MAX_DEPTH: usize = 200;

/// Bytes that make a pattern more than a plain substring search.
const SPECIALS: &[u8] = b"^$*+?.([%-";

/// Whether `pat` has no pattern syntax, so a substring search is enough.
pub(crate) fn is_plain(pat: &[u8]) -> bool {
    !pat.iter().any(|b| SPECIALS.contains(b))
}

/// Find `needle` in `hay` starting at byte offset `from`.
pub(crate) fn find_plain(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= hay.len()).then_some(from);
    }
    let first = needle[0];
    let last_start = hay.len().checked_sub(needle.len())?;
    let mut i = from;
    while i <= last_start {
        i += hay[i..=last_start].iter().position(|&b| b == first)?;
        if &hay[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Why a pattern couldn't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatternError {
    EndsWithPercent,
    MissingBracket,
    MissingBalanceArgs,
    MissingFrontierBracket,
    InvalidCaptureIndex(usize),
    InvalidPatternCapture,
    UnfinishedCapture,
    TooManyCaptures,
    TooComplex,
}

impl fmt::Display for PatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PatternError::EndsWithPercent => f.write_str("malformed pattern (ends with '%')"),
            PatternError::MissingBracket => f.write_str("malformed pattern (missing ']')"),
            PatternError::MissingBalanceArgs => {
                f.write_str("malformed pattern (missing arguments to '%b')")
            }
            PatternError::MissingFrontierBracket => {
                f.write_str("missing '[' after '%f' in pattern")
            }
            PatternError::InvalidCaptureIndex(n) => write!(f, "invalid capture index %{n}"),
            PatternError::InvalidPatternCapture => f.write_str("invalid pattern capture"),
            PatternError::UnfinishedCapture => f.write_str("unfinished capture"),
            PatternError::TooManyCaptures => f.write_str("too many captures"),
            PatternError::TooComplex => f.write_str("pattern too complex"),
        }
    }
}

type Res<T> = Result<T, PatternError>;

/// The extent of one capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extent {
    /// Opened, not yet closed.
    Open,
    /// `()`: a position, no text.
    Position,
    /// Closed, this many bytes long.
    Len(usize),
}

/// A capture's value once a match succeeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Capture {
    /// Bytes `start..end` of the subject.
    Span(usize, usize),
    /// A position capture: 0-based byte offset (Lua sees it plus one).
    Position(usize),
}

/// The captures of the last match, kept apart from the [`Matcher`] so they
/// outlive its borrow of the subject and one set serves every start
/// position a search tries.
#[derive(Debug, Clone)]
pub(crate) struct Captures {
    level: usize,
    caps: [(usize, Extent); MAX_CAPTURES],
    /// During a match, what to try when it fails from here on, innermost last. Each item of the
    /// pattern adds at most one, so there are never more than the pattern has bytes.
    choices: Vec<Choice>,
}

impl Default for Captures {
    fn default() -> Self {
        Self::new()
    }
}

impl Captures {
    pub(crate) fn new() -> Self {
        Captures {
            level: 0,
            caps: [(0, Extent::Open); MAX_CAPTURES],
            choices: Vec::new(),
        }
    }

    /// Number of captures the last successful match made.
    pub(crate) fn level(&self) -> usize {
        self.level
    }

    /// How many values a match yields: its captures, or the whole match.
    pub(crate) fn nresults(&self) -> usize {
        self.level.max(1)
    }

    /// Capture `i` of the last successful match `start..end`. With no
    /// captures, capture 0 is the whole match.
    pub(crate) fn capture(&self, i: usize, start: usize, end: usize) -> Res<Capture> {
        if i >= self.level {
            if i == 0 {
                return Ok(Capture::Span(start, end));
            }
            return Err(PatternError::InvalidCaptureIndex(i + 1));
        }
        let (at, ext) = self.caps[i];
        match ext {
            Extent::Open => Err(PatternError::UnfinishedCapture),
            Extent::Position => Ok(Capture::Position(at)),
            Extent::Len(n) => Ok(Capture::Span(at, at + n)),
        }
    }
}

/// A single-character class, decoded once so loops over the subject don't
/// re-read the pattern.
#[derive(Debug, Clone, Copy)]
enum Item {
    /// `.`
    Any,
    /// A literal byte (or `%` and a non-letter).
    Lit(u8),
    /// `%a` and friends: the class's bit in [`CLASSES`], and whether it is
    /// the complement (upper case).
    Class { mask: u16, neg: bool },
    /// `[...]` from `[` at `p` to `]` at `close`.
    Set { p: usize, close: usize },
}

/// What follows a single-character class in a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Suffix {
    /// Nothing: it matches one character.
    One,
    /// `?`
    Optional,
    /// `+`
    Plus,
    /// `*` or `-`
    Star,
}

/// A matcher over one subject and pattern, recording into a [`Captures`].
/// Reusable across start positions.
#[derive(Debug)]
pub(crate) struct Matcher<'a, 'c> {
    src: &'a [u8],
    pat: &'a [u8],
    /// The locale's character classes.
    chars: &'a CharTables,
    caps: &'c mut Captures,
}

/// What a match goes back to, or undoes, when the rest of the pattern doesn't match.
#[derive(Debug, Clone)]
enum Choice {
    /// `x?` matched an `x`: go on at `p` from `s` without it.
    Skip { s: usize, p: usize },
    /// `x*` or `x+` took the bytes up to `s`: go on at `p` from one that is
    /// closer to `from`.
    Fewer { from: usize, s: usize, p: usize },
    /// `x-`, with `x` at `item` in the pattern, took the bytes up to `s`: take one more, then go
    /// on at `p`.
    More { s: usize, p: usize, item: usize },
    /// A capture was opened.
    Opened,
    /// Capture `i` was closed.
    Closed(usize),
}

/// Where a match goes on: at byte `s` of the subject and `p` of the pattern.
type At = (usize, usize);

impl<'a, 'c> Matcher<'a, 'c> {
    pub(crate) fn new(
        src: &'a [u8],
        pat: &'a [u8],
        chars: &'a CharTables,
        caps: &'c mut Captures,
    ) -> Self {
        Matcher {
            src,
            pat,
            chars,
            caps,
        }
    }

    /// Try to match the pattern from byte `p` of the pattern at byte `s` of
    /// the subject. Returns where the match ends.
    pub(crate) fn match_at(&mut self, s: usize, p: usize) -> Res<Option<usize>> {
        self.caps.choices.clear();
        self.caps.level = 0;
        let mut at = (s, p);
        loop {
            if let Some(end) = self.advance(at.0, at.1)? {
                return Ok(Some(end));
            }
            match self.back_up() {
                Some(earlier) => at = earlier,
                None => return Ok(None),
            }
        }
    }

    /// The first match of the pattern from byte `p` starting at or after
    /// subject byte `from` (only at `from` if `anchored`), skipping a match
    /// that ends at `reject` (an empty match where the last one ended).
    /// Returns its span; the captures are in the [`Captures`].
    pub(crate) fn find_from(
        &mut self,
        from: usize,
        p: usize,
        anchored: bool,
        reject: Option<usize>,
    ) -> Res<Option<(usize, usize)>> {
        let len = self.src.len();
        if from > len {
            return Ok(None);
        }
        if anchored {
            return Ok(match self.match_at(from, p)? {
                Some(e) if Some(e) != reject => Some((from, e)),
                _ => None,
            });
        }
        let lead = self.lead_item(p);
        let mut s = from;
        loop {
            // Where a first item without a repetition can't match, the
            // matcher would fail at once, so those positions are skipped.
            if let Some((it, Suffix::One | Suffix::Plus)) = lead {
                match self.src[s..].iter().position(|&c| self.matches(it, c)) {
                    Some(k) => s += k,
                    None => return Ok(None),
                }
            }
            match self.match_at(s, p)? {
                Some(e) if Some(e) != reject => return Ok(Some((s, e))),
                Some(_) => s += 1,
                None => match lead {
                    // A first item `x+`, `x*` or `x-` that failed from `s`
                    // tried the rest of the pattern after every position up
                    // to the end `r` of the run of `x` from `s`, with no
                    // captures open. A start inside the run, or at `r`,
                    // would only try some of those again, so the next
                    // candidate is past `r`.
                    Some((it, Suffix::Plus | Suffix::Star)) => {
                        let run = self.src[s..].iter().position(|&c| !self.matches(it, c));
                        s += run.unwrap_or(len - s) + 1;
                    }
                    _ => s += 1,
                },
            }
            if s > len {
                return Ok(None);
            }
        }
    }

    #[inline]
    fn choose(&mut self, choice: Choice) -> Res<()> {
        // The reference counts the match itself too.
        if self.caps.choices.len() + 1 >= MAX_DEPTH {
            return Err(PatternError::TooComplex);
        }
        if self.caps.choices.capacity() == 0 {
            // Enough for most patterns.
            self.caps.choices.reserve(16);
        }
        self.caps.choices.push(choice);
        Ok(())
    }

    /// Match the pattern from `p` on at `s`, taking the first choice everywhere. Returns where
    /// the match ends, or `None` when it fails.
    fn advance(&mut self, mut s: usize, mut p: usize) -> Res<Option<usize>> {
        let pat = self.pat;
        loop {
            let Some(&c) = pat.get(p) else {
                return Ok(Some(s));
            };
            match c {
                b'(' => {
                    let position = pat.get(p + 1) == Some(&b')');
                    self.open_capture(s, position)?;
                    p += if position { 2 } else { 1 };
                    continue;
                }
                b')' => {
                    self.close_capture(s)?;
                    p += 1;
                    continue;
                }
                b'$' if p + 1 == pat.len() => {
                    return Ok((s == self.src.len()).then_some(s));
                }
                b'%' if pat.get(p + 1) == Some(&b'b') => match self.balance(s, p + 2)? {
                    Some(e) => {
                        s = e;
                        p += 4;
                        continue;
                    }
                    None => return Ok(None),
                },
                b'%' if pat.get(p + 1) == Some(&b'f') => {
                    p += 2;
                    if pat.get(p) != Some(&b'[') {
                        return Err(PatternError::MissingFrontierBracket);
                    }
                    let end = self.item_end(p)?;
                    let prev = if s == 0 { 0 } else { self.src[s - 1] };
                    let cur = self.src.get(s).copied().unwrap_or(0);
                    if !self.in_set(prev, p, end - 1) && self.in_set(cur, p, end - 1) {
                        p = end;
                        continue;
                    }
                    return Ok(None);
                }
                b'%' if pat.get(p + 1).is_some_and(u8::is_ascii_digit) => {
                    match self.back_reference(s, pat[p + 1])? {
                        Some(e) => {
                            s = e;
                            p += 2;
                            continue;
                        }
                        None => return Ok(None),
                    }
                }
                _ => {}
            }
            // A single-character class, maybe with a repetition suffix.
            let end = self.item_end(p)?;
            let here = s < self.src.len() && self.single(self.src[s], p, end);
            match pat.get(end) {
                Some(b'?') => {
                    p = end + 1;
                    if here {
                        self.choose(Choice::Skip { s, p })?;
                        s += 1;
                    }
                }
                Some(b'+') if !here => return Ok(None),
                Some(&c @ (b'+' | b'*')) => {
                    let from = s + usize::from(c == b'+');
                    let run_end = from + self.run(from, self.item(p, end));
                    p = end + 1;
                    let next = self.must_match(p);
                    let Some(at) = self.last_match(from, run_end, next) else {
                        return Ok(None);
                    };
                    s = at;
                    if p == pat.len() {
                        return Ok(Some(s));
                    }
                    self.choose(Choice::Fewer { from, s, p })?;
                }
                Some(b'-') => {
                    let (item, x) = (p, self.item(p, end));
                    p = end + 1;
                    let next = self.must_match(p);
                    let Some(at) = self.first_match(s, x, next) else {
                        return Ok(None);
                    };
                    s = at;
                    self.choose(Choice::More { s, p, item })?;
                }
                _ => {
                    if !here {
                        return Ok(None);
                    }
                    s += 1;
                    p = end;
                }
            }
        }
    }

    /// The single-character class at pattern byte `p` and its repetition
    /// suffix, if the pattern continues there with one (not a capture,
    /// anchor, `%b`, `%f` or back-reference) that is well formed.
    fn lead_item(&self, p: usize) -> Option<(Item, Suffix)> {
        let pat = self.pat;
        match *pat.get(p)? {
            b'(' | b')' => return None,
            b'$' if p + 1 == pat.len() => return None,
            b'%' if pat
                .get(p + 1)
                .is_some_and(|&c| c == b'b' || c == b'f' || c.is_ascii_digit()) =>
            {
                return None;
            }
            _ => {}
        }
        let end = self.item_end(p).ok()?;
        let suffix = match pat.get(end) {
            Some(b'?') => Suffix::Optional,
            Some(b'+') => Suffix::Plus,
            Some(b'*' | b'-') => Suffix::Star,
            _ => Suffix::One,
        };
        Some((self.item(p, end), suffix))
    }

    /// The item at pattern byte `p` if a match from there must start with
    /// one character of it: a single-character class alone or with `+`.
    /// Matching from `p` then fails at once, without error, at a subject
    /// position the item doesn't match.
    fn must_match(&self, p: usize) -> Option<Item> {
        match self.lead_item(p)? {
            (it, Suffix::One | Suffix::Plus) => Some(it),
            _ => None,
        }
    }

    /// Undo what was matched since the innermost choice that has something left to try, and
    /// return where that goes on.
    fn back_up(&mut self) -> Option<At> {
        while let Some(choice) = self.caps.choices.last_mut() {
            match *choice {
                Choice::Skip { s, p } => {
                    self.caps.choices.pop();
                    return Some((s, p));
                }
                Choice::Fewer { from, s, p } => {
                    let next = self.must_match(p);
                    let fewer = s.checked_sub(1).filter(|&s| s >= from);
                    if let Some(at) = fewer.and_then(|to| self.last_match(from, to, next)) {
                        if let Some(Choice::Fewer { s, .. }) = self.caps.choices.last_mut() {
                            *s = at;
                        }
                        return Some((at, p));
                    }
                }
                Choice::More { s, p, item } => {
                    let next = self.must_match(p);
                    let item = self.item(item, p - 1);
                    if self.src.get(s).is_some_and(|&c| self.matches(item, c)) {
                        if let Some(at) = self.first_match(s + 1, item, next) {
                            if let Some(Choice::More { s, .. }) = self.caps.choices.last_mut() {
                                *s = at;
                            }
                            return Some((at, p));
                        }
                    }
                }
                Choice::Opened => self.caps.level -= 1,
                Choice::Closed(i) => self.caps.caps[i].1 = Extent::Open,
            }
            self.caps.choices.pop();
        }
        None
    }

    /// How many bytes from `s` on match `item`.
    fn run(&self, s: usize, item: Item) -> usize {
        let rest = &self.src[s..];
        match item {
            Item::Any => None,
            Item::Lit(l) => rest.iter().position(|&c| c != l),
            Item::Class { mask, neg } => rest.iter().position(|&c| self.chars.is(c, mask) == neg),
            Item::Set { p, close } => rest.iter().position(|&c| !self.in_set(c, p, close)),
        }
        .unwrap_or(rest.len())
    }

    /// The last position from `from` to `to` where `next` matches, if the pattern goes on with
    /// an item that has to.
    fn last_match(&self, from: usize, to: usize, next: Option<Item>) -> Option<usize> {
        let Some(it) = next else {
            return Some(to);
        };
        (from..=to)
            .rev()
            .find(|&s| self.src.get(s).is_some_and(|&c| self.matches(it, c)))
    }

    /// The first position from `s` on where `next` matches, over bytes that match `item`.
    fn first_match(&self, mut s: usize, item: Item, next: Option<Item>) -> Option<usize> {
        let Some(it) = next else {
            return Some(s);
        };
        loop {
            let c = *self.src.get(s)?;
            if self.matches(it, c) {
                return Some(s);
            }
            if !self.matches(item, c) {
                return None;
            }
            s += 1;
        }
    }

    fn open_capture(&mut self, s: usize, position: bool) -> Res<()> {
        let level = self.caps.level;
        if level >= MAX_CAPTURES {
            return Err(PatternError::TooManyCaptures);
        }
        let ext = if position {
            Extent::Position
        } else {
            Extent::Open
        };
        self.caps.caps[level] = (s, ext);
        self.caps.level += 1;
        self.choose(Choice::Opened)
    }

    fn close_capture(&mut self, s: usize) -> Res<()> {
        let caps = &mut *self.caps;
        let Some(i) = (0..caps.level)
            .rev()
            .find(|&i| caps.caps[i].1 == Extent::Open)
        else {
            return Err(PatternError::InvalidPatternCapture);
        };
        caps.caps[i].1 = Extent::Len(s - caps.caps[i].0);
        self.choose(Choice::Closed(i))
    }

    fn back_reference(&self, s: usize, digit: u8) -> Res<Option<usize>> {
        let n = (digit - b'0') as usize;
        let bad = PatternError::InvalidCaptureIndex(n);
        let i = n.checked_sub(1).ok_or(bad)?;
        if i >= self.caps.level {
            return Err(bad);
        }
        let (at, ext) = self.caps.caps[i];
        let len = match ext {
            Extent::Open => return Err(bad),
            // A position has no text, and never matches as a reference.
            Extent::Position => return Ok(None),
            Extent::Len(n) => n,
        };
        let text = &self.src[at..at + len];
        Ok(self.src[s..].starts_with(text).then_some(s + len))
    }

    /// `%bxy` at subject `s`, with `x` at pattern byte `p`.
    fn balance(&self, s: usize, p: usize) -> Res<Option<usize>> {
        let (Some(&open), Some(&close)) = (self.pat.get(p), self.pat.get(p + 1)) else {
            return Err(PatternError::MissingBalanceArgs);
        };
        if self.src.get(s) != Some(&open) {
            return Ok(None);
        }
        let mut depth = 1usize;
        for (i, &c) in self.src.iter().enumerate().skip(s + 1) {
            if c == close {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(i + 1));
                }
            } else if c == open {
                depth += 1;
            }
        }
        Ok(None)
    }

    /// The pattern byte just past the single-character class at `p`.
    fn item_end(&self, p: usize) -> Res<usize> {
        let pat = self.pat;
        match pat[p] {
            b'%' => {
                if p + 1 >= pat.len() {
                    return Err(PatternError::EndsWithPercent);
                }
                Ok(p + 2)
            }
            b'[' => {
                let mut q = p + 1;
                if pat.get(q) == Some(&b'^') {
                    q += 1;
                }
                // The first member is taken literally, even if it is `]`.
                loop {
                    let Some(&c) = pat.get(q) else {
                        return Err(PatternError::MissingBracket);
                    };
                    q += 1;
                    if c == b'%' {
                        if q >= pat.len() {
                            return Err(PatternError::MissingBracket);
                        }
                        q += 1;
                    }
                    match pat.get(q) {
                        Some(b']') => return Ok(q + 1),
                        Some(_) => {}
                        None => return Err(PatternError::MissingBracket),
                    }
                }
            }
            _ => Ok(p + 1),
        }
    }

    /// The class `pat[p..end]`, decoded.
    #[inline]
    fn item(&self, p: usize, end: usize) -> Item {
        match self.pat[p] {
            b'.' => Item::Any,
            b'%' => {
                let cl = self.pat[p + 1];
                match class_mask(cl) {
                    Some(mask) => Item::Class {
                        mask,
                        neg: cl.is_ascii_uppercase(),
                    },
                    None => Item::Lit(cl),
                }
            }
            b'[' => Item::Set { p, close: end - 1 },
            l => Item::Lit(l),
        }
    }

    /// Whether `c` matches a decoded class.
    #[inline]
    fn matches(&self, it: Item, c: u8) -> bool {
        match it {
            Item::Any => true,
            Item::Lit(l) => l == c,
            Item::Class { mask, neg } => self.chars.is(c, mask) != neg,
            Item::Set { p, close } => self.in_set(c, p, close),
        }
    }

    /// Whether `c` matches the class `pat[p..end]`.
    fn single(&self, c: u8, p: usize, end: usize) -> bool {
        match self.pat[p] {
            b'.' => true,
            b'%' => class(self.chars, c, self.pat[p + 1]),
            b'[' => self.in_set(c, p, end - 1),
            l => l == c,
        }
    }

    /// Whether `c` is in the set from `[` at `p` to `]` at `close`.
    fn in_set(&self, c: u8, p: usize, close: usize) -> bool {
        let pat = self.pat;
        let mut q = p + 1;
        let negate = pat[q] == b'^';
        if negate {
            q += 1;
        }
        while q < close {
            // A `%` escapes the next byte even when that is the closing
            // `]` (after a range ending in an escaped `%`, as in `[ -%%]`).
            if pat[q] == b'%' {
                if class(self.chars, c, pat[q + 1]) {
                    return !negate;
                }
                q += 2;
            } else if pat[q + 1] == b'-' && q + 2 < close {
                if pat[q] <= c && c <= pat[q + 2] {
                    return !negate;
                }
                q += 3;
            } else {
                if pat[q] == c {
                    return !negate;
                }
                q += 1;
            }
        }
        negate
    }
}

/// The [`class`] bit of class letter `cl` (either case), if it is one.
#[inline]
fn class_mask(cl: u8) -> Option<u16> {
    match class::of_letter(cl.to_ascii_lowercase()) {
        0 => None,
        m => Some(m),
    }
}

/// `%x` classes, in the locale of `chars`. Upper case complements;
/// anything else is the literal character.
fn class(chars: &CharTables, c: u8, cl: u8) -> bool {
    match class_mask(cl) {
        Some(mask) => chars.is(c, mask) != cl.is_ascii_uppercase(),
        None => cl == c,
    }
}

/// One search: the first match of `pat` in `src` at or after `init`
/// (0-based), honoring a leading `^`. Returns the match span; the captures
/// are left in `caps`.
pub(crate) fn search(
    src: &[u8],
    pat: &[u8],
    chars: &CharTables,
    init: usize,
    caps: &mut Captures,
) -> Res<Option<(usize, usize)>> {
    let anchored = pat.first() == Some(&b'^');
    Matcher::new(src, pat, chars, caps).find_from(init, usize::from(anchored), anchored, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(s: &str, p: &str) -> Res<Option<(usize, usize)>> {
        let mut caps = Captures::new();
        Ok(
            search(s.as_bytes(), p.as_bytes(), &CharTables::c(), 0, &mut caps)?
                .map(|(a, b)| (a + 1, b)),
        )
    }

    fn cap(s: &str, p: &str) -> Vec<String> {
        let mut m = Captures::new();
        let (a, b) = search(s.as_bytes(), p.as_bytes(), &CharTables::c(), 0, &mut m)
            .unwrap()
            .unwrap();
        (0..m.nresults())
            .map(|i| match m.capture(i, a, b).unwrap() {
                Capture::Span(x, y) => s[x..y].to_string(),
                Capture::Position(x) => (x + 1).to_string(),
            })
            .collect()
    }

    #[test]
    fn basics() {
        assert_eq!(find("hello", "l+"), Ok(Some((3, 4))));
        assert_eq!(find("hello", "^h"), Ok(Some((1, 1))));
        assert_eq!(find("hello", "^e"), Ok(None));
        assert_eq!(find("hello", "o$"), Ok(Some((5, 5))));
        assert_eq!(find("a$c", "$c"), Ok(Some((2, 3))));
        assert_eq!(find("aaab", "a-b"), Ok(Some((1, 4))));
        assert_eq!(find("x]", "[]]"), Ok(Some((2, 2))));
        assert_eq!(find("THE (quick) fox", "%((%a+)%)"), Ok(Some((5, 11))));
        assert_eq!(find("aba", "%f[%z]"), Ok(Some((4, 3))));
        assert_eq!(find("a", "%f[^%l]"), Ok(Some((2, 1))));
        assert_eq!(find("  (a(b)c)", "%b()"), Ok(Some((3, 9))));
        assert_eq!(find("aa", "()%1"), Ok(None));
        // A `%` right before the closing `]` escapes it, as in lua5.5.
        assert_eq!(find("B.]ab1 ", "[ -%%]"), Ok(Some((3, 3))));
    }

    /// Start positions and backtracking steps the matcher skips because
    /// they can't match must not change any result.
    #[test]
    fn skipped_starts() {
        assert_eq!(find("xxaab", "a+b"), Ok(Some((3, 5))));
        assert_eq!(find("aaac aab", "a*b"), Ok(Some((6, 8))));
        assert_eq!(find("aaac", "a*b"), Ok(None));
        assert_eq!(find("aaa", "a-$"), Ok(Some((1, 3))));
        assert_eq!(find("baaab", "a-b"), Ok(Some((1, 1))));
        assert_eq!(find("caaab", "a-b"), Ok(Some((2, 5))));
        assert_eq!(find("ab12cd345", "%d+%a"), Ok(Some((3, 5))));
        assert_eq!(find("ab12cd345", "[%d]+$"), Ok(Some((7, 9))));
        assert_eq!(find("aab", "%a*b"), Ok(Some((1, 3))));
        assert_eq!(find("zzz", ".-x"), Ok(None));
        assert_eq!(find("ccc", "c*"), Ok(Some((1, 3))));
        assert_eq!(find("", "x*"), Ok(Some((1, 0))));
        assert_eq!(find("", "x+"), Ok(None));
        let deep = "a?".repeat(199);
        assert_eq!(find(&"a".repeat(199), &deep), Ok(Some((1, 199))));
        let deep = "a?".repeat(200);
        assert_eq!(find(&"a".repeat(200), &deep), Err(PatternError::TooComplex));
    }

    /// A match goes back through its choices without using the native stack,
    /// so the most complex pattern allowed needs no more than a simple one.
    #[test]
    fn choices_take_no_native_stack() {
        std::thread::Builder::new()
            .stack_size(48 << 10)
            .spawn(|| {
                let text = "a".repeat(198);
                let optional = "a?".repeat(198) + "b";
                assert_eq!(find(&(text.clone() + "b"), &optional), Ok(Some((1, 199))));
                let lazy = ".-".repeat(198) + "$";
                assert_eq!(find(&text, &lazy), Ok(Some((1, 198))));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    /// Going back past a capture's `(` or `)` undoes it.
    #[test]
    fn backing_up_undoes_captures() {
        assert_eq!(cap("aab", "(a*)ab"), ["a"]);
        assert_eq!(cap("aXaXb", "(.*)X(.-)b"), ["aXa", ""]);
        assert_eq!(cap("abab!", "(a?)(b-)(a*)b!"), ["a", "b", "a"]);
        assert_eq!(cap("xaay", "x(a-)(a?)y"), ["a", "a"]);
        assert_eq!(cap("aaa", "(a-)%1a$"), ["a"]);
    }

    #[test]
    fn captures() {
        assert_eq!(cap("hello world", "(h)(e)(l)"), ["h", "e", "l"]);
        assert_eq!(cap("  x", "()x"), ["3"]);
        assert_eq!(cap("key = value", "(%w+)%s*=%s*(%w+)"), ["key", "value"]);
        assert_eq!(cap("xyzzy", "(z)%1"), ["z"]);
    }

    #[test]
    fn errors() {
        assert_eq!(find("a", "%"), Err(PatternError::EndsWithPercent));
        assert_eq!(find("a", "[a"), Err(PatternError::MissingBracket));
        assert_eq!(find("a", "[]"), Err(PatternError::MissingBracket));
        assert_eq!(find("a", "[^]"), Err(PatternError::MissingBracket));
        assert_eq!(find("a", "[a%"), Err(PatternError::MissingBracket));
        assert_eq!(find("a", "%f"), Err(PatternError::MissingFrontierBracket));
        let mut m = Captures::new();
        let (a, b) = search(b"a", b"(()", &CharTables::c(), 0, &mut m)
            .unwrap()
            .unwrap();
        assert_eq!(m.capture(0, a, b), Err(PatternError::UnfinishedCapture));
        assert_eq!(find("a", ".)"), Err(PatternError::InvalidPatternCapture));
        assert_eq!(find("a", "%1"), Err(PatternError::InvalidCaptureIndex(1)));
        assert_eq!(find("a", "%b"), Err(PatternError::MissingBalanceArgs));
        let deep = |n: usize| find(&"a".repeat(n), &"a?".repeat(n));
        assert_eq!(deep(199), Ok(Some((1, 199))));
        assert_eq!(deep(200), Err(PatternError::TooComplex));
    }
}
