//! The `std.json` module: JSON text to and from values, over
//! `serde_json` (ADR-12).
//!
//! Reached as `require "std.json"` (`use std::json;`), never as a
//! global, so programs that bring their own `json` module keep it.
//!
//! - `encode(value [, options])` gives the JSON text, raising an error for
//!   anything JSON can't hold. `options.pretty` indents by two spaces;
//!   `options.sort_keys` writes object keys in byte order.
//! - `decode(text)` gives the value, or `nil` and a message.
//! - `null` stands for JSON's `null`, so it survives inside tables.
//! - `object([t])` and `array([t])` mark a table (a new one without `t`)
//!   to encode as an object or an array whatever its keys, which matters
//!   for empty tables. Decoding marks empty objects, so they round-trip.
//!
//! A table encodes as an array when its keys are exactly `1..n`, and
//! otherwise as an object, whose keys must be strings or numbers. Integers
//! and floats keep their subtype both ways (`1` and `1.0`). A metatable's
//! `__tojson` metamethod gives the value to write instead (tables and
//! userdata; a table it gives must be marked with `json.array` or
//! `json.object`, or have a `__tojson` of its own), and a `__jsontype` field (`"object"`, `"array"` or `"null"`) overrides the
//! shape, as the markers and `null` use.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use orbit::stack::{
    Any, Native, Raised, Return, Stack, StackExt, StackResult, Status, TableArg, Type, field_name,
    upvalue_index,
};
use orbit::{Chunk, Language, OrbitString, native};

/// The upvalues the module's functions share.
const NULL: i32 = upvalue_index(1);
const OBJECT_META: i32 = upvalue_index(2);
const ARRAY_META: i32 = upvalue_index(3);
const NUMBER_META: i32 = upvalue_index(4);
/// OrbitScript's casts, `[1]` to `[4]`: `as int`, `as float`, `as string`, `as bool`.
const CASTS: i32 = upvalue_index(5);
/// How many upvalues each function has.
const UPVALUES: i32 = 5;

/// The casts, as OrbitScript runs them, so `json.int(x)` and `x as int` can't
/// disagree (runtime-as R7).
const CASTS_SOURCE: &[u8] =
    b"return (|v| v as int, |v| v as float, |v| v as string, |v| v as bool);";

/// Push the module's table.
pub(crate) fn open(s: &mut Stack<'_>) -> StackResult<()> {
    // The shared upvalues: null, then the object and array markers.
    s.create_table(0, 0);
    s.create_table(0, 3);
    s.raw_put(-1, b"__jsontype", "null")?;
    s.raw_put_native::<null_to_string>(-1)?;
    s.raw_put_native::<null_new_index>(-1)?;
    s.set_metatable(-2)?;
    for shape in ["object", "array"] {
        s.create_table(0, 1);
        s.raw_put(-1, b"__jsontype", shape)?;
    }
    s.create_table(0, 2);
    s.raw_put(-1, b"__jsontype", "number")?;
    s.raw_put_native::<number_to_string>(-1)?;
    // Filled on first use: compiling them costs more than the rest of the
    // module's setup.
    s.create_table(4, 0);
    let ups = s.top() - (UPVALUES - 1);
    s.create_table(0, 6);
    let lib = s.top();
    s.raw_put(lib, b"null", Any(ups))?;
    put_closure::<encode>(s, lib, ups)?;
    put_closure::<decode>(s, lib, ups)?;
    put_closure::<mark_object>(s, lib, ups)?;
    put_closure::<mark_array>(s, lib, ups)?;
    put_closure::<number>(s, lib, ups)?;
    put_closure::<to_int>(s, lib, ups)?;
    put_closure::<to_float>(s, lib, ups)?;
    put_closure::<to_string>(s, lib, ups)?;
    put_closure::<to_bool>(s, lib, ups)?;
    // Leave only the module.
    s.rotate(ups, 1)?;
    s.set_top(ups)
}

/// Native `N`, as a closure over the upvalues starting at `ups`, in `lib`
/// under its field name.
fn put_closure<N: Native>(s: &mut Stack<'_>, lib: i32, ups: i32) -> StackResult<()> {
    for i in 0..UPVALUES {
        s.push_copy(ups + i);
    }
    s.push_native_closure::<N>(UPVALUES as usize, 0)?;
    s.raw_set_field(lib, field_name(N::NAME))
}

#[native(name = "json.null.__tostring")]
fn null_to_string() -> &'static str {
    "null"
}

#[native(name = "json.null.__newindex")]
fn null_new_index() -> Result<(), &'static str> {
    Err("json.null is read-only")
}

#[native(name = "json.object")]
fn mark_object(s: &mut Stack<'_>, t: Option<TableArg>) -> StackResult<Return> {
    mark(s, t, OBJECT_META)
}

