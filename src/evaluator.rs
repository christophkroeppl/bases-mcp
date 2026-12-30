//! Tree-walking evaluator.
//!
//! The semantics here are the part of this project most likely to drift from
//! Obsidian, so each non-obvious rule is commented with the reason. Several
//! encode documented behaviour that Obsidian's own runtime gets wrong
//! (obsidian-help #1095); those are flagged in `docs/divergences.md`.
//!
//! Evaluation is single-threaded and reference-counted. Nothing here allocates a
//! task, and no call into the vault is `async`: a `FileAccessors` closure is a
//! synchronous read of an already-loaded snapshot, so an expression is a pure
//! function of its context and can be tested without a vault at all.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{Datelike, Days, Months, NaiveDate};

use crate::ast::{BinOp, Node, NodeKind, UnaryOp};
use crate::depth::{Depth, EXPRESSION};
use crate::error::{BasesError, MissingThisContext, Result};
use crate::parser::parse;
use crate::stdlib::{MethodFn, ValueBudget, get_global, get_method, loose_equals};
use crate::value::{BasesDate, BasesValue, Duration, FileValue, compare};

/// The host note `this` binds to.
#[derive(Debug, Clone)]
pub struct ThisContext {
    pub file: Arc<FileValue>,
    pub note: Arc<BTreeMap<String, BasesValue>>,
}

/// Everything an expression can see.
#[derive(Clone)]
pub struct EvalContext {
    pub note: Arc<BTreeMap<String, BasesValue>>,
    pub file: Arc<FileValue>,
    /// Computed formula columns.
    pub formula: Arc<BTreeMap<String, BasesValue>>,
    /// The host note. `None` means no host was supplied, and any reference to
    /// `this` is then a hard error.
    pub this_value: Option<ThisContext>,
    /// Lambda parameters (`value`, `index`, `acc`).
    pub bindings: Option<BTreeMap<String, BasesValue>>,
    /// The instant `now()` answers and `today()` truncates.
    ///
    /// One per context, and the SAME value for every row of a query: the
    /// pipeline samples [`query_clock`] once and threads it through. It is
    /// deliberately NOT `file.mtime` — a note's modification time is a
    /// property of that note, and using it as the clock made `today()` mean
    /// "the day this note was last edited", which is not a rule Obsidian has.
    pub clock: BasesDate,
}

/// The wall clock a query runs against, sampled ONCE per query.
///
/// `today()` and `now()` are the wall clock in Obsidian, not the snapshot's
/// mtime. Sampling once and handing every row the same instant keeps the
/// property the clock is for: two rows of one view cannot disagree about
/// `now()`, and a query cannot straddle local midnight. Sampling per row would
/// let both happen; sampling per PROCESS (at vault load) would freeze `now()`
/// for a long-running server, which is a worse divergence than a moving clock.
///
/// A caller that needs a fixed clock — a test, or a recorder that serialises a
/// clock-dependent view — builds its [`EvalContext`] with a pinned value rather
/// than calling this.
pub fn query_clock() -> BasesDate {
    BasesDate::new(chrono::Local::now().fixed_offset(), false)
}

impl std::fmt::Debug for EvalContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalContext")
            .field("note", &self.note)
            .field("file", &self.file.path)
            .field("formula", &self.formula)
            .field("has_this", &self.this_value.is_some())
            .field("clock", &self.clock)
            .finish()
    }
}

impl EvalContext {
    /// A context for one note, running against `clock`.
    ///
    /// The clock is an argument rather than a default so a caller cannot build
    /// a context without deciding what time it is. A query passes the one
    /// instant it sampled for the whole view; anything else that evaluates an
    /// expression passes [`query_clock`] once at its own entry point.
    pub fn new(file: impl Into<Arc<FileValue>>, clock: BasesDate) -> Self {
        Self {
            note: Arc::new(BTreeMap::new()),
            file: file.into(),
            formula: Arc::new(BTreeMap::new()),
            this_value: None,
            bindings: None,
            clock,
        }
    }

    pub fn with_bindings(mut self, bindings: BTreeMap<String, BasesValue>) -> Self {
        self.bindings = Some(bindings);
        self
    }
}

pub fn evaluate(node: &Node, ctx: &EvalContext) -> Result<BasesValue> {
    evaluate_within(node, ctx, &Depth::new())
}

/// Evaluate a tree, spending nesting from a budget the caller supplies.
///
/// Split from [`evaluate`] so a lambda body can be walked with the budget its
/// call site already holds rather than a fresh one: a `filter` that runs its
/// body once per element would otherwise reset the counter on every element and
/// bound nothing at all.
fn evaluate_within(node: &Node, ctx: &EvalContext, depth: &Depth) -> Result<BasesValue> {
    // The parser's limit already bounds any tree `parse` produced, so this is
    // not load-bearing for expressions read out of a Base. It is here because
    // `Node` and `Node::new` are public: a caller can hand `evaluate` a tree no
    // parser built, and this is the only place that can notice.
    let _level = depth.enter(EXPRESSION)?;
    match &node.kind {
        NodeKind::Literal(l) => Ok(l.clone().into()),
        NodeKind::List(items) => {
            let mut out = Vec::with_capacity(items.len());
            // Spent as each element arrives: `[acc, acc, …]` in a `reduce` holds
            // that many copies before anything downstream could weigh them.
            let mut budget = ValueBudget::new("[]");
            for item in items {
                let value = evaluate_within(item, ctx, depth)?;
                budget.spend(&value)?;
                out.push(value);
            }
            Ok(BasesValue::List(out))
        }
        NodeKind::Identifier(name) => resolve_identifier(name, ctx),
        NodeKind::Unary { op, operand } => evaluate_unary(*op, operand, ctx, depth),
        NodeKind::Binary { op, left, right } => evaluate_binary(*op, left, right, ctx, depth),
        NodeKind::Call { callee, args } => evaluate_call(callee, args, ctx, depth),
        NodeKind::Member { object, property } => evaluate_member(object, property, ctx, depth),
        NodeKind::Index { object, index } => evaluate_index(object, index, ctx, depth),
    }
}

pub fn evaluate_expression(source: &str, ctx: &EvalContext) -> Result<BasesValue> {
    let ast = parse(source)?;
    // Pre-scan for `this`. Without this, a filter like
    // `project.contains(link(this.file.name))` would short-circuit on a missing
    // `project` and quietly evaluate to null -- exactly the silent empty result
    // this project exists to avoid.
    if ctx.this_value.is_none()
        && let Some(reference) = find_this_reference(&ast)
    {
        return Err(MissingThisContext { base: reference }.into());
    }
    evaluate(&ast, ctx)
}

/// The first `this` reference in the tree, as text, or `None`.
pub fn find_this_reference(node: &Node) -> Option<String> {
    match &node.kind {
        NodeKind::Identifier(name) => (name == "this").then(|| "this".to_string()),
        NodeKind::Member { object, property } => {
            if let NodeKind::Identifier(name) = &object.kind
                && name == "this"
            {
                return Some(format!("this.{property}"));
            }
            find_this_reference(object)
        }
        NodeKind::Binary { left, right, .. } => {
            find_this_reference(left).or_else(|| find_this_reference(right))
        }
        NodeKind::Unary { operand, .. } => find_this_reference(operand),
        NodeKind::Call { callee, args } => {
            find_this_reference(callee).or_else(|| args.iter().find_map(find_this_reference))
        }
        NodeKind::Index { object, index } => {
            find_this_reference(object).or_else(|| find_this_reference(index))
        }
        NodeKind::List(items) => items.iter().find_map(find_this_reference),
        NodeKind::Literal(_) => None,
    }
}

/// A bare identifier is a note property, so these must be excluded explicitly
/// or a filter would read them as frontmatter. Exported so filter inversion
/// excludes exactly the same names rather than keeping a second copy.
pub const RESERVED: [&str; 7] = ["this", "file", "note", "formula", "value", "index", "acc"];

fn resolve_identifier(name: &str, ctx: &EvalContext) -> Result<BasesValue> {
    if let Some(bindings) = &ctx.bindings
        && let Some(v) = bindings.get(name)
    {
        return Ok(v.clone());
    }

    // A dotted name routes to the right namespace. This happens here as well as
    // in `resolve_property_path` because a base may write `file.name` as a
    // single identifier when it is only ever used as a filter operand.
    if name.contains('.') {
        return resolve_property_path(name, ctx);
    }

    Ok(match name {
        "this" => {
            let tc = ctx.this_value.as_ref().ok_or_else(|| MissingThisContext {
                base: "this".into(),
            })?;
            BasesValue::File(Arc::new(this_as_file(tc)))
        }
        "file" => BasesValue::File(Arc::clone(&ctx.file)),
        "note" => namespace_map(&ctx.note),
        "formula" => namespace_map(&ctx.formula),
        // Bound only inside a lambda. Outside one they are simply absent, which
        // the `isEmpty()` semantics treat as an empty value rather than an error.
        "value" | "index" | "acc" => BasesValue::Null,
        // A bare identifier is a note property (the documented default).
        _ => ctx.note.get(name).cloned().unwrap_or(BasesValue::Null),
    })
}

/// A namespace presented as a value, so `note.x` and `formula.y` work.
///
/// A non-empty map becomes a List of single-key maps is the wrong shape; instead
/// member access on it goes through `read_member`, which is what `lookup_path`
/// does. An empty map reads as `Null` so `note.nothing.length` is null rather
/// than a type error.
fn namespace_map(map: &Arc<BTreeMap<String, BasesValue>>) -> BasesValue {
    BasesValue::Namespace(Arc::clone(map))
}

fn resolve_property_path(path: &str, ctx: &EvalContext) -> Result<BasesValue> {
    let (head, rest) = path.split_once('.').unwrap_or((path, ""));
    // A summary binds `file`, `note`, `formula` and `this` to null in its
    // bindings (see `render::summary`), and that binding must win here too:
    // `this.x` reaches this function through a special path that never consults
    // bindings, so without this check a summary mentioning `this` would read
    // the host note — or fail with MissingThisContext — instead of answering
    // null like every other identifier a summary cannot see. Ordinary contexts
    // never bind those names (lambdas bind `value`/`index`/`acc`), so this
    // leaves every other evaluation untouched.
    if matches!(head, "this" | "file" | "note" | "formula")
        && ctx
            .bindings
            .as_ref()
            .is_some_and(|bindings| bindings.contains_key(head))
    {
        return Ok(BasesValue::Null);
    }
    let parts: Vec<&str> = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split('.').collect()
    };

    Ok(match head {
        "this" => {
            let tc = ctx.this_value.as_ref().ok_or_else(|| MissingThisContext {
                base: path.to_string(),
            })?;
            // `this.note.X` is note-scoped; `this.file.X` is file-scoped.
            if parts.first() == Some(&"note") {
                lookup_path(&namespace_map(&tc.note), &parts[1..])
            } else if parts.first() == Some(&"file") {
                // The bare file, without the frontmatter overlay: `this.file`
                // is unambiguous, and a host note with a `name:` key must not
                // answer for `this.file.name`.
                lookup_path(&BasesValue::File(Arc::clone(&tc.file)), &parts[1..])
            } else {
                // Otherwise the spelling is ambiguous and real vaults use both
                // senses: `this.path` is a File member while `this.projects` is
                // frontmatter. Prefer frontmatter, then fall back to the File.
                let as_note = lookup_path(&namespace_map(&tc.note), &parts);
                if !matches!(as_note, BasesValue::Null) {
                    as_note
                } else {
                    lookup_path(&BasesValue::File(Arc::new(this_as_file(tc))), &parts)
                }
            }
        }
        "file" => lookup_path(&BasesValue::File(Arc::clone(&ctx.file)), &parts),
        "note" => lookup_path(&namespace_map(&ctx.note), &parts),
        "formula" => lookup_path(&namespace_map(&ctx.formula), &parts),
        _ => {
            let mut all = vec![head];
            all.extend(parts);
            lookup_path(&namespace_map(&ctx.note), &all)
        }
    })
}