/// `json.array([t [, n]])`: with `n`, the array has length `n` and its
/// missing elements are written as `null`.
#[native(name = "json.array")]
fn mark_array(s: &mut Stack<'_>, t: Option<TableArg>, n: Option<i64>) -> StackResult<Return> {
    let Some(n) = n else {
        return mark(s, t, ARRAY_META);
    };
    if n < 0 {
        return Err(s.arg_error(2, "length must not be negative"));
    }
    match t {
        None => {
            s.set_top(0)?;
            s.create_table(0, 0);
        }
        Some(_) => {
            s.set_top(1)?;
            if s.get_metatable(1) {
                s.raw_get_field(-1, b"__jsontype")?;
                if s.string_at(-1).as_deref() != Some(b"array") {
                    return Err(s.arg_error(
                        1,
                        "table already has a metatable (set its __jsontype field instead)",
                    ));
                }
                s.set_top(1)?;
            }
        }
    }
    mark_length(s, n)?;
    Ok(Return::values(1))
}

/// Mark the table on top as an array of length `n`, with a metatable of its own.
fn mark_length(s: &mut Stack<'_>, n: i64) -> StackResult<()> {
    s.create_table(0, 2);
    s.push_bytes(b"array");
    s.raw_set_field(-2, b"__jsontype")?;
    s.push_integer(n);
    s.raw_set_field(-2, b"__jsonlength")?;
    s.set_metatable(-2)
}

/// `json.number(numeral)`: a number written exactly as `numeral`, for values
/// a Lua number can't hold (20-digit IDs, decimal amounts).
#[native(name = "json.number")]
fn number(s: &mut Stack<'_>, text: OrbitString) -> StackResult<Return> {
    if !is_numeral(&text) {
        return Err(s.arg_error(1, "not a JSON number"));
    }
    s.create_table(1, 0);
    s.push_bytes(&text);
    s.raw_set_index(-2, 1)?;
    s.push_copy(NUMBER_META);
    s.set_metatable(-2)?;
    Ok(Return::values(1))
}

// The scalar conversions give plain values: Lua's own types already decide
// each scalar's JSON type, so `json.int(x)` and `x as int` encode the same
// way. They run OrbitScript's own casts.

/// `json.int(v)` .. `json.bool(v)`: `v as int` .. `v as bool`, with an
/// error naming the argument instead of a line of the casts' chunk.
fn cast(s: &mut Stack<'_>, which: i64) -> StackResult<Return> {
    s.set_top(1)?;
    s.raw_get_index(CASTS, which)?;
    if s.type_at(-1) == Type::Nil {
        s.set_top(1)?;
        let chunk = Chunk::new(CASTS_SOURCE)
            .name("=std.json")
            .language(Language::OrbitScript);
        if s.load_chunk(&chunk, 0) != Status::Ok {
            return Err(s.error("std.json: compiling its casts failed"));
        }
        s.call(0, 4)?;
        for i in (1..=4).rev() {
            s.raw_set_index(CASTS, i)?;
        }
        s.raw_get_index(CASTS, which)?;
    }
    s.push_copy(1);
    if s.pcall(1, 1, 0)? == Status::Ok {
        return Ok(Return::values(1));
    }
    let message = s.string_at(-1).unwrap_or_default();
    let message = OrbitString::from(message.strip_prefix(b"std.json:1: ").unwrap_or(&message));
    Err(s.arg_error(1, &message))
}

#[native(name = "json.int")]
fn to_int(s: &mut Stack<'_>, _: Any) -> StackResult<Return> {
    cast(s, 1)
}

#[native(name = "json.float")]
fn to_float(s: &mut Stack<'_>, _: Any) -> StackResult<Return> {
    cast(s, 2)
}

#[native(name = "json.string")]
fn to_string(s: &mut Stack<'_>, _: Any) -> StackResult<Return> {
    cast(s, 3)
}

#[native(name = "json.bool")]
fn to_bool(s: &mut Stack<'_>, _: Any) -> StackResult<Return> {
    cast(s, 4)
}

#[native(name = "json.number.__tostring")]
fn number_to_string(s: &mut Stack<'_>) -> StackResult<Return> {
    s.raw_get_index(1, 1)?;
    Ok(Return::values(1))
}

/// Whether `text` is exactly one JSON number: `-? int frac? exp?`.
fn is_numeral(text: &[u8]) -> bool {
    let mut i = 0;
    let digits = |i: &mut usize| {
        let start = *i;
        while text.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i > start
    };
    if text.get(i) == Some(&b'-') {
        i += 1;
    }
    match text.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            digits(&mut i);
        }
        _ => return false,
    }
    if text.get(i) == Some(&b'.') {
        i += 1;
        if !digits(&mut i) {
            return false;
        }
    }
    if matches!(text.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(text.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !digits(&mut i) {
            return false;
        }
    }
    i == text.len()
}