/// Present `this` as a `FileValue` that also answers to the host note's
/// frontmatter keys.
///
/// Real vaults use `this.path`, `this.file.name`, `this.asLink()` and
/// `this.projects` interchangeably, so one value has to satisfy all four. The
/// extra keys ride along in `overrides` rather than through a proxy, because
/// Rust has no equivalent proxy and a wrapper struct would have to be threaded
/// through every file method.
fn this_as_file(tc: &ThisContext) -> FileValue {
    let mut f = (*tc.file).clone();
    f.overrides = Some(Arc::clone(&tc.note));
    f
}

/// Walk a dotted path, returning null for any missing link in the chain.
fn lookup_path(root: &BasesValue, parts: &[&str]) -> BasesValue {
    let mut cur = root.clone();
    for part in parts {
        match &cur {
            BasesValue::List(items) => {
                // `file.tags.contains(...)` style access on a list maps.
                cur = BasesValue::List(items.iter().map(|i| read_member(i, part)).collect());
            }
            _ => cur = read_member(&cur, part),
        }
    }
    cur
}

/// Read a single named member from any value, returning null when absent.
pub fn read_member(target: &BasesValue, name: &str) -> BasesValue {
    match target {
        BasesValue::Null => BasesValue::Null,
        BasesValue::File(f) => read_file_member(f, name),
        BasesValue::Link {
            target: t,
            display,
            resolved,
        } => match name {
            // These three are OURS, not Obsidian's: Obsidian's Link class has
            // no `target`, `display` or `path` member, and asking for one is a
            // hard error there. They are kept because they are what the JSON
            // surface exposes and what the equality rule needs.
            "target" => BasesValue::String(t.clone()),
            "display" => match display {
                Some(d) => BasesValue::String(d.clone()),
                None => BasesValue::Null,
            },
            "path" => match resolved {
                Some(p) => BasesValue::String(p.clone()),
                None => BasesValue::Null,
            },
            // `length` is inherited from String, and counts the TARGET's code
            // units rather than the `[[…]]` spelling. Measured against
            // Obsidian 1.14.4: `link.length` is 9 for `[[Some Note]]`.
            "length" => BasesValue::Number(t.encode_utf16().count() as f64),
            _ => BasesValue::Null,
        },
        BasesValue::Date(d) => match name {
            "year" => BasesValue::Number(d.year() as f64),
            "month" => BasesValue::Number(d.month() as f64),
            "day" => BasesValue::Number(d.day() as f64),
            "hour" => BasesValue::Number(d.hour() as f64),
            "minute" => BasesValue::Number(d.minute() as f64),
            "second" => BasesValue::Number(d.second() as f64),
            "millisecond" => BasesValue::Number(d.millisecond() as f64),
            _ => BasesValue::Null,
        },
        BasesValue::Duration(d) => match name {
            // Fractional, as Obsidian has them: 36 hours is 1.5 days, and
            // `.days.round(1)` depends on the half. Measured on 1.16.2.
            "days" => BasesValue::Number(d.millis as f64 / 86_400_000.0),
            "weeks" => BasesValue::Number(d.millis as f64 / 604_800_000.0),
            "hours" => BasesValue::Number(d.millis as f64 / 3_600_000.0),
            "minutes" => BasesValue::Number(d.millis as f64 / 60_000.0),
            "seconds" => BasesValue::Number(d.millis as f64 / 1_000.0),
            "milliseconds" => BasesValue::Number(d.millis as f64),
            "months" => BasesValue::Number(d.months as f64),
            "years" => BasesValue::Number(d.years as f64),
            _ => BasesValue::Null,
        },
        BasesValue::List(items) => {
            if name == "length" {
                BasesValue::Number(items.len() as f64)
            } else {
                BasesValue::Null
            }
        }
        BasesValue::String(s) => {
            if name == "length" {
                // Obsidian counts UTF-16 code units here, so an emoji counts as
                // two. Probed against 1.13.7.
                BasesValue::Number(s.encode_utf16().count() as f64)
            } else {
                BasesValue::Null
            }
        }
        // A URL inherits the String members, so `url.length` is the length of
        // the URL. Measured against Obsidian 1.14.4.
        BasesValue::Url { text } => {
            if name == "length" {
                BasesValue::Number(text.encode_utf16().count() as f64)
            } else {
                BasesValue::Null
            }
        }
        // A tag is a string, so it answers `length` the same way. The `#` counts:
        // Obsidian reports 8 for `#project`. Measured against 1.14.4.
        BasesValue::Tag(s) => {
            if name == "length" {
                BasesValue::Number(s.encode_utf16().count() as f64)
            } else {
                BasesValue::Null
            }
        }
        BasesValue::Namespace(map) => match map.get(name) {
            Some(v) => v.clone(),
            None => BasesValue::Null,
        },
        BasesValue::Bool(_) | BasesValue::Number(_) | BasesValue::Regex(_) => BasesValue::Null,
    }
}