/// Give the table argument `t` (or a new table) the marker metatable `meta`.
fn mark(s: &mut Stack<'_>, t: Option<TableArg>, meta: i32) -> StackResult<Return> {
    match t {
        None => {
            s.set_top(0)?;
            s.create_table(0, 0);
        }
        Some(_) => {
            s.set_top(1)?;
            if s.get_metatable(1) {
                if s.raw_equal(-1, meta) {
                    s.set_top(1)?;
                    return Ok(Return::values(1));
                }
                return Err(s.arg_error(
                    1,
                    "table already has a metatable (set its __jsontype field instead)",
                ));
            }
        }
    }
    s.push_copy(meta);
    s.set_metatable(1)?;
    Ok(Return::values(1))
}

// ---- encoding -------------------------------------------------------------------------------

#[native(name = "json.encode")]
fn encode(s: &mut Stack<'_>, _: Any, options: Option<TableArg>) -> StackResult<OrbitString> {
    let mut e = Encoder {
        out: Vec::new(),
        pretty: false,
        sort_keys: false,
        open: Vec::new(),
        deep: BTreeSet::new(),
        pending: None,
    };
    if let Some(TableArg(o)) = options {
        s.raw_get_field(o, b"pretty")?;
        e.pretty = s.to_boolean(-1);
        s.raw_get_field(o, b"sort_keys")?;
        e.sort_keys = s.to_boolean(-1);
    }
    s.set_top(1)?;
    match e.run(s) {
        Ok(()) => Ok(e.out.into()),
        Err(Fail::Raised(r)) => Err(r),
        Err(Fail::Bad(message)) => {
            let at: String = e.open.iter().map(Open::segment).collect();
            let message = if at.is_empty() {
                message
            } else {
                format!("{message} at value{at}")
            };
            Err(s.error(&message))
        }
    }
}

/// Why encoding stopped.
enum Fail {
    /// A stack operation raised (out of memory).
    Raised(Raised),
    /// The value has no JSON form.
    Bad(String),
}

impl From<Raised> for Fail {
    fn from(r: Raised) -> Fail {
        Fail::Raised(r)
    }
}

fn bad(message: impl Into<String>) -> Fail {
    Fail::Bad(message.into())
}

/// The shape a metatable asks for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Any,
    Object,
    /// With the length `json.array(t, n)` gave, if any.
    Array(Option<i64>),
    Null,
    /// `json.number`: the numeral in `[1]`.
    Number,
}

struct Encoder {
    out: Vec<u8>,
    pretty: bool,
    sort_keys: bool,
    /// The values being written, outermost first.
    open: Vec<Open>,
    /// The identities of the ones deeper than [`SHALLOW`], to refuse cycles without looking at
    /// each.
    deep: BTreeSet<u64>,
    /// What a hook gave, to be written next.
    pending: Option<i32>,
}

const SHALLOW: usize = 32;

/// A table being written, or a value whose `__tojson` result is.
struct Open {
    id: u64,
    /// The table's index in the window.
    at: i32,
    parts: Parts,
}

/// What is being written of an open value.
enum Parts {
    /// Element `i` of `length`.
    Array { i: i64, length: i64 },
    /// The member `key`, with its key below it in the window.
    Object { key: String, first: bool },
    /// Member `i` of `order`: their keys as written and where they are in the window.
    Sorted { order: Vec<(String, i32)>, i: usize },
    /// The value the hook gave, in a window that ends at `base` without it.
    Hook { base: i32 },
}

impl Open {
    /// Where the part being written is, for a message.
    fn segment(&self) -> String {
        match &self.parts {
            Parts::Array { i, .. } => format!("[{i}]"),
            Parts::Object { key, .. } => segment(key),
            Parts::Sorted { order, i } => segment(&order[*i].0),
            Parts::Hook { .. } => String::new(),
        }
    }
}

impl Encoder {
    /// Write the value at index 1. The values around the one being written wait in `open`, so
    /// how deep they nest is limited by memory and not by the native stack.
    fn run(&mut self, s: &mut Stack<'_>) -> Result<(), Fail> {
        self.value(s, 1)?;
        while !self.open.is_empty() {
            match self.pending.take() {
                Some(given) => self.value(s, given)?,
                None => self.next_part(s)?,
            }
        }
        Ok(())
    }

    /// Open the value at `at`, unless it already is.
    fn enter(&mut self, s: &Stack<'_>, at: i32, parts: Parts) -> Result<(), Fail> {
        let id = s.identity(at).expect("a table or userdata has an identity");
        let shallow = &self.open[..self.open.len().min(SHALLOW)];
        if shallow.iter().any(|o| o.id == id) || self.deep.contains(&id) {
            return Err(bad("cannot encode a table that contains itself"));
        }
        if self.open.len() >= SHALLOW {
            self.deep.insert(id);
        }
        self.open.push(Open { id, at, parts });
        Ok(())
    }