fn read_file_member(file: &FileValue, name: &str) -> BasesValue {
    // `this.<frontmatter key>` wins over the file member, which is what makes
    // `this.projects` read the host note's frontmatter.
    if let Some(overrides) = &file.overrides {
        if let Some(v) = overrides.get(name) {
            return v.clone();
        }
        if name == "note" {
            return namespace_map(overrides);
        }
    }
    let a = &file.accessors;
    match name {
        // Probed against a live Obsidian 1.13.7: the `file.name` column renders
        // WITHOUT the extension, matching `basename`.
        "name" | "basename" => BasesValue::String(file.basename.clone()),
        "path" => BasesValue::String(file.path.clone()),
        "folder" => BasesValue::String(file.folder.clone()),
        "ext" => BasesValue::String(file.ext.clone()),
        "size" => BasesValue::Number((a.size)() as f64),
        "ctime" => BasesValue::Date((a.ctime)()),
        "mtime" => BasesValue::Date((a.mtime)()),
        "tags" => BasesValue::List((a.tags)()),
        "links" => BasesValue::List((a.links)()),
        "embeds" => BasesValue::List((a.embeds)()),
        "backlinks" => BasesValue::List((a.backlinks)()),
        "properties" => BasesValue::Namespace(Arc::new((a.properties)())),
        "file" => BasesValue::File(Arc::new(file.clone())),
        // Not in the official `file.*` table; Obsidian returns null. We ship it
        // as a documented extension. See docs/divergences.md D3.
        "tasks" => BasesValue::List((a.tasks)()),
        _ => BasesValue::Null,
    }
}

fn evaluate_unary(
    op: UnaryOp,
    operand: &Node,
    ctx: &EvalContext,
    depth: &Depth,
) -> Result<BasesValue> {
    let v = evaluate_within(operand, ctx, depth)?;
    // Null propagates through both operators, so `!missing` is null and a
    // filter on it DROPS the row. Measured on 1.16.2; `missing.isEmpty()` and
    // `missing == null` are the tests that select one.
    if matches!(v, BasesValue::Null) {
        return Ok(BasesValue::Null);
    }
    Ok(match op {
        UnaryOp::Not => BasesValue::Bool(!v.is_truthy()),
        UnaryOp::Negate => BasesValue::Number(-to_number(&v, "unary -")?),
    })
}

fn evaluate_binary(
    op: BinOp,
    left: &Node,
    right: &Node,
    ctx: &EvalContext,
    depth: &Depth,
) -> Result<BasesValue> {
    // Short-circuit before evaluating the right side.
    if op == BinOp::And {
        let l = evaluate_within(left, ctx, depth)?;
        if !l.is_truthy() {
            return Ok(BasesValue::Bool(false));
        }
        return Ok(BasesValue::Bool(
            evaluate_within(right, ctx, depth)?.is_truthy(),
        ));
    }
    if op == BinOp::Or {
        let l = evaluate_within(left, ctx, depth)?;
        // A boolean, not the operand: `missing || "x"` is true in Obsidian.
        // Measured on 1.16.2.
        return Ok(BasesValue::Bool(
            l.is_truthy() || evaluate_within(right, ctx, depth)?.is_truthy(),
        ));
    }

    let l = evaluate_within(left, ctx, depth)?;
    let r = evaluate_within(right, ctx, depth)?;

    if propagates_null(op, &l, &r) {
        return Ok(BasesValue::Null);
    }

    use std::cmp::Ordering;
    Ok(match op {
        BinOp::Eq => BasesValue::Bool(loose_equals(&l, &r, ctx)),
        BinOp::NotEq => BasesValue::Bool(!loose_equals(&l, &r, ctx)),
        BinOp::Gt | BinOp::Lt | BinOp::GtEq | BinOp::LtEq => {
            // An incomparable pair is falsy rather than an error, matching
            // Obsidian's behaviour of treating a mismatched type as "not
            // greater than".
            //
            // A null operand is falsy too, and `compare` would rank Null below
            // everything rather than decline: it has to, because a sort needs
            // Null to go somewhere. Obsidian's ComparisonExpr returns Null for
            // any null side, and null is not truthy, so `due < today()` simply
            // drops a note with no `due` instead of including it.
            if matches!(l, BasesValue::Null) || matches!(r, BasesValue::Null) {
                return Ok(BasesValue::Bool(false));
            }
            let ord = compare(&l, &r);
            let b = match ord {
                None => false,
                Some(o) => match op {
                    BinOp::Gt => o == Ordering::Greater,
                    BinOp::Lt => o == Ordering::Less,
                    BinOp::GtEq => o != Ordering::Less,
                    BinOp::LtEq => o != Ordering::Greater,
                    _ => unreachable!("checked above"),
                },
            };
            BasesValue::Bool(b)
        }
        BinOp::Add => add(&l, &r)?,
        BinOp::Sub => subtract(&l, &r)?,
        BinOp::Mul => multiply(&l, &r)?,
        BinOp::Div => divide(&l, &r)?,
        BinOp::Rem => modulo(&l, &r)?,
        _ => {
            return Err(
                BasesError::new(format!("Unsupported operator \"{}\"", op.as_str()))
                    .with_construct(op.as_str()),
            );
        }
    })
}

/// Whether arithmetic answers null because an operand is.
///
/// Obsidian's rule, measured on 1.16.2: `missing + 1` and `date + missing` are
/// null, so one note without the property gets a blank cell rather than failing
/// the view. Text and lists are the exception, where null contributes nothing:
/// `"x" + null` is "x".
fn propagates_null(op: BinOp, l: &BasesValue, r: &BasesValue) -> bool {
    let absorbs_null = |v: &BasesValue| matches!(v, BasesValue::String(_) | BasesValue::List(_));
    match op {
        BinOp::Add if absorbs_null(l) || absorbs_null(r) => false,
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem => {
            matches!(l, BasesValue::Null) || matches!(r, BasesValue::Null)
        }
        _ => false,
    }
}

fn add(a: &BasesValue, b: &BasesValue) -> Result<BasesValue> {
    // Date arithmetic wins over string concatenation, so `date + "1d"` is a date
    // rather than the literal text of a date followed by "1d".
    if matches!(a, BasesValue::Date(_)) || matches!(b, BasesValue::Date(_)) {
        // Addition commutes, so `"1d" + date` is the same day as `date + "1d"`.
        let (date, span) = if matches!(a, BasesValue::Date(_)) {
            (a, b)
        } else {
            (b, a)
        };
        return shift_date(date, span, Sign::Forward);
    }
    if matches!(a, BasesValue::String(_)) || matches!(b, BasesValue::String(_)) {
        // Both sides are weighed before the result is allocated.
        let mut budget = ValueBudget::new("+");
        budget.spend(a)?;
        budget.spend(b)?;
        return Ok(BasesValue::String(format!(
            "{}{}",
            a.to_display_string(),
            b.to_display_string()
        )));
    }
    if matches!(a, BasesValue::Duration(_)) || matches!(b, BasesValue::Duration(_)) {
        return combine_durations(a, b, i64::checked_add);
    }
    if matches!(a, BasesValue::List(_)) || matches!(b, BasesValue::List(_)) {
        let mut budget = ValueBudget::new("+");
        budget.spend(a)?;
        budget.spend(b)?;
        let mut out = a.to_list();
        out.extend(b.to_list());
        return Ok(BasesValue::List(out));
    }
    Ok(BasesValue::Number(to_number(a, "+")? + to_number(b, "+")?))
}

fn subtract(a: &BasesValue, b: &BasesValue) -> Result<BasesValue> {
    if let (BasesValue::Date(x), BasesValue::Date(y)) = (a, b) {
        // Obsidian's runtime returns a Duration here even though its docs claim
        // milliseconds. We return a Duration AND make `number()` work on it, so
        // both the documented `((a-b)/86400000).round()` and the real-world
        // `(a-b).days.round(0)` idioms work. See docs/divergences.md.
        let span = x.millis().checked_sub(y.millis());
        return Ok(BasesValue::Duration(Duration::from_millis(
            span.ok_or_else(out_of_range)?,
        )));
    }
    if matches!(a, BasesValue::Date(_)) {
        return shift_date(a, b, Sign::Back);
    }
    if matches!(a, BasesValue::Duration(_)) {
        return combine_durations(a, b, i64::checked_sub);
    }
    Ok(BasesValue::Number(to_number(a, "-")? - to_number(b, "-")?))
}

fn multiply(a: &BasesValue, b: &BasesValue) -> Result<BasesValue> {
    // The documented rule: duration must be on the LEFT for duration x scalar.
    if let BasesValue::Duration(d) = a {
        return Ok(BasesValue::Duration(scale_duration(*d, to_number(b, "*")?)));
    }
    if matches!(b, BasesValue::Duration(_)) {
        return Err(BasesError::new(
            "Multiplying a scalar by a duration is not supported; put the duration on the left \
(e.g. duration(\"1d\") * 2, not 2 * duration(\"1d\"))",
        )
        .with_construct("*"));
    }
    Ok(BasesValue::Number(to_number(a, "*")? * to_number(b, "*")?))
}

fn divide(a: &BasesValue, b: &BasesValue) -> Result<BasesValue> {
    let divisor = to_number(b, "/")?;
    if divisor == 0.0 {
        // Obsidian does not guard this; real vaults guard it themselves
        // (`if(attempted > 0, attempted / attempted, 0)`). Returning 0 keeps a
        // table renderable instead of failing the whole view.
        return Ok(BasesValue::Number(0.0));
    }
    if let BasesValue::Duration(d) = a {
        return Ok(BasesValue::Duration(Duration {
            millis: (d.millis as f64 / divisor) as i64,
            clock_millis: (d.clock_millis as f64 / divisor) as i64,
            months: (d.months as f64 / divisor) as i64,
            years: (d.years as f64 / divisor) as i64,
        }));
    }
    Ok(BasesValue::Number(to_number(a, "/")? / divisor))
}

fn modulo(a: &BasesValue, b: &BasesValue) -> Result<BasesValue> {
    let divisor = to_number(b, "%")?;
    if divisor == 0.0 {
        return Ok(BasesValue::Number(0.0));
    }
    Ok(BasesValue::Number(to_number(a, "%")? % divisor))
}

fn scale_duration(d: Duration, n: f64) -> Duration {
    Duration {
        millis: (d.millis as f64 * n) as i64,
        clock_millis: (d.clock_millis as f64 * n) as i64,
        months: (d.months as f64 * n) as i64,
        years: (d.years as f64 * n) as i64,
    }
}