    /// Close the innermost open value.
    fn leave(&mut self) {
        if let Some(open) = self.open.pop() {
            if self.open.len() >= SHALLOW {
                self.deep.remove(&open.id);
            }
        }
    }

    /// Go on with the innermost open value, whose last part has been written: write its next
    /// part, or its end.
    fn next_part(&mut self, s: &mut Stack<'_>) -> Result<(), Fail> {
        let depth = self.open.len();
        let open = self.open.last_mut().expect("an open value");
        let t = open.at;
        match &mut open.parts {
            Parts::Hook { base } => {
                let base = *base;
                self.leave();
                s.set_top(base)?;
            }
            Parts::Array { i, length } => {
                if *i > 0 {
                    s.set_top(-2)?;
                }
                if *i == *length {
                    let empty = *length == 0;
                    self.close(depth, empty, b']');
                    self.leave();
                    return Ok(());
                }
                *i += 1;
                let i = *i;
                self.separator(depth, i == 1);
                s.raw_get_index(t, i)?;
                self.value(s, s.top())?;
            }
            &mut Parts::Object { first, .. } => {
                // Above the table: `nil` at first, then the last member's key and value.
                if !first {
                    s.set_top(-2)?;
                }
                if !s.next(t)? {
                    self.close(depth, first, b'}');
                    self.leave();
                    return Ok(());
                }
                let key = key_text(s, s.top() - 1)?;
                self.key(&key, depth, first)?;
                if let Some(open) = self.open.last_mut() {
                    open.parts = Parts::Object { key, first: false };
                }
                self.value(s, s.top())?;
            }
            Parts::Sorted { order, i } => {
                let first = *i == usize::MAX;
                *i = i.wrapping_add(1);
                if !first {
                    s.set_top(-2)?;
                }
                let Some((key, at)) = order.get_mut(*i) else {
                    let empty = order.is_empty();
                    self.close(depth, empty, b'}');
                    self.leave();
                    return Ok(s.set_top(t)?);
                };
                let (key, at) = (std::mem::take(key), *at);
                self.key(&key, depth, first)?;
                if let Some(Open {
                    parts: Parts::Sorted { order, i },
                    ..
                }) = self.open.last_mut()
                {
                    order[*i].0 = key;
                }
                s.push_copy(at);
                s.raw_get(t)?;
                self.value(s, s.top())?;
            }
        }
        Ok(())
    }

    /// Write the key of an object's member.
    fn key(&mut self, key: &str, depth: usize, first: bool) -> Result<(), Fail> {
        self.separator(depth, first);
        write_string(&mut self.out, key.as_bytes())?;
        self.out
            .extend_from_slice(if self.pretty { b": " } else { b":" });
        Ok(())
    }

    /// Write the value at absolute index `idx`, or open it.
    fn value(&mut self, s: &mut Stack<'_>, idx: i32) -> Result<(), Fail> {
        match s.type_at(idx) {
            Type::None | Type::Nil => self.out.extend_from_slice(b"null"),
            Type::Boolean => {
                let b = s.to_boolean(idx);
                self.out
                    .extend_from_slice(if b { b"true" } else { b"false" });
            }
            Type::Number => {
                if s.is_integer(idx) {
                    let n = s.to_integer(idx).expect("an integer");
                    let _ = write_int(&mut self.out, n);
                } else {
                    let f = s.to_number(idx).expect("a number");
                    self.float(f)?;
                }
            }
            Type::String => {
                let bytes = s.string_at(idx).expect("a string");
                write_string(&mut self.out, &bytes)?;
            }
            Type::Table => {
                if !self.hook(s, idx)? {
                    self.table(s, idx)?;
                }
            }
            Type::Userdata if self.hook(s, idx)? => {}
            t => return Err(bad(format!("cannot encode a {}", t.name()))),
        }
        Ok(())
    }

    /// Write what the `__tojson` metamethod of the value at `idx` gives, if it has
    /// one; false if it hasn't.
    fn hook(&mut self, s: &mut Stack<'_>, idx: i32) -> Result<bool, Fail> {
        if !s.get_metatable(idx) {
            return Ok(false);
        }
        let base = s.top() - 1;
        s.raw_get_field(-1, b"__tojson")?;
        if s.type_at(-1) != Type::Function {
            s.set_top(base)?;
            return Ok(false);
        }
        // The value stays open while its replacement is written, so a hook that
        // gives back the value itself, or a table holding it, is a cycle.
        self.enter(s, idx, Parts::Hook { base })?;
        s.push_copy(idx);
        s.call(1, 1)?;
        // A table must say its shape, so the hook reads as what it writes.
        if s.type_at(-1) == Type::Table && shape(s, -1)? == Shape::Any && !has_hook(s, -1)? {
            return Err(bad(
                "__tojson returned a table that is not json.array(...) or json.object(...)",
            ));
        }
        self.pending = Some(s.top());
        Ok(true)
    }

    fn float(&mut self, f: f64) -> Result<(), Fail> {
        if !f.is_finite() {
            return Err(bad(format!("cannot encode {}", float_name(f))));
        }
        // serde_json writes the shortest form that reads back the same,
        // always with a `.` or an exponent, so `1.0` stays a float.
        serde_json::to_writer(&mut self.out, &f).expect("writing to a Vec");
        Ok(())
    }

    fn table(&mut self, s: &mut Stack<'_>, t: i32) -> Result<(), Fail> {
        let shape = shape(s, t)?;
        match shape {
            Shape::Null => {
                self.out.extend_from_slice(b"null");
                return Ok(());
            }
            Shape::Number => {
                s.raw_get_index(t, 1)?;
                match s.string_at(-1) {
                    Some(n) if is_numeral(&n) => self.out.extend_from_slice(&n),
                    _ => return Err(bad("cannot encode a json.number that holds no numeral")),
                }
                s.set_top(-2)?;
                return Ok(());
            }
            _ => {}
        }
        // Count the keys and see whether they are all positive integers.
        let (mut count, mut max, mut sequence) = (0_i64, 0_i64, true);
        s.push_nil();
        while s.next(t)? {
            count += 1;
            match s.to_integer(-2) {
                Some(k) if s.is_integer(-2) && k > 0 => max = max.max(k),
                _ => sequence = false,
            }
            s.set_top(-2)?;
        }
        // A marked array may have holes, written as `null`, up to its length.
        let length = match shape {
            Shape::Array(_) if !sequence => {
                return Err(bad(
                    "cannot encode a table marked as an array whose keys aren't positive integers",
                ));
            }
            Shape::Array(Some(n)) if max > n => {
                return Err(bad(format!(
                    "cannot encode an array of length {n} with an element at [{max}]"
                )));
            }
            Shape::Array(n) => Some(n.unwrap_or(max)),
            Shape::Object => None,
            _ => (sequence && max == count).then_some(count),
        };
        if let Some(length) = length {
            self.enter(s, t, Parts::Array { i: 0, length })?;
            self.out.push(b'[');
        } else {
            let parts = if self.sort_keys {
                Parts::Sorted {
                    order: Vec::new(),
                    i: usize::MAX,
                }
            } else {
                Parts::Object {
                    key: String::new(),
                    first: true,
                }
            };
            self.enter(s, t, parts)?;
            self.out.push(b'{');
            if self.sort_keys {
                let sorted = sorted_keys(s, t)?;
                if let Some(Open {
                    parts: Parts::Sorted { order, .. },
                    ..
                }) = self.open.last_mut()
                {
                    *order = sorted;
                }
            } else {
                s.push_nil();
            }
        }
        Ok(())
    }

    /// Before an element: a comma unless it's the first, then the newline
    /// and indent when pretty.
    fn separator(&mut self, depth: usize, first: bool) {
        if !first {
            self.out.push(b',');
        }
        if self.pretty {
            self.newline(depth);
        }
    }

    fn close(&mut self, depth: usize, empty: bool, bracket: u8) {
        if self.pretty && !empty {
            self.newline(depth - 1);
        }
        self.out.push(bracket);
    }

    fn newline(&mut self, depth: usize) {
        self.out.push(b'\n');
        self.out.resize(self.out.len() + 2 * depth, b' ');
    }
}

/// The keys of the table at `t` as written, in byte order, and the indices of copies of them,
/// which stay in the window.
fn sorted_keys(s: &mut Stack<'_>, t: i32) -> Result<Vec<(String, i32)>, Fail> {
    // The copies are below the key `next` uses.
    let first_key = s.top() + 1;
    s.push_nil();
    while s.next(t)? {
        s.set_top(-2)?;
        s.push_copy(-1);
    }
    let keys = s.top() - first_key + 1;
    let mut order = Vec::with_capacity(keys as usize);
    for k in first_key..first_key + keys {
        order.push((key_text(s, k)?, k));
    }
    order.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(order)
}

/// Whether the value at `idx` has a `__tojson` function of its own.
fn has_hook(s: &mut Stack<'_>, idx: i32) -> StackResult<bool> {
    if !s.get_metatable(idx) {
        return Ok(false);
    }
    s.raw_get_field(-1, b"__tojson")?;
    let hook = s.type_at(-1) == Type::Function;
    s.set_top(-3)?;
    Ok(hook)
}