fn as_duration(v: &BasesValue) -> Result<Duration> {
    Ok(match v {
        BasesValue::Duration(d) => *d,
        BasesValue::Date(_) => Duration::ZERO,
        BasesValue::String(s) => crate::stdlib::parse_duration_literal(s)?,
        BasesValue::Number(n) => Duration::from_millis(*n as i64),
        _ => Duration::ZERO,
    })
}

fn combine_durations(
    a: &BasesValue,
    b: &BasesValue,
    f: fn(i64, i64) -> Option<i64>,
) -> Result<BasesValue> {
    // An operand that does not parse is an error rather than a zero span: a
    // typo that quietly adds nothing is the silent wrong answer D4 rules out.
    let da = as_duration(a)?;
    let db = as_duration(b)?;
    let combined = (|| {
        Some(Duration {
            millis: f(da.millis, db.millis)?,
            clock_millis: f(da.clock_millis, db.clock_millis)?,
            months: f(da.months, db.months)?,
            years: f(da.years, db.years)?,
        })
    })();
    combined.map(BasesValue::Duration).ok_or_else(out_of_range)
}

/// Which way a span moves a date.
#[derive(Clone, Copy)]
enum Sign {
    Forward,
    Back,
}

fn out_of_range() -> BasesError {
    BasesError::new("Date arithmetic overflowed: the result is outside the supported range")
}

/// Move a date by a span: the calendar part by calendar, then the fixed part.
///
/// The sign applies to the whole span, and a span carrying both parts applies
/// both, so `date - "1M"` goes back and `date + (duration("1M") + "1d")` keeps
/// its day.
fn shift_date(date: &BasesValue, span: &BasesValue, sign: Sign) -> Result<BasesValue> {
    let Some(d) = coerce_date(date) else {
        return Err(BasesError::new(
            "Expected a date on the left of an arithmetic operator",
        ));
    };
    let span = match span {
        BasesValue::Duration(_) | BasesValue::String(_) => as_duration(span)?,
        other => Duration::from_millis(to_number_loose(other).unwrap_or(0.0) as i64),
    };
    let signed = |n: i64| match sign {
        Sign::Forward => Some(n),
        Sign::Back => n.checked_neg(),
    };
    let months = span
        .years
        .checked_mul(12)
        .and_then(|years| years.checked_add(span.months))
        .and_then(signed)
        .ok_or_else(out_of_range)?;
    let millis = signed(span.millis).ok_or_else(out_of_range)?;

    let shifted = if months == 0 {
        d
    } else {
        crate::stdlib::add_months(&d, months)?
    };
    let moved = shifted.shifted_by_millis(millis).ok_or_else(out_of_range)?;
    // A day moved by hours is a time on a day, even when they add up to midnight.
    Ok(BasesValue::Date(if span.clock_millis == 0 {
        moved
    } else {
        moved.with_time_of_day()
    }))
}

/// A duration read back in another unit, as Obsidian's Moment-based reader does.
///
/// A duration has no frame of its own, so Obsidian adds it to NOW and takes
/// Moment's `diff(now, unit, true)`: fixed units divide the millisecond span,
/// days and weeks first remove the UTC-offset change between the two ends,
/// and months and years go through [`month_diff`]. Reading against the
/// context's one clock (rather than the wall clock per read) keeps every row
/// of a query answering from the same instant, which is what `now()` already
/// guarantees. An unknown unit, or a span that overflows, reads as null like
/// every other absent member.
fn duration_value(duration: &Duration, name: &str, clock: &BasesDate) -> BasesValue {
    if !matches!(
        name,
        "milliseconds" | "seconds" | "minutes" | "hours" | "days" | "weeks" | "months" | "years"
    ) {
        return BasesValue::Null;
    }
    // The same shift `date + duration` performs, overflow of month-end included:
    // the span is ADDED to the clock exactly as a date addition would add it.
    let Ok(end) = shift_date(
        &BasesValue::Date(clock.clone()),
        &BasesValue::Duration(*duration),
        Sign::Forward,
    ) else {
        return BasesValue::Null;
    };
    let BasesValue::Date(end) = end else {
        return BasesValue::Null;
    };
    let diff = (end.millis() - clock.millis()) as f64;
    // Moment's zoneDelta: `(that.utcOffset() - this.utcOffset()) * 6e4` with
    // `this` the end and `that` the clock, so a span crossing a clock change
    // still counts whole local days rather than 23- or 25-hour ones.
    let zone_delta =
        (clock.at.offset().local_minus_utc() - end.at.offset().local_minus_utc()) as f64 * 1000.0;
    let days = (diff - zone_delta) / 86_400_000.0;
    let months = month_diff(&end, clock);
    let value = match name {
        "milliseconds" => diff,
        "seconds" => diff / 1_000.0,
        "minutes" => diff / 60_000.0,
        "hours" => diff / 3_600_000.0,
        "days" => days,
        "weeks" => days / 7.0,
        "months" => match months {
            Some(months) => months,
            None => return BasesValue::Null,
        },
        "years" => match months {
            Some(months) => months / 12.0,
            None => return BasesValue::Null,
        },
        _ => return BasesValue::Null,
    };
    BasesValue::Number(value)
}