/// The shape the metatable of the table at `t` asks for.
fn shape(s: &mut Stack<'_>, t: i32) -> StackResult<Shape> {
    if !s.get_metatable(t) {
        return Ok(Shape::Any);
    }
    s.raw_get_field(-1, b"__jsontype")?;
    let shape = match s.string_at(-1).as_deref() {
        Some(b"object") => Shape::Object,
        Some(b"array") => {
            s.raw_get_field(-2, b"__jsonlength")?;
            let n = s.is_integer(-1).then(|| s.to_integer(-1)).flatten();
            s.set_top(-2)?;
            Shape::Array(n.filter(|&n| n >= 0))
        }
        Some(b"null") => Shape::Null,
        Some(b"number") => Shape::Number,
        _ => Shape::Any,
    };
    s.set_top(-3)?;
    Ok(shape)
}

/// The object key the key at `k` becomes.
fn key_text(s: &mut Stack<'_>, k: i32) -> Result<String, Fail> {
    match s.type_at(k) {
        Type::String => {
            let bytes = s.string_at(k).expect("a string");
            match bytes.to_str() {
                Ok(text) => Ok(text.to_owned()),
                Err(_) => Err(bad("cannot encode a key that isn't valid UTF-8")),
            }
        }
        Type::Number if s.is_integer(k) => Ok(s.to_integer(k).expect("an integer").to_string()),
        Type::Number => {
            let f = s.to_number(k).expect("a number");
            if !f.is_finite() {
                return Err(bad(format!("cannot encode a key {}", float_name(f))));
            }
            Ok(serde_json::to_string(&f).expect("a finite float"))
        }
        t => Err(bad(format!("cannot encode a key of type {}", t.name()))),
    }
}

/// A path segment for key `text`: `.name` when it reads as a name.
fn segment(text: &str) -> String {
    let name = text
        .bytes()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
        && text.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if name {
        format!(".{text}")
    } else {
        let mut quoted = String::from("[");
        let _ = write!(quoted, "{text:?}");
        quoted.push(']');
        quoted
    }
}

fn float_name(f: f64) -> &'static str {
    if f.is_nan() {
        "NaN"
    } else if f > 0.0 {
        "inf"
    } else {
        "-inf"
    }
}

fn write_int(out: &mut Vec<u8>, n: i64) -> std::io::Result<()> {
    use std::io::Write as _;
    write!(out, "{n}")
}

fn write_string(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), Fail> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err(bad("cannot encode a string that isn't valid UTF-8"));
    };
    serde_json::to_writer(out, text).expect("writing to a Vec");
    Ok(())
}

// ---- decoding -------------------------------------------------------------------------------

#[native(name = "json.decode")]
fn decode(s: &mut Stack<'_>, text: OrbitString, options: Option<TableArg>) -> StackResult<Return> {
    let keep_null = match options {
        None => true,
        Some(TableArg(o)) => {
            s.raw_get_field(o, b"keep_null")?;
            s.type_at(-1) == Type::Nil || s.to_boolean(-1)
        }
    };
    s.set_top(1)?;
    let mut d = Decoder {
        text: &text,
        at: 0,
        keep_null,
        buf: Vec::new(),
    };
    match d.run(s) {
        Ok(()) => Ok(Return::values(1)),
        Err(Stop::Raised(r)) => Err(r),
        Err(Stop::Syntax(message)) => {
            let message = d.locate(message);
            s.set_top(1)?;
            s.push_nil();
            s.push_bytes(message.as_bytes());
            Ok(Return::values(2))
        }
    }
}

/// Why decoding stopped.
enum Stop {
    /// A stack operation raised (out of memory).
    Raised(Raised),
    /// The text isn't JSON, at the decoder's position.
    Syntax(&'static str),
}

impl From<Raised> for Stop {
    fn from(r: Raised) -> Stop {
        Stop::Raised(r)
    }
}

struct Decoder<'a> {
    text: &'a [u8],
    at: usize,
    /// JSON `null` is `json.null`; otherwise it is `nil`.
    keep_null: bool,
    /// A string's bytes, when it has escapes.
    buf: Vec<u8>,
}

/// An array or object whose table is in the window, below the value being read.
enum Container {
    Array { len: i64, holes: bool },
    Object { empty: bool },
}