/// Moment's `monthDiff(a, b)`: the fractional months from `b` to `a`.
///
/// This is the algorithm behind `.months` and `.years` on any duration,
/// calendar or not, which is why 36 hours reads as 0.05 months. The fractional
/// part is measured between the whole-month anchors around `b`, and the
/// anchors are added with [`clamped_add_months`] — Moment's adding, not the
/// overflowing adding `date + duration` uses, because the two operations
/// genuinely differ in Obsidian.
fn month_diff(a: &BasesDate, b: &BasesDate) -> Option<f64> {
    if a.day() < b.day() {
        // The negated mirror image, so the whole-month count below always
        // rounds the same way. `-0` is normalised away further down.
        return month_diff(b, a).map(|months| if months == 0.0 { 0.0 } else { -months });
    }
    let whole = (b.year() - a.year()) * 12 + (b.month() as i32 - a.month() as i32);
    let anchor = clamped_add_months(a, i64::from(whole))?;
    let (anchor_ms, b_ms) = (anchor.millis(), b.millis());
    let adjust = if b_ms < anchor_ms {
        let before = clamped_add_months(a, i64::from(whole) - 1)?;
        (b_ms - anchor_ms) as f64 / (anchor_ms - before.millis()) as f64
    } else {
        let after = clamped_add_months(a, i64::from(whole) + 1)?;
        (b_ms - anchor_ms) as f64 / (after.millis() - anchor_ms) as f64
    };
    let months = -(f64::from(whole) + adjust);
    Some(if months == 0.0 { 0.0 } else { months })
}

/// `a` moved by whole calendar months, the day CLAMPED to the month's end.
///
/// Moment's month addition clamps (31 January + 1 month is 28/29 February),
/// where [`crate::stdlib::add_months`] overflows like JavaScript's `setMonth`
/// (31 January + 1 month is 3 March). Only `monthDiff`'s anchors clamp; the
/// shift that finds a duration's end keeps the overflowing rule.
fn clamped_add_months(d: &BasesDate, months: i64) -> Option<BasesDate> {
    let wall = d.at.naive_local();
    let index = (i64::from(wall.year()) * 12 + i64::from(wall.month0())).checked_add(months)?;
    let year = i32::try_from(index.div_euclid(12)).ok()?;
    let month = index.rem_euclid(12) as u32 + 1;
    let first = NaiveDate::from_ymd_opt(year, month, 1)?;
    let last_day = first
        .checked_add_months(Months::new(1))?
        .checked_sub_days(Days::new(1))?;
    let day = wall.day().min(last_day.day());
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    d.at_wall_clock(date.and_time(wall.time()))
}

/// The lambda body and the context it runs in, passed together.
///
/// The body is a borrowed `&Node` rather than something captured, because a
/// `Fn` boxed as `'static` would have to own the subtree it walks. Passing the
/// subtree per call keeps the AST borrowed for exactly as long as the query.
pub struct LambdaCall<'a> {
    pub body: &'a Node,
    pub value: &'a BasesValue,
    pub index: usize,
    pub acc: Option<&'a BasesValue>,
    pub ctx: &'a EvalContext,
}

/// Runs a lambda body once per element, against the budget its call site holds.
///
/// The lifetime is the borrow of that budget. It rides on the type rather than in
/// the argument because the runner is stored in an `Arc` and so has to outlive the
/// call, and the two ways to give it a budget are both worse than this: a field
/// on [`LambdaCall`] widens a public struct that nothing else needs widened, and a
/// parameter on [`crate::stdlib::run_higher_order`] pushes that function to eight
/// arguments for a value it only forwards.
pub type LambdaRunner<'depth> =
    Arc<dyn Fn(LambdaCall<'_>) -> Result<BasesValue> + Send + Sync + 'depth>;

fn evaluate_call(
    callee: &Node,
    args: &[Node],
    ctx: &EvalContext,
    depth: &Depth,
) -> Result<BasesValue> {
    // A method call: `value.foo(...)`
    if let NodeKind::Member { object, property } = &callee.kind {
        let target = evaluate_within(object, ctx, depth)?;
        let Some(method) = get_method(&target, property) else {
            return Err(BasesError::new(format!(
                "Type error: \"{property}\" is not a method on {}",
                describe_type(&target)
            ))
            .with_construct(property));
        };

        // A higher-order method receives its argument as an AST, because the
        // body must be evaluated once per element with `value`/`index`/`acc`
        // bound. `filter`, `map`, `some`, `every`, `find`, `sort`, `reduce`.
        if let Some(arity) = method.lambda_arity {
            let body = args.first().ok_or_else(|| {
                BasesError::new(format!("\"{property}()\" requires an expression argument"))
                    .with_construct(property.clone())
            })?;
            // The seed for `reduce` is the second argument, evaluated once.
            let seed = if property == "reduce" {
                match args.get(1) {
                    Some(node) => Some(evaluate_within(node, ctx, depth)?),
                    None => None,
                }
            } else {
                None
            };
            // The call site's `Depth` is captured rather than handed to
            // `run_higher_order`, so every element of the list spends from the one
            // budget the call site is already holding: a runner that started a
            // fresh one per element would bound nothing at all. Capture works
            // because `&Depth` is `Copy` and `Depth::enter` spends through a
            // `Cell`, which keeps this closure `Fn` — and keeps the depth out of
            // [`crate::stdlib::run_higher_order`]'s signature.
            let runner: LambdaRunner<'_> = Arc::new(|call: LambdaCall<'_>| {
                let mut bindings = call.ctx.bindings.clone().unwrap_or_default();
                bindings.insert("value".into(), call.value.clone());
                bindings.insert("index".into(), BasesValue::Number(call.index as f64));
                bindings.insert("acc".into(), call.acc.cloned().unwrap_or(BasesValue::Null));
                let inner = EvalContext {
                    bindings: Some(bindings),
                    ..call.ctx.clone()
                };
                evaluate_within(call.body, &inner, depth)
            });
            return crate::stdlib::run_higher_order(
                &target, property, arity, runner, body, seed, ctx,
            );
        }

        let mut evaluated = Vec::with_capacity(args.len());
        for arg in args {
            evaluated.push(evaluate_within(arg, ctx, depth)?);
        }
        let plain: MethodFn = method.fn_body;
        return plain(&target, &evaluated, ctx);
    }

    if let NodeKind::Identifier(name) = &callee.kind {
        if let Some(global) = get_global(name) {
            let mut evaluated = Vec::with_capacity(args.len());
            for arg in args {
                evaluated.push(evaluate_within(arg, ctx, depth)?);
            }
            return (global.body)(&evaluated, ctx);
        }
        // Not a global. A value in scope could still be callable, but Bases has
        // no first-class functions, so this is an error rather than a call.
        return Err(
            BasesError::new(format!("Unknown function \"{name}()\"")).with_construct(name.clone())
        );
    }

    Err(BasesError::new(
        "Attempted to call a value that is not a function",
    ))
}