impl Decoder<'_> {
    /// Push the value `text` holds. The containers around the one being read wait in a list, so
    /// how deep they nest is limited by memory and not by the native stack.
    fn run(&mut self, s: &mut Stack<'_>) -> Result<(), Stop> {
        let mut open: Vec<Container> = Vec::new();
        loop {
            // A value.
            match self.peek() {
                Some(b'[') => {
                    self.at += 1;
                    s.create_table(0, 0);
                    open.push(Container::Array {
                        len: 0,
                        holes: false,
                    });
                    if self.peek() != Some(b']') {
                        continue;
                    }
                }
                Some(b'{') => {
                    self.at += 1;
                    s.create_table(0, 0);
                    open.push(Container::Object { empty: true });
                    if self.peek() != Some(b'}') {
                        self.key(s)?;
                        continue;
                    }
                }
                Some(c) => {
                    self.scalar(s, c)?;
                    if self.stored(s, &mut open)? {
                        continue;
                    }
                }
                None => return Err(self.eof(&open)),
            }
            // What ends here.
            loop {
                let Some(last) = open.pop() else {
                    return match self.peek() {
                        None => Ok(()),
                        Some(_) => Err(self.fail("trailing characters")),
                    };
                };
                self.at += 1;
                match last {
                    Container::Array { len, holes: true } => mark_length(s, len)?,
                    Container::Object { empty: true } => {
                        // Mark it, so it encodes as `{}` again.
                        s.push_copy(OBJECT_META);
                        s.set_metatable(-2)?;
                    }
                    _ => {}
                }
                if self.stored(s, &mut open)? {
                    break;
                }
            }
        }
    }

    /// Put the value on top into the innermost container. True if another value follows there,
    /// false at the container's end.
    fn stored(&mut self, s: &mut Stack<'_>, open: &mut [Container]) -> Result<bool, Stop> {
        let Some(container) = open.last_mut() else {
            return Ok(false);
        };
        match container {
            Container::Array { len, holes } => {
                *len += 1;
                *holes |= s.type_at(-1) == Type::Nil;
                s.raw_set_index(-2, *len)?;
                match self.peek() {
                    Some(b',') => {
                        self.at += 1;
                        if self.peek() == Some(b']') {
                            return Err(self.fail("trailing comma"));
                        }
                        Ok(true)
                    }
                    Some(b']') => Ok(false),
                    Some(_) => Err(self.fail("expected `,` or `]`")),
                    None => Err(self.fail_end("EOF while parsing a list")),
                }
            }
            Container::Object { empty } => {
                *empty = false;
                s.raw_set(-3)?;
                match self.peek() {
                    Some(b',') => {
                        self.at += 1;
                        if self.peek() == Some(b'}') {
                            return Err(self.fail("trailing comma"));
                        }
                        self.key(s)?;
                        Ok(true)
                    }
                    Some(b'}') => Ok(false),
                    Some(_) => Err(self.fail("expected `,` or `}`")),
                    None => Err(self.fail_end("EOF while parsing an object")),
                }
            }
        }
    }

    /// An object's key and its `:`.
    fn key(&mut self, s: &mut Stack<'_>) -> Result<(), Stop> {
        match self.peek() {
            Some(b'"') => self.string(s)?,
            Some(_) => return Err(self.fail("key must be a string")),
            None => return Err(self.fail_end("EOF while parsing an object")),
        }
        match self.peek() {
            Some(b':') => self.at += 1,
            Some(_) => return Err(self.fail("expected `:`")),
            None => return Err(self.fail_end("EOF while parsing an object")),
        }
        Ok(())
    }

    /// The next byte that isn't white space.
    fn peek(&mut self) -> Option<u8> {
        loop {
            match self.text.get(self.at) {
                Some(b' ' | b'\n' | b'\t' | b'\r') => self.at += 1,
                other => return other.copied(),
            }
        }
    }

    /// An error at the current byte.
    fn fail(&mut self, message: &'static str) -> Stop {
        self.at += 1;
        Stop::Syntax(message)
    }

    /// An error at the end of the text.
    fn fail_end(&mut self, message: &'static str) -> Stop {
        self.at = self.text.len();
        Stop::Syntax(message)
    }

    fn eof(&mut self, open: &[Container]) -> Stop {
        self.fail_end(match open.last() {
            Some(Container::Array { len: 0, .. }) => "EOF while parsing a list",
            _ => "EOF while parsing a value",
        })
    }

    /// `message` with the line and column of the last byte read.
    fn locate(&self, message: &str) -> String {
        let before = &self.text[..self.at.min(self.text.len())];
        let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
        let column = before.iter().rev().take_while(|&&b| b != b'\n').count();
        format!("{message} at line {line} column {column}")
    }

    /// Push the scalar starting with `c`.
    fn scalar(&mut self, s: &mut Stack<'_>, c: u8) -> Result<(), Stop> {
        match c {
            b'"' => return self.string(s),
            b'-' | b'0'..=b'9' => return self.number(s),
            b'n' => {
                self.word(b"null")?;
                if self.keep_null {
                    s.push_copy(NULL);
                } else {
                    s.push_nil();
                }
            }
            b't' => {
                self.word(b"true")?;
                s.push_boolean(true);
            }
            b'f' => {
                self.word(b"false")?;
                s.push_boolean(false);
            }
            _ => return Err(self.fail("expected value")),
        }
        Ok(())
    }

    fn word(&mut self, word: &[u8]) -> Result<(), Stop> {
        for &b in word {
            match self.text.get(self.at) {
                Some(&c) if c == b => self.at += 1,
                Some(_) => return Err(self.fail("expected ident")),
                None => return Err(self.fail_end("EOF while parsing a value")),
            }
        }
        Ok(())
    }

    fn digits(&mut self) -> usize {
        let rest = &self.text[self.at..];
        let n = rest
            .iter()
            .position(|b| !b.is_ascii_digit())
            .unwrap_or(rest.len());
        self.at += n;
        n
    }

    fn some_digits(&mut self) -> Result<(), Stop> {
        if self.digits() > 0 {
            Ok(())
        } else if self.at == self.text.len() {
            Err(self.fail_end("EOF while parsing a value"))
        } else {
            Err(self.fail("invalid number"))
        }
    }

    fn number(&mut self, s: &mut Stack<'_>) -> Result<(), Stop> {
        let start = self.at;
        self.at += usize::from(self.text[start] == b'-');
        if self.text.get(self.at) == Some(&b'0') {
            self.at += 1;
            if self.text.get(self.at).is_some_and(u8::is_ascii_digit) {
                return Err(self.fail("invalid number"));
            }
        } else {
            self.some_digits()?;
        }
        let mut integer = true;
        if self.text.get(self.at) == Some(&b'.') {
            integer = false;
            self.at += 1;
            self.some_digits()?;
        }
        if let Some(b'e' | b'E') = self.text.get(self.at) {
            integer = false;
            self.at += 1;
            if let Some(b'+' | b'-') = self.text.get(self.at) {
                self.at += 1;
            }
            self.some_digits()?;
        }
        let text = std::str::from_utf8(&self.text[start..self.at]).expect("ASCII");
        if integer && text != "-0" {
            if let Ok(n) = text.parse() {
                s.push_integer(n);
                return Ok(());
            }
        }
        // Past the integers, the nearest float, as Lua reads such numerals.
        let f: f64 = text.parse().expect("a JSON number");
        if f.is_infinite() {
            return Err(Stop::Syntax("number out of range"));
        }
        s.push_number(f);
        Ok(())
    }

    /// Push the string whose opening quote is next.
    fn string(&mut self, s: &mut Stack<'_>) -> Result<(), Stop> {
        self.at += 1;
        let mut start = self.at;
        self.buf.clear();
        loop {
            let rest = &self.text[self.at..];
            let special = rest
                .iter()
                .position(|&b| b == b'"' || b == b'\\' || b < b' ');
            let Some(n) = special else {
                return Err(self.fail_end("EOF while parsing a string"));
            };
            self.at += n;
            let run = &self.text[start..self.at];
            match self.text[self.at] {
                b'"' => {
                    self.at += 1;
                    let bytes = if self.buf.is_empty() {
                        run
                    } else {
                        self.buf.extend_from_slice(run);
                        &self.buf
                    };
                    if !bytes.is_ascii() && std::str::from_utf8(bytes).is_err() {
                        return Err(Stop::Syntax("invalid unicode code point"));
                    }
                    s.push_bytes(bytes);
                    return Ok(());
                }
                b'\\' => {
                    self.buf.extend_from_slice(run);
                    self.at += 1;
                    self.escape()?;
                    start = self.at;
                }
                _ => {
                    return Err(self
                        .fail("control character (\\u0000-\\u001F) found while parsing a string"));
                }
            }
        }
    }

    /// The escape after a backslash, into `buf`.
    fn escape(&mut self) -> Result<(), Stop> {
        let Some(&c) = self.text.get(self.at) else {
            return Err(self.fail_end("EOF while parsing a string"));
        };
        self.at += 1;
        let byte = match c {
            b'"' | b'\\' | b'/' => c,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let mut code = self.hex4()?;
                if (0xDC00..0xE000).contains(&code) {
                    return Err(Stop::Syntax("lone leading surrogate in hex escape"));
                }
                if (0xD800..0xDC00).contains(&code) {
                    for want in *b"\\u" {
                        match self.text.get(self.at) {
                            Some(&c) if c == want => self.at += 1,
                            Some(_) => return Err(self.fail("unexpected end of hex escape")),
                            None => return Err(self.fail_end("EOF while parsing a string")),
                        }
                    }
                    let low = self.hex4()?;
                    if !(0xDC00..0xE000).contains(&low) {
                        return Err(Stop::Syntax("lone leading surrogate in hex escape"));
                    }
                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                }
                let c = char::from_u32(code).expect("a scalar value");
                let mut utf8 = [0; 4];
                self.buf
                    .extend_from_slice(c.encode_utf8(&mut utf8).as_bytes());
                return Ok(());
            }
            _ => return Err(Stop::Syntax("invalid escape")),
        };
        self.buf.push(byte);
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, Stop> {
        let Some(digits) = self.text.get(self.at..self.at + 4) else {
            return Err(self.fail_end("EOF while parsing a string"));
        };
        self.at += 4;
        let mut code = 0;
        for &d in digits {
            let Some(d) = (d as char).to_digit(16) else {
                return Err(Stop::Syntax("invalid escape"));
            };
            code = code * 16 + d;
        }
        Ok(code)
    }
}