fn evaluate_member(
    object: &Node,
    property: &str,
    ctx: &EvalContext,
    depth: &Depth,
) -> Result<BasesValue> {
    // `this.<prop>` routes through the property-path resolver so frontmatter
    // keys on the host note resolve (`this.projects`), not just file members.
    if let NodeKind::Identifier(name) = &object.kind
        && name == "this"
    {
        return resolve_property_path(&format!("this.{property}"), ctx);
    }
    let target = evaluate_within(object, ctx, depth)?;
    // A duration's units are read against the context clock (see
    // `duration_value`), which `read_member` cannot do: it has no clock, so
    // the member read that reaches here is the one place the two meet.
    if let BasesValue::Duration(duration) = &target {
        return Ok(duration_value(duration, property, &ctx.clock));
    }
    Ok(read_member(&target, property))
}

fn evaluate_index(
    object: &Node,
    index: &Node,
    ctx: &EvalContext,
    depth: &Depth,
) -> Result<BasesValue> {
    let target = evaluate_within(object, ctx, depth)?;
    let idx = evaluate_within(index, ctx, depth)?;
    Ok(index_into(&target, &idx, &ctx.clock))
}

/// A link's target, for the places that index or slice it.
///
/// Obsidian inherits the String behaviour into a Link, and what it inherits
/// operates on the TARGET rather than on the `[[…]]` spelling.
fn link_text(value: &BasesValue) -> String {
    match value {
        BasesValue::Link { target, .. } => target.clone(),
        other => other.to_display_string(),
    }
}

fn index_into(target: &BasesValue, index: &BasesValue, clock: &BasesDate) -> BasesValue {
    match target {
        BasesValue::List(items) => {
            let Some(i) = to_number_loose(index) else {
                return BasesValue::Null;
            };
            if i < 0.0 || i.fract() != 0.0 {
                return BasesValue::Null;
            }
            items.get(i as usize).cloned().unwrap_or(BasesValue::Null)
        }
        BasesValue::String(s) => {
            let Some(i) = to_number_loose(index) else {
                return BasesValue::Null;
            };
            // A string indexes by character, not by byte, so an emoji is one index.
            // A fraction truncates and a negative index is out of range, as in
            // Obsidian: `"abc"[1.5]` is "b" and `"abc"[-1]` is null.
            if i < 0.0 {
                return BasesValue::Null;
            }
            match s.chars().nth(i as usize) {
                Some(c) => BasesValue::String(c.to_string()),
                None => BasesValue::Null,
            }
        }
        // A URL indexes like the string it is. Measured against Obsidian
        // 1.14.4: `url[0]` is the URL's first character.
        BasesValue::Url { text } => index_into(&BasesValue::String(text.clone()), index, clock),
        // A Link indexes like its TARGET by number, and by member by name.
        // Measured against Obsidian 1.14.4: `link[0]` is the target's first
        // character, while `link["target"]` is a member read.
        BasesValue::Link { .. } => match index {
            BasesValue::String(name) => read_member(target, name),
            other => index_into(&BasesValue::String(link_text(target)), other, clock),
        },
        // `duration["days"]` is the same clock-relative read as `.days`; the
        // clock has to travel this far because `read_member` has none.
        BasesValue::Duration(duration) => match index {
            BasesValue::String(name) => duration_value(duration, name, clock),
            _ => BasesValue::Null,
        },
        // `file["name"]` is a documented spelling of `file.name`.
        BasesValue::File(_) | BasesValue::Namespace(_) => match index {
            BasesValue::String(name) => read_member(target, name),
            _ => BasesValue::Null,
        },
        _ => BasesValue::Null,
    }
}

pub fn to_number_loose(v: &BasesValue) -> Option<f64> {
    match v {
        BasesValue::Number(n) => Some(*n),
        BasesValue::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        BasesValue::Date(d) => Some(d.millis() as f64),
        BasesValue::Duration(d) => Some(d.millis as f64),
        BasesValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|n| n.is_finite())
            }
        }
        _ => None,
    }
}

fn to_number(v: &BasesValue, context: &str) -> Result<f64> {
    to_number_loose(v).ok_or_else(|| {
        BasesError::new(format!(
            "Expected a number but got {} in \"{context}\"",
            describe_type(v)
        ))
    })
}

/// Coerce to a date. A number is epoch milliseconds; a string must be ISO.
pub fn coerce_date(v: &BasesValue) -> Option<BasesDate> {
    match v {
        BasesValue::Date(d) => Some(d.clone()),
        BasesValue::String(s) => crate::stdlib::parse_date_loose(s),
        BasesValue::Number(n) => BasesDate::local_from_millis(*n as i64),
        _ => None,
    }
}

pub fn describe_type(v: &BasesValue) -> &'static str {
    crate::stdlib::describe(v)
}
