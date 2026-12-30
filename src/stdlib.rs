//! The standard library: globals, methods, and the higher-order list methods.
//!
//! Methods are looked up by (receiver type, name) rather than by value, so
//! `get_method` is a two-step hash probe and a missing method is a hard error
//! naming the type — which is the behaviour the conformance suite pins against
//! Obsidian's exact error strings.
//!
//! The receiver-type order matters: `Link` and `File` are checked before
//! `List`, and `String` before the generic `Object` case, because a value can
//! satisfy more than one structural test.

use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use chrono::{
    Datelike, Days, Duration as ChronoDuration, FixedOffset, Local, NaiveDate, NaiveTime, TimeZone,
    Timelike,
};

use crate::error::{BasesError, Result};
use crate::evaluator::{EvalContext, coerce_date, to_number_loose};
use crate::lexer::RegexLiteral;
use crate::value::{BasesDate, BasesValue, Duration, format_number, local_datetime, values_equal};

/// Which receiver type a value dispatches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ReceiverType {
    Null,
    Link,
    File,
    Date,
    Duration,
    List,
    String,
    Number,
    Boolean,
    Object,
    /// An external URL.
    Url,
    /// A regular-expression literal.
    Regex,
}

impl ReceiverType {
    /// Obsidian's error messages spell the type with these names, and the
    /// conformance suite compares them byte for byte.
    pub fn display_name(&self) -> &'static str {
        match self {
            ReceiverType::Null => "null",
            ReceiverType::Link => "Link",
            ReceiverType::File => "File",
            ReceiverType::Date => "Date",
            ReceiverType::Duration => "duration",
            ReceiverType::List => "List",
            ReceiverType::String => "String",
            ReceiverType::Number => "Number",
            ReceiverType::Boolean => "Boolean",
            ReceiverType::Object => "Object",
            ReceiverType::Url => "URL",
            ReceiverType::Regex => "RegExp",
        }
    }

    fn key(&self) -> &'static str {
        match self {
            ReceiverType::Null => "null",
            ReceiverType::Link => "link",
            ReceiverType::File => "file",
            ReceiverType::Date => "date",
            ReceiverType::Duration => "duration",
            ReceiverType::List => "list",
            ReceiverType::String => "string",
            ReceiverType::Number => "number",
            ReceiverType::Boolean => "boolean",
            ReceiverType::Object => "object",
            ReceiverType::Url => "url",
            ReceiverType::Regex => "regexp",
        }
    }

    /// The type chain `isType` walks.
    ///
    /// Obsidian's `isType` does not compare one type name against one type
    /// name: it walks the value's prototype chain, so a URL answers "url",
    /// "string" and "any", and a Link answers "link", "string" and "any".
    /// Measured against Obsidian 1.14.4 — see `docs/divergences.md`.
    ///
    /// A Date answers "date" and "any" but NOT "string": the Date class does not
    /// inherit from String.
    pub fn is_type(&self, want: &str) -> bool {
        let want = want.to_lowercase();
        for candidate in self.type_chain() {
            if candidate.to_lowercase() == want {
                return true;
            }
        }
        false
    }

    /// The types this one answers to, most specific first.
    fn type_chain(&self) -> Vec<&'static str> {
        match self {
            ReceiverType::Url => vec!["url", "string", "any"],
            ReceiverType::Regex => vec!["regexp", "any"],
            ReceiverType::Link => vec!["link", "string", "any"],
            ReceiverType::Date => vec!["date", "any"],
            ReceiverType::Duration => vec!["duration", "any"],
            ReceiverType::File => vec!["file", "any"],
            ReceiverType::List => vec!["list", "any"],
            ReceiverType::Number => vec!["number", "any"],
            ReceiverType::Boolean => vec!["boolean", "any"],
            ReceiverType::Object => vec!["object", "any"],
            ReceiverType::String => vec!["string", "any"],
            ReceiverType::Null => vec!["null", "any"],
        }
    }
}

pub fn receiver_type(v: &BasesValue) -> ReceiverType {
    match v {
        BasesValue::Null => ReceiverType::Null,
        BasesValue::Link { .. } => ReceiverType::Link,
        BasesValue::File(_) => ReceiverType::File,
        BasesValue::Date(_) => ReceiverType::Date,
        BasesValue::Duration(_) => ReceiverType::Duration,
        BasesValue::List(_) => ReceiverType::List,
        BasesValue::String(_) => ReceiverType::String,
        // A tag IS a string for method dispatch: Obsidian's `TagValue` extends
        // `StringValue`, so `tags[0].startsWith("#")` works. Measured against
        // Obsidian 1.14.4.
        //
        // It is NOT a string for equality: `looseEquals` compares classes, so a
        // tag is never loose-equal to a plain string. See
        // [`crate::value::compare`].
        BasesValue::Tag(_) => ReceiverType::String,
        BasesValue::Number(_) => ReceiverType::Number,
        BasesValue::Bool(_) => ReceiverType::Boolean,
        // A namespace is `note`, `formula` and `file.properties`. Those read as
        // an object, which is what makes `.keys()` and `.values()` work on them.
        BasesValue::Namespace(_) => ReceiverType::Object,
        BasesValue::Url { .. } => ReceiverType::Url,
        BasesValue::Regex(_) => ReceiverType::Regex,
    }
}

pub fn describe(v: &BasesValue) -> &'static str {
    receiver_type(v).display_name()
}

pub type MethodFn = fn(&BasesValue, &[BasesValue], &EvalContext) -> Result<BasesValue>;
pub type GlobalBody = fn(&[BasesValue], &EvalContext) -> Result<BasesValue>;

/// A registered method. `lambda_arity` is `Some` for the higher-order methods,
/// whose single argument is an expression rather than a value.
#[derive(Clone)]
pub struct MethodDef {
    pub fn_body: MethodFn,
    pub lambda_arity: Option<u8>,
}

#[derive(Clone)]
pub struct GlobalDef {
    pub body: GlobalBody,
}

type MethodMap = BTreeMap<&'static str, BTreeMap<&'static str, MethodDef>>;
type GlobalMap = BTreeMap<&'static str, GlobalDef>;

/// The built-in registries.
///
/// Built once, in one pass, by [`build`]. No `define_*` registration function
/// exists: a caller cannot forget to register, and there is no way for a
/// built-in to be registered twice or under a receiver type that cannot occur.
struct Registries {
    globals: GlobalMap,
    methods: MethodMap,
}

static REGISTRIES: std::sync::OnceLock<Registries> = std::sync::OnceLock::new();

fn registries() -> &'static Registries {
    REGISTRIES.get_or_init(build)
}

pub fn get_global(name: &str) -> Option<&'static GlobalDef> {
    registries().globals.get(name)
}

pub fn get_method(target: &BasesValue, name: &str) -> Option<&'static MethodDef> {
    let r = registries();
    // The receiver's own methods first, then the universal ones, which live on
    // `null`.
    r.methods
        .get(receiver_type(target).key())
        .and_then(|by_name| by_name.get(name))
        .or_else(|| {
            // A URL and a Link both INHERIT the String method set in Obsidian,
            // so `url.contains(…)` and `link.slice(…)` are the String methods
            // applied to the URL's text and to the LINK'S TARGET respectively.
            // Measured against Obsidian 1.14.4.
            let inherited = match target {
                BasesValue::Url { text } => Some(text.as_str()),
                BasesValue::Link { target, .. } => Some(target.as_str()),
                _ => None,
            };
            inherited.and_then(|_| {
                r.methods
                    .get(ReceiverType::String.key())
                    .and_then(|by_name| by_name.get(name))
            })
        })
        .or_else(|| {
            r.methods
                .get(ReceiverType::Null.key())
                .and_then(|by_name| by_name.get(name))
        })
        // D10: a null receiver answers null, whatever the method is called.
        .or_else(|| (matches!(target, BasesValue::Null)).then_some(&NULL_RECEIVER))
}

static NULL_RECEIVER: MethodDef = MethodDef {
    fn_body: m_null_receiver,
    lambda_arity: None,
};

fn m_null_receiver(
    _target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::Null)
}

/// The argument at `i`, reading an ABSENT one as null.
///
/// This is the erasure D12 is about: Obsidian tells a null argument from one
/// that was never passed, so a method whose parameter table is modelled uses
/// [`required_arg`] or [`optional_arg`] instead.
fn arg(args: &[BasesValue], i: usize) -> BasesValue {
    args.get(i).cloned().unwrap_or(BasesValue::Null)
}

/// Obsidian's own wording, from `msgErrorNotEnoughArguments` in `i18n.js`.
fn not_enough_arguments(fn_name: &str) -> BasesError {
    BasesError::new(format!(
        "Cannot call function \"{fn_name}\", not enough arguments."
    ))
    .with_construct(fn_name)
}

/// The argument in a REQUIRED position whose declared type rejects null.
///
/// `Ok(None)` is the call answering null: the argument was passed, and it was
/// null, which Obsidian's argument checker turns into `return !1` at the call
/// site. `Err` is the argument never having been passed at all (D12).
fn required_arg<'a>(
    args: &'a [BasesValue],
    i: usize,
    fn_name: &str,
) -> Result<Option<&'a BasesValue>> {
    match args.get(i) {
        None => Err(not_enough_arguments(fn_name)),
        Some(BasesValue::Null) => Ok(None),
        Some(v) => Ok(Some(v)),
    }
}

/// The argument in an OPTIONAL position: absent when it was left out, and
/// absent when it was passed as null, which the parameter table treats alike
/// (D12).
fn optional_arg(args: &[BasesValue], i: usize) -> Option<&BasesValue> {
    match args.get(i) {
        None | Some(BasesValue::Null) => None,
        Some(v) => Some(v),
    }
}

/// A VARIADIC position is a sequence of required arguments, so a null anywhere
/// in it answers the whole call null. `None` is that answer; `Some` is the
/// arguments to iterate (D12).
fn required_variadic(args: &[BasesValue]) -> Option<&[BasesValue]> {
    if args.iter().any(|a| matches!(a, BasesValue::Null)) {
        None
    } else {
        Some(args)
    }
}

/// The text a String method operates on.
///
/// A URL's text is the URL, and a Link's is its TARGET — Obsidian inherits the
/// String method set into both, and `link.contains("Some")` matches the target
/// rather than the `[[…]]` spelling. Measured against Obsidian 1.14.4.
fn as_str(v: &BasesValue, fn_name: &str) -> Result<String> {
    match v {
        BasesValue::String(s) => Ok(s.clone()),
        BasesValue::Url { text } => Ok(text.clone()),
        BasesValue::Link { target, .. } => Ok(target.clone()),
        // A tag IS a string for the string methods: Obsidian's `TagValue`
        // extends `StringValue`, so `tags[0].startsWith("#")` works. Measured
        // against Obsidian 1.14.4.
        BasesValue::Tag(s) => Ok(s.clone()),
        other => Err(BasesError::new(format!(
            "Type error in \"{fn_name}\", parameter expects String, given {}",
            describe(other)
        ))
        .with_construct(fn_name)),
    }
}

fn as_list<'a>(v: &'a BasesValue, fn_name: &str) -> Result<&'a [BasesValue]> {
    match v {
        BasesValue::List(items) => Ok(items),
        other => Err(BasesError::new(format!(
            "Type error in \"{fn_name}\", parameter expects List, given {}",
            describe(other)
        ))
        .with_construct(fn_name)),
    }
}

fn as_date(v: &BasesValue, fn_name: &str) -> Result<BasesDate> {
    coerce_date(v).ok_or_else(|| {
        BasesError::new(format!(
            "Type error in \"{fn_name}\", parameter expects Date, given {}",
            describe(v)
        ))
        .with_construct(fn_name)
    })
}

/// Where in the note a link leads, case folded: `[[A#Sec]]` and `[[A#sec]]` are
/// one place, `[[A]]` is another.
pub(crate) fn link_subpath(target: &str) -> String {
    match target.split_once('#') {
        Some((_, subpath)) => subpath.to_lowercase(),
        None => String::new(),
    }
}

/// The note a link leads to. A link the vault read already knows; one that
/// `link()` or a string made is looked up from the root.
pub(crate) fn link_resolved_path(
    target: &str,
    resolved: &Option<String>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(resolved) = resolved {
        return Some(resolved.clone());
    }
    let before = target.split('#').next().unwrap_or(target);
    if before.is_empty() {
        return None;
    }
    resolve(before)
}

/// Two links are equal when they lead to the same place, and links that lead
/// nowhere only when they are spelled alike. Measured on 1.16.2:
/// `link("Nope/X") == link("X")` is false.
fn links_equal(
    a_target: &str,
    a_resolved: &Option<String>,
    b_target: &str,
    b_resolved: &Option<String>,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match (
        link_resolved_path(a_target, a_resolved, resolve),
        link_resolved_path(b_target, b_resolved, resolve),
    ) {
        (Some(a_path), Some(b_path)) => {
            a_path == b_path && link_subpath(a_target) == link_subpath(b_target)
        }
        _ => a_target == b_target,
    }
}

/// The target of a string that spells a wikilink. The LAST pipe splits off the
/// alias here, which is Obsidian's rule for a value rather than for a note body.
fn parse_link_text(s: &str) -> Option<String> {
    let inner = s.strip_prefix("[[")?.strip_suffix("]]")?;
    Some(match inner.rsplit_once('|') {
        Some((target, _)) => target.to_string(),
        None => inner.to_string(),
    })
}

/// `==` as Bases defines it, which `contains` and grouping share.
///
/// On top of [`values_equal`] because a link compares by where it leads, and only
/// the context can say where that is.
pub fn loose_equals(a: &BasesValue, b: &BasesValue, ctx: &EvalContext) -> bool {
    loose_equals_with_resolve(a, b, &ctx_resolve(ctx))
}

pub(crate) fn loose_equals_with_resolve(
    a: &BasesValue,
    b: &BasesValue,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match (a, b) {
        (BasesValue::Null, BasesValue::Null) => true,
        (BasesValue::Null, _) | (_, BasesValue::Null) => false,
        (
            BasesValue::Link {
                target: a_target,
                resolved: a_resolved,
                ..
            },
            BasesValue::Link {
                target: b_target,
                resolved: b_resolved,
                ..
            },
        ) => links_equal(a_target, a_resolved, b_target, b_resolved, resolve),
        (
            BasesValue::Link {
                target, resolved, ..
            },
            BasesValue::File(f),
        )
        | (
            BasesValue::File(f),
            BasesValue::Link {
                target, resolved, ..
            },
        ) => link_resolved_path(target, resolved, resolve).is_some_and(|path| path == f.path),
        (
            BasesValue::Link {
                target, resolved, ..
            },
            BasesValue::String(s),
        )
        | (
            BasesValue::String(s),
            BasesValue::Link {
                target, resolved, ..
            },
        ) => match parse_link_text(s) {
            Some(parsed) => links_equal(target, resolved, &parsed, &None, resolve),
            None => s == target,
        },
        (BasesValue::File(f), BasesValue::String(s))
        | (BasesValue::String(s), BasesValue::File(f)) => s == &f.path,
        (BasesValue::List(x), BasesValue::List(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|(xa, ya)| loose_equals_with_resolve(xa, ya, resolve))
        }
        (BasesValue::List(x), other) => match x.as_slice() {
            [only] => loose_equals_with_resolve(only, other, resolve),
            _ => false,
        },
        (other, BasesValue::List(y)) => match y.as_slice() {
            [only] => loose_equals_with_resolve(other, only, resolve),
            _ => false,
        },
        _ => values_equal(a, b),
    }
}

fn ctx_resolve(ctx: &EvalContext) -> impl Fn(&str) -> Option<String> + '_ {
    move |target: &str| (ctx.file.accessors.resolve)(target).map(|f| f.path)
}

/// `file.hasLink`: by the note a link resolves to, ignoring its subpath; a needle
/// that resolves to nothing matches an equally spelled link.
fn file_has_link(
    links: &[BasesValue],
    needle: &BasesValue,
    resolve: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let (text, path) = match needle {
        BasesValue::File(f) => (f.path.as_str(), Some(f.path.clone())),
        BasesValue::Link {
            target, resolved, ..
        } => (
            target.as_str(),
            link_resolved_path(target, resolved, resolve),
        ),
        BasesValue::String(s) => (s.as_str(), link_resolved_path(s, &None, resolve)),
        _ => return false,
    };
    links.iter().any(|link| {
        let BasesValue::Link {
            target, resolved, ..
        } = link
        else {
            return false;
        };
        match &path {
            Some(path) => link_resolved_path(target, resolved, resolve).as_ref() == Some(path),
            None => target == text,
        }
    })
}

fn compare_loose(a: &BasesValue, b: &BasesValue) -> std::cmp::Ordering {
    SortKey::of(a).cmp(&SortKey::of(b))
}

/// Where a value sorts in `list.sort()`.
///
/// A key rather than a pairwise comparison so the order is TOTAL. Comparing
/// numbers as numbers, dates as dates and everything else as text gives cycles
/// in a mixed list, and a comparator with a cycle can make the standard sort
/// panic. Measured on 1.16.2: `[3, "b", 1, null, "a"]` sorts to
/// `1, 3, a, b, null`, and `["10", "9", 2]` to `2, 9, 10`.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum SortKey {
    /// The empty string, which precedes everything that has content.
    Blank,
    Number(TotalF64),
    Date(i64),
    Text(CollationKey),
    Null,
}

impl SortKey {
    pub fn of(value: &BasesValue) -> Self {
        match value {
            BasesValue::Null => SortKey::Null,
            BasesValue::String(s) if s.is_empty() => SortKey::Blank,
            // By the target as written, so an alias does not move a row.
            BasesValue::Link { target, .. } => SortKey::Text(CollationKey::new(target)),
            BasesValue::Date(d) => SortKey::Date(d.millis()),
            BasesValue::Duration(d) => SortKey::Number(TotalF64(d.millis as f64)),
            BasesValue::Number(_) | BasesValue::String(_) => match to_number_loose(value) {
                Some(n) => SortKey::Number(TotalF64(n)),
                None => SortKey::Text(CollationKey::new(&value.to_display_string())),
            },
            other => SortKey::Text(CollationKey::new(&other.to_display_string())),
        }
    }
}

pub struct TotalF64(f64);

impl PartialEq for TotalF64 {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for TotalF64 {}
impl PartialOrd for TotalF64 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for TotalF64 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Adding zero folds `-0` into `0`, which `total_cmp` tells apart.
        (self.0 + 0.0).total_cmp(&(other.0 + 0.0))
    }
}

/// Text ordered the way Obsidian's `localeCompare` orders it, closely enough
/// for names: case and accents do not count, and a run of digits is one number,
/// so `Item 2` precedes `Item 10`.
///
/// `a`, `A` and `ä` are EQUAL here rather than adjacent. Measured on 1.16.2:
/// they keep their relative order in an ascending and a descending sort alike.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub struct CollationKey(Vec<CollationUnit>);

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum CollationUnit {
    Symbol(char),
    /// Leading zeros dropped, so length then digits is numeric order at any
    /// size.
    Digits(usize, String),
    Letter(char),
}

impl CollationKey {
    pub fn new(text: &str) -> Self {
        use unicode_normalization::UnicodeNormalization;
        use unicode_normalization::char::is_combining_mark;

        let mut primary = Vec::new();
        let mut chars = text
            .nfd()
            .filter(|c| !is_combining_mark(*c))
            .flat_map(char::to_lowercase)
            .peekable();
        while let Some(c) = chars.next() {
            if c.is_ascii_digit() {
                let mut digits = String::from(c);
                while let Some(d) = chars.next_if(char::is_ascii_digit) {
                    digits.push(d);
                }
                let digits = digits.trim_start_matches('0').to_string();
                primary.push(CollationUnit::Digits(digits.len(), digits));
            } else if c.is_alphanumeric() {
                primary.push(CollationUnit::Letter(c));
            } else {
                primary.push(CollationUnit::Symbol(c));
            }
        }
        Self(primary)
    }
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut at_word_start = true;
    for c in s.chars() {
        if c.is_alphanumeric() || c == '_' {
            if at_word_start {
                out.extend(c.to_uppercase());
                at_word_start = false;
            } else {
                out.extend(c.to_lowercase());
            }
        } else {
            out.push(c);
            at_word_start = true;
        }
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

const DURATION_UNITS: [(&str, i64); 24] = [
    ("ms", 1),
    ("millisecond", 1),
    ("milliseconds", 1),
    ("s", 1000),
    ("sec", 1000),
    ("secs", 1000),
    ("second", 1000),
    ("seconds", 1000),
    ("m", 60_000),
    ("min", 60_000),
    ("mins", 60_000),
    ("minute", 60_000),
    ("minutes", 60_000),
    ("h", 3_600_000),
    ("hr", 3_600_000),
    ("hrs", 3_600_000),
    ("hour", 3_600_000),
    ("hours", 3_600_000),
    ("d", 86_400_000),
    ("day", 86_400_000),
    ("days", 86_400_000),
    ("w", 604_800_000),
    ("week", 604_800_000),
    ("weeks", 604_800_000),
];

/// Units that are calendar-relative and so cannot be a fixed millisecond span.
const CALENDAR_UNITS: [(&str, i64); 6] = [
    ("M", 1),
    ("month", 1),
    ("months", 1),
    ("y", 12),
    ("year", 12),
    ("years", 12),
];

/// Parse a duration literal such as `"1d"`, `"2w"` or `"1M"`.
///
/// Returns calendar months/years separately because those are not fixed-length;
/// `M` is a month and `m` is a minute, following the Moment.js convention
/// Obsidian documents.
pub fn parse_duration_literal(input: &str) -> Result<Duration> {
    let text = input.trim();
    if text.is_empty() {
        return Ok(Duration::ZERO);
    }
    if let Ok(n) = text.parse::<f64>() {
        // A bare number is milliseconds.
        return Ok(Duration::from_millis(n as i64));
    }

    let bytes = text.as_bytes();
    let mut i = 0;
    let mut millis = 0i64;
    let mut clock_millis = 0i64;
    let mut months = 0i64;
    let mut years = 0i64;
    let mut matched = false;

    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() && bytes[i] != b'-' && bytes[i] != b'+' {
            i += 1;
            continue;
        }
        let start = i;
        if bytes[i] == b'-' || bytes[i] == b'+' {
            i += 1;
        }
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        let Ok(n) = text[start..i].parse::<f64>() else {
            return Err(BasesError::new(format!(
                "Could not parse duration \"{input}\""
            )));
        };
        // Skip whitespace between the number and the unit.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let unit_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphabetic()) {
            i += 1;
        }
        let unit = &text[unit_start..i];
        if unit.is_empty() {
            return Err(BasesError::new(format!(
                "Could not parse duration \"{input}\""
            )));
        }
        if let Some((_, months_per)) = CALENDAR_UNITS.iter().find(|(u, _)| *u == unit) {
            // Saturating, not wrapping: a span this size overflows any date it
            // is added to, and that addition is what reports it.
            if *months_per == 1 {
                months = months.saturating_add(n as i64);
            } else {
                years = years.saturating_add(n as i64);
            }
            matched = true;
            continue;
        }
        let Some((_, mult)) = DURATION_UNITS.iter().find(|(u, _)| *u == unit) else {
            return Err(BasesError::new(format!(
                "Unrecognised duration unit \"{unit}\" in \"{input}\""
            )));
        };
        let span = (n * *mult as f64) as i64;
        millis = millis.saturating_add(span);
        if *mult < 86_400_000 {
            clock_millis = clock_millis.saturating_add(span);
        }
        matched = true;
    }

    if !matched {
        return Err(BasesError::new(format!(
            "Could not parse duration \"{input}\""
        )));
    }
    Ok(Duration {
        millis,
        clock_millis,
        months,
        years,
    })
}

/// Parse a date from the forms Obsidian accepts: `YYYY-MM-DD`,
/// `YYYY-MM-DDTHH:mm[:ss[.fff]]`, and the documented `YYYY-MM-DD HH:mm:ss`.
///
/// This is the ONE parser behind both the frontmatter coercion chain and the
/// `date()` global, because they are the same reader. Measured against Obsidian
/// 1.14.4: `date("2026-01-05T24:00:00")` is `2026-01-06T00:00:00` and
/// `number(date("2026-01-05"))` equals `number("2026-01-05")`.
///
/// The string is read **as written**. Nothing is trimmed, so `" 2026-01-05 "` is
/// not a date; the month and the day must both be TWO digits, so `"2026-1-5"`
/// is not a date either; and the separator is an uppercase `T` or a single
/// space, so `2026-01-05t17:30:00` is not a date.
///
/// The instant is **LOCAL**. `number("2026-01-05")` is `1767567600000`, which is
/// `2026-01-05T00:00:00+01:00` — local midnight, not UTC. The offset is resolved
/// for the parsed date rather than for now, so a January date is not read with
/// a summer offset. An explicit offset in the string decides the INSTANT, and
/// the instant is then read back in local time — `"2026-01-05T17:30:00+02:00"`
/// is 16:30 on a host at UTC+01:00, which is how Obsidian renders it.
///
/// The grammar is narrower than ISO 8601 and the failures are silent. Obsidian
/// answers `isType("date")` true and then renders `0NaN-NaN-NaNTNaN:NaN:NaN`
/// for an out-of-range field, which is a value this type cannot hold, so those
/// strings stay Strings here instead. See `docs/divergences.md` D11.
pub fn parse_date_loose(text: &str) -> Option<BasesDate> {
    let (date_part, time_part) = match text.split_once(['T', ' ']) {
        Some((d, t)) => (d, Some(t)),
        None => (text, None),
    };
    let (year, month, day) = parse_ymd(date_part)?;
    // The first of the month plus (day - 1) days is how a day past the end of
    // the month lands: `"2026-02-30"` is 2026-03-02 and `"2026-06-31"` is
    // 2026-07-01. Same arithmetic Obsidian performs; it is also why a month's
    // own last day survives untouched (`"2026-01-31"` stays 31).
    let first_of_month = NaiveDate::from_ymd_opt(year, month, 1)?;
    let date = first_of_month.checked_add_days(Days::new((day - 1) as u64))?;

    let Some(time_part) = time_part else {
        // A date-only value is LOCAL midnight, which is what `today()` makes
        // too, and it is flagged so `==` compares it by calendar day.
        return local_datetime(&date.and_time(NaiveTime::MIN)).map(|at| BasesDate::new(at, true));
    };

    let (time_part, offset) = split_offset(time_part)?;
    let (hour, minute, second, nanos) = parse_hms(time_part)?;
    // Hour 24 is the one value that rolls over rather than failing: Obsidian
    // accepts `T24:00:00` (as the next day at midnight) but not `T24:30:00`,
    // and not a minute or a second past 59.
    if hour == 24 {
        if minute != 0 || second != 0 || nanos != 0 {
            return None;
        }
    } else if hour > 24 || minute > 59 || second > 59 {
        return None;
    }
    let naive = date
        .and_time(NaiveTime::from_hms_nano_opt(0, minute, second, nanos)?)
        .checked_add_signed(ChronoDuration::hours(i64::from(hour)))?;

    match offset {
        // An explicit offset decides the instant, and the instant is then read
        // in LOCAL time — which is what Obsidian does, because its Date is a
        // JavaScript `Date` with no offset of its own. Measured against 1.14.4:
        // `"2026-01-05T17:30:00+02:00"` renders as 16:30 on a host at UTC+01:00.
        Some(offset) => offset
            .from_local_datetime(&naive)
            .single()
            .map(|at| BasesDate::new(at.with_timezone(&Local).fixed_offset(), false)),
        None => local_datetime(&naive).map(|at| BasesDate::new(at, false)),
    }
}

/// A `YYYY-MM-DD` date, or `None` when it is not one.
///
/// The year must be exactly FOUR digits — `"0000-01-05"` is a date, `"10000-01-05"`
/// is not — and the month and the day must both be exactly TWO digits:
/// Obsidian's own matcher insists on it, so `"2026-1-5"` and `"2026-01-5"` are
/// plain strings rather than dates. Measured against Obsidian 1.14.4.
fn parse_ymd(text: &str) -> Option<(i32, u32, u32)> {
    let mut parts = text.split('-');
    let year_text = parts.next()?;
    if year_text.len() != 4 || !year_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let month_text = parts.next()?;
    let day_text = parts.next()?;
    if parts.next().is_some() || month_text.len() != 2 || day_text.len() != 2 {
        return None;
    }
    let year: i32 = year_text.parse().ok()?;
    let month: u32 = month_text.parse().ok()?;
    let day: u32 = day_text.parse().ok()?;
    // A month past 12 or a day past 31 is not a date at all here. Obsidian
    // recognises it and then produces an invalid one (see [`parse_date_loose`]).
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

/// A `HH:mm[:ss[.f…]]` time as `(hour, minute, second, nanos)`.
///
/// The minutes are MANDATORY — `"2026-01-05T17"` is not a date — and the hour,
/// the minute and the second are all exactly TWO digits: `"T7:30"`, `"T17:5"`
/// and `"T17:30:5"` are plain strings. A fractional second is kept because
/// Obsidian keeps it (`"…T17:30:00.500"` is 500 ms later) but it is truncated to
/// milliseconds, which is all a date carries.
fn parse_hms(text: &str) -> Option<(u32, u32, u32, u32)> {
    // Digits only, checked before anything is counted or parsed: `u32::parse`
    // accepts a sign, and `+7:30` is not a time.
    if !text
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b':' | b'.'))
    {
        return None;
    }
    let (hour_text, rest) = text.split_once(':')?;
    if hour_text.len() != 2 {
        return None;
    }
    let (minute_text, seconds_text) = match rest.split_once(':') {
        Some((m, s)) => (m, Some(s)),
        None => (rest, None),
    };
    if minute_text.len() != 2 {
        return None;
    }
    let (seconds_text, nanos) = match seconds_text {
        None => ("0", 0),
        Some(text) => {
            // The seconds are two digits, and an optional fraction follows a
            // dot. A plain `"00"` has no dot at all, so the fraction is only
            // looked for when there is one.
            match text.split_once('.') {
                None => {
                    if text.len() != 2 {
                        return None;
                    }
                    (text, 0)
                }
                Some((s, frac)) => {
                    if s.len() != 2 {
                        return None;
                    }
                    // Nine digits is a nanosecond, past which nothing is kept. A
                    // longer fraction is still a date rather than an overflow.
                    let digits: String = frac
                        .chars()
                        .take_while(char::is_ascii_digit)
                        .take(9)
                        .collect();
                    if digits.is_empty() {
                        return None;
                    }
                    // The fraction is scaled to NANOSECONDS: `.5` is half a
                    // second, so the digits are padded out to nine. A date
                    // exposes milliseconds, so the rest is not observable.
                    let scaled = format!("{:0<9}", digits);
                    (s, scaled.parse().ok()?)
                }
            }
        }
    };
    Some((
        hour_text.parse().ok()?,
        minute_text.parse().ok()?,
        seconds_text.parse().ok()?,
        nanos,
    ))
}

/// Split a trailing UTC offset off a time, if it carries one.
///
/// The offset is `Z` or `±HH`, `±HH:MM` and `±HHMM`. Anything else fails the
/// whole parse rather than being read as a local time, because Obsidian's own
/// matcher accepts the shapes and rejects the values: `"…T17:30:00+2"` is not a
/// date, while `"…T17:30:00+05:99"` is one and invalid.
fn split_offset(time_part: &str) -> Option<(&str, Option<FixedOffset>)> {
    if let Some(stripped) = time_part.strip_suffix('Z') {
        return Some((stripped, FixedOffset::east_opt(0)));
    }
    // The offset starts at the sign, which cannot appear in a time otherwise.
    // A time with NO sign carries no offset and is read as local time.
    let Some(sign_at) = time_part.rfind(['+', '-']) else {
        return Some((time_part, None));
    };
    let (time, offset_text) = time_part.split_at(sign_at);
    let sign: i32 = if offset_text.starts_with('-') { -1 } else { 1 };
    let digits = &offset_text[1..];
    // Before anything is sliced by position: a multi-byte character would put
    // the split inside it.
    if !digits.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        return None;
    }
    let (hours_text, minutes_text) = match digits.split_once(':') {
        Some((h, m)) if h.len() == 2 && m.len() == 2 => (h, m),
        _ if digits.len() == 4 => (&digits[..2], &digits[2..]),
        // A bare `±HH` is accepted; a single digit, or three, is not a date.
        _ if digits.len() == 2 => (digits, "0"),
        _ => return None,
    };
    let hours: i32 = hours_text.parse().ok()?;
    let minutes: i32 = minutes_text.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    Some((
        time,
        FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60)),
    ))
}

fn relative_time(d: &BasesDate, now_millis: i64) -> String {
    let delta = now_millis - d.millis();
    let human = human_duration(delta);
    if delta >= 0 {
        format!("{human} ago")
    } else {
        format!("in {human}")
    }
}

fn human_duration(ms: i64) -> String {
    Duration::from_millis(ms).to_string()
}

/// Moment-style date formatting.
///
/// Every token Moment defines that does not depend on a locale's own layout
/// (`L`, `LT`). Tokens are tried longest first, `[literal]` is copied through,
/// and a character that starts no token passes through as itself. Measured
/// token by token on 1.16.2.
pub fn format_date(d: &BasesDate, pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        if c == '['
            && let Some(close) = rest.find(']')
        {
            out.push_str(&rest[1..close]);
            rest = &rest[close + 1..];
            continue;
        }
        let token = DATE_TOKENS
            .iter()
            .find(|token| rest.starts_with(**token))
            .copied();
        match token {
            Some(token) => {
                out.push_str(&date_token(d, token));
                rest = &rest[token.len()..];
            }
            None => {
                // One CHARACTER, not one byte, so a literal é stays intact.
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// Longest first within each letter, because the first match wins.
const DATE_TOKENS: [&str; 41] = [
    "YYYY", "YY", "Y", "Qo", "Q", "MMMM", "MMM", "MM", "Mo", "M", "DDDD", "DDD", "DD", "Do", "D",
    "dddd", "ddd", "dd", "d", "E", "e", "WW", "W", "ww", "w", "HH", "H", "hh", "h", "kk", "k",
    "mm", "m", "ss", "s", "SSS", "A", "a", "X", "x", "Z",
];

fn date_token(d: &BasesDate, token: &str) -> String {
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const WEEKDAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    let dt = d.at;
    let month = MONTHS[dt.month0() as usize];
    let weekday_index = dt.weekday().num_days_from_sunday();
    let weekday = WEEKDAYS[weekday_index as usize];
    let quarter = dt.month0() / 3 + 1;
    let hour12 = match dt.hour() % 12 {
        0 => 12,
        hour => hour,
    };
    let hour24 = match dt.hour() {
        0 => 24,
        hour => hour,
    };
    // Moment's default locale starts the week on Sunday and calls the week
    // holding 1 January week 1.
    let first_weekday = (weekday_index + 371 - dt.ordinal0()) % 7;
    let week = (dt.ordinal0() + first_weekday) / 7 + 1;
    // The last days of December belong to week 1 of the year they run into.
    let to_next_year = NaiveDate::from_ymd_opt(dt.year(), 12, 31)
        .map_or(7, |last| last.ordinal() - dt.ordinal() + 1);
    let week = if weekday_index + to_next_year <= 6 {
        1
    } else {
        week
    };

    match token {
        "YYYY" => format!("{:04}", dt.year()),
        "YY" => format!("{:02}", dt.year().rem_euclid(100)),
        "Y" => dt.year().to_string(),
        "Q" => quarter.to_string(),
        "Qo" => ordinal(quarter),
        "MMMM" => month.to_string(),
        "MMM" => month[..3].to_string(),
        "MM" => format!("{:02}", dt.month()),
        "Mo" => ordinal(dt.month()),
        "M" => dt.month().to_string(),
        "DDDD" => format!("{:03}", dt.ordinal()),
        "DDD" => dt.ordinal().to_string(),
        "DD" => format!("{:02}", dt.day()),
        "Do" => ordinal(dt.day()),
        "D" => dt.day().to_string(),
        "dddd" => weekday.to_string(),
        "ddd" => weekday[..3].to_string(),
        "dd" => weekday[..2].to_string(),
        "d" | "e" => weekday_index.to_string(),
        "E" => dt.weekday().number_from_monday().to_string(),
        "WW" => format!("{:02}", dt.iso_week().week()),
        "W" => dt.iso_week().week().to_string(),
        "ww" => format!("{week:02}"),
        "w" => week.to_string(),
        "HH" => format!("{:02}", dt.hour()),
        "H" => dt.hour().to_string(),
        "hh" => format!("{hour12:02}"),
        "h" => hour12.to_string(),
        "kk" => format!("{hour24:02}"),
        "k" => hour24.to_string(),
        "mm" => format!("{:02}", dt.minute()),
        "m" => dt.minute().to_string(),
        "ss" => format!("{:02}", dt.second()),
        "s" => dt.second().to_string(),
        "SSS" => format!("{:03}", d.millisecond()),
        "A" => if dt.hour() < 12 { "AM" } else { "PM" }.to_string(),
        "a" => if dt.hour() < 12 { "am" } else { "pm" }.to_string(),
        "X" => dt.timestamp().to_string(),
        "x" => d.millis().to_string(),
        "Z" => dt.offset().to_string(),
        other => other.to_string(),
    }
}

/// `1st`, `2nd`, `3rd`, `4th`, and `11th` to `13th`.
fn ordinal(n: u32) -> String {
    let suffix = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn g_if(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let cond = arg(args, 0);
    if cond.is_truthy() {
        Ok(arg(args, 1))
    } else {
        Ok(arg(args, 2))
    }
}

fn g_number(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let v = arg(args, 0);
    Ok(match &v {
        BasesValue::Date(d) => BasesValue::Number(d.millis() as f64),
        BasesValue::Duration(d) => BasesValue::Number(d.millis as f64),
        BasesValue::Bool(b) => BasesValue::Number(if *b { 1.0 } else { 0.0 }),
        BasesValue::Number(n) => BasesValue::Number(*n),
        BasesValue::String(s) => match parse_float(s) {
            Some(n) => BasesValue::Number(n),
            None => {
                return Err(
                    BasesError::new(format!("number() could not convert \"{s}\""))
                        .with_construct("number"),
                );
            }
        },
        BasesValue::List(_) => {
            return Err(BasesError::new("number() does not accept a List").with_construct("number"));
        }
        _ => BasesValue::Number(0.0),
    })
}

/// JavaScript's `parseFloat`, which is what `number()` reads a string with.
///
/// The longest numeric PREFIX counts, so `"12abc"` is 12 and `"1,000"` is 1.
/// Rust's own parser is no stand-in: it refuses both, and reads `"nan"` and
/// `"inf"`, which are not numbers here. Measured on 1.16.2.
fn parse_float(text: &str) -> Option<f64> {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let digits = |from: usize| {
        let run = bytes[from..].iter().take_while(|b| b.is_ascii_digit());
        from + run.count()
    };
    let start = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    if text[start..].starts_with("Infinity") {
        return text[..start + "Infinity".len()].parse().ok();
    }
    let whole = digits(start);
    let mut end = whole;
    let mut any = whole > start;
    if bytes.get(end) == Some(&b'.') {
        let fraction = digits(end + 1);
        any |= fraction > end + 1;
        end = fraction;
    }
    if !any {
        return None;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > end + 1 + sign {
            end = exponent;
        }
    }
    text[..end].parse().ok()
}

fn g_string(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::String(arg(args, 0).to_display_string()))
}

fn g_list(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    match args.first() {
        None => Ok(BasesValue::List(Vec::new())),
        Some(BasesValue::List(items)) => Ok(BasesValue::List(items.clone())),
        Some(BasesValue::Null) => Ok(BasesValue::List(Vec::new())),
        Some(other) => Ok(BasesValue::List(vec![other.clone()])),
    }
}

fn g_min(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let nums = collect_numbers(args, "min")?;
    Ok(nums
        .into_iter()
        .reduce(f64::min)
        .map(BasesValue::Number)
        .unwrap_or(BasesValue::Null))
}

fn g_max(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let nums = collect_numbers(args, "max")?;
    Ok(nums
        .into_iter()
        .reduce(f64::max)
        .map(BasesValue::Number)
        .unwrap_or(BasesValue::Null))
}

fn collect_numbers(args: &[BasesValue], fn_name: &str) -> Result<Vec<f64>> {
    let mut out = Vec::with_capacity(args.len());
    for a in args {
        match to_number_loose(a) {
            Some(n) => out.push(n),
            None => {
                return Err(BasesError::new(format!(
                    "Type error in \"{fn_name}\", parameter expects Number, given {}",
                    describe(a)
                ))
                .with_construct(fn_name));
            }
        }
    }
    Ok(out)
}

fn g_date(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(match arg(args, 0) {
        BasesValue::Date(d) => BasesValue::Date(d),
        BasesValue::String(s) => match parse_date_loose(&s) {
            Some(d) => BasesValue::Date(d),
            // An unparseable string is NULL, not an error. Measured against
            // Obsidian 1.14.4: `date("hello")`, `date(" 2026-01-05 ")` and
            // `date("2026-1-5")` all answer `isType("null")` true, while a
            // genuinely wrong receiver still errors.
            None => BasesValue::Null,
        },
        // A number outside the representable range is no date at all, which is
        // the answer an unparseable string gets.
        BasesValue::Number(n) => {
            BasesDate::local_from_millis(n as i64).map_or(BasesValue::Null, BasesValue::Date)
        }
        BasesValue::Null => BasesValue::Null,
        other => {
            return Err(
                BasesError::new(format!("date() cannot convert {}", describe(&other)))
                    .with_construct("date"),
            );
        }
    })
}

fn g_duration(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(match arg(args, 0) {
        BasesValue::Duration(d) => BasesValue::Duration(d),
        BasesValue::String(s) => BasesValue::Duration(parse_duration_literal(&s)?),
        BasesValue::Number(n) => BasesValue::Duration(Duration::from_millis(n as i64)),
        other => {
            return Err(
                BasesError::new(format!("duration() cannot convert {}", describe(&other)))
                    .with_construct("duration"),
            );
        }
    })
}

fn g_today(_args: &[BasesValue], ctx: &EvalContext) -> Result<BasesValue> {
    // Taken from the same clock as `now()` so a single query cannot straddle
    // midnight and produce a `today` later than a `now`.
    Ok(BasesValue::Date(start_of_day(&ctx.clock)))
}

fn g_now(_args: &[BasesValue], ctx: &EvalContext) -> Result<BasesValue> {
    // The context's own instant, not a rebuild from millis: rebuilding
    // re-bodies the instant to UTC, and then `now()`'s calendar fields and
    // `today()`'s disagree for the hours where the local and UTC dates differ.
    Ok(BasesValue::Date(ctx.clock.clone()))
}

fn g_random(_args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    // Deterministic per query: a random column that changes on every render
    // would make a sorted view unstable, which is worse than a weak PRNG.
    Ok(BasesValue::Number(0.0))
}

fn g_escape_html(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::String(escape_html(
        &arg(args, 0).to_display_string(),
    )))
}

fn g_html(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::String(arg(args, 0).to_display_string()))
}

fn g_icon(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::String(format!(
        ":{}:",
        arg(args, 0).to_display_string()
    )))
}

fn g_image(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(match arg(args, 0) {
        BasesValue::Link { target, .. } => BasesValue::String(format!("![[{target}]]")),
        other => BasesValue::String(other.to_display_string()),
    })
}

fn g_link(args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let target = arg(args, 0);
    if matches!(target, BasesValue::Null) {
        return Err(BasesError::new("link() requires a target").with_construct("link"));
    }
    let display = match args.get(1) {
        None | Some(BasesValue::Null) => None,
        Some(v) => Some(v.to_display_string()),
    };
    Ok(match target {
        BasesValue::File(f) => BasesValue::Link {
            resolved: Some(f.path.clone()),
            target: f.path.clone(),
            display,
        },
        BasesValue::Link {
            target,
            display: existing,
            resolved,
        } => BasesValue::Link {
            target: target.clone(),
            display: display.or_else(|| existing.clone()),
            resolved: resolved.clone(),
        },
        other => BasesValue::Link {
            target: other.to_display_string(),
            display,
            resolved: None,
        },
    })
}

fn g_file(args: &[BasesValue], ctx: &EvalContext) -> Result<BasesValue> {
    let v = arg(args, 0);
    match &v {
        BasesValue::File(_) => Ok(v),
        BasesValue::Link {
            resolved, target, ..
        } => {
            let path = resolved.as_deref().unwrap_or(target);
            Ok(match (ctx.file.accessors.resolve)(path) {
                Some(f) => BasesValue::File(Arc::new(f)),
                None => BasesValue::Null,
            })
        }
        BasesValue::String(s) => Ok(match (ctx.file.accessors.resolve)(s) {
            Some(f) => BasesValue::File(Arc::new(f)),
            None => BasesValue::Null,
        }),
        _ => Ok(BasesValue::Null),
    }
}

/// The clock, taken once per query and carried on the context.
///
/// NOT `file.mtime`: a note's modification time is a property of the note. Using
/// it here made `today()` the day the CURRENT ROW was last edited, so two rows
/// could disagree about the day and `file.mtime == today()` was true by
/// construction. [`EvalContext::clock`] is the one instant the whole query sees.
fn now_millis(ctx: &EvalContext) -> Result<i64> {
    Ok(ctx.clock.millis())
}

fn start_of_day(clock: &BasesDate) -> BasesDate {
    // Local midnight, matching the `dateOnly` semantics of a parsed date-only
    // string: `today()` IS a date-only value, which is why it compares equal to
    // every datetime on the same day.
    //
    // The OFFSET comes from the clock value, not from a rebuild: `DateTime::
    // from_timestamp_millis` is always UTC, so rebuilding a local mtime would
    // reinterpret it in UTC and `today()` would name the neighbouring day
    // whenever the local and UTC dates differ.
    let midnight = clock.at.naive_local().date().and_time(NaiveTime::MIN);
    // Through the wall clock rather than the clock's own offset: on the day the
    // clocks change, midnight and now have different offsets.
    let at = clock
        .at_wall_clock(midnight)
        .map_or_else(|| clock.at, |start| start.at);
    BasesDate::new(at, true)
}

fn m_to_string(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    // D10: null stringifies to "null" here, unlike a null CELL (rendered empty).
    match target {
        BasesValue::Null => Ok(BasesValue::String("null".to_string())),
        other => Ok(BasesValue::String(other.to_display_string())),
    }
}

fn m_is_truthy(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::Bool(target.is_truthy()))
}

fn m_is_type(target: &BasesValue, args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    // Obsidian's `isType` takes a type name and walks the value's prototype
    // chain, so a URL answers "url", "string" and "any" alike. The names are
    // "string", "number", "boolean", "list", "date", "duration", "link",
    // "file", "object", "null", "url" and "any".
    let want = arg(args, 0).to_display_string();
    Ok(BasesValue::Bool(receiver_type(target).is_type(&want)))
}

fn m_is_empty(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::Bool(match target {
        BasesValue::Null => true,
        BasesValue::List(items) => items.is_empty(),
        BasesValue::String(s) => s.is_empty(),
        // A tag is never empty: it always carries at least its `#`.
        BasesValue::Tag(_) => false,
        BasesValue::Number(n) => n.is_nan(),
        BasesValue::Bool(_) => false,
        // A Date is never "empty" -- Obsidian defines date.isEmpty() as always
        // false, even when the underlying property is absent.
        BasesValue::Date(_) | BasesValue::Link { .. } | BasesValue::File(_) => false,
        BasesValue::Duration(d) => d.millis == 0 && d.months == 0 && d.years == 0,
        BasesValue::Namespace(m) => m.is_empty(),
        // A URL is never "empty": it has a scheme and a host by construction.
        BasesValue::Url { text } => text.is_empty(),
        BasesValue::Regex(_) => false,
    }))
}

// Obsidian's measured case-rule table is under "Behaviour probes" in
// docs/divergences.md: contains folds, startsWith and endsWith do not.
fn str_contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

// The empty-needle guard is on `contains` alone; containsAll("") is true.
fn str_contains(haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && str_contains_ci(haystack, needle)
}

fn m_str_contains(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let haystack = as_str(target, "contains")?;
    let Some(needle) = required_arg(args, 0, "contains")? else {
        return Ok(BasesValue::Null);
    };
    let BasesValue::String(n) = needle else {
        return Err(BasesError::new(format!(
            "Type error in \"contains\", parameter \"value\". Expected String not, given {}.",
            describe(needle)
        ))
        .with_construct("contains"));
    };
    Ok(BasesValue::Bool(str_contains(&haystack, n.as_str())))
}

fn m_str_contains_all(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "containsAll")?;
    let Some(values) = required_variadic(args) else {
        return Ok(BasesValue::Null);
    };
    Ok(BasesValue::Bool(values.iter().all(
        |a| matches!(a, BasesValue::String(n) if str_contains_ci(&s, n.as_str())),
    )))
}

fn m_str_contains_any(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "containsAny")?;
    let Some(values) = required_variadic(args) else {
        return Ok(BasesValue::Null);
    };
    Ok(BasesValue::Bool(values.iter().any(
        |a| matches!(a, BasesValue::String(n) if str_contains_ci(&s, n.as_str())),
    )))
}

fn m_str_starts_with(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "startsWith")?;
    let Some(query) = required_arg(args, 0, "startsWith")? else {
        return Ok(BasesValue::Null);
    };
    let BasesValue::String(query) = query else {
        return Err(BasesError::new(format!(
            "Type error in \"startsWith\", parameter expects String, given {}",
            describe(query)
        ))
        .with_construct("startsWith"));
    };
    Ok(BasesValue::Bool(s.starts_with(query.as_str())))
}

/// `endsWith` is CASE-SENSITIVE, unlike `contains`.
///
/// See [`m_str_starts_with`]; the two agree with each other and disagree with
/// `contains` in the same way.
fn m_str_ends_with(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "endsWith")?;
    let Some(query) = required_arg(args, 0, "endsWith")? else {
        return Ok(BasesValue::Null);
    };
    let BasesValue::String(query) = query else {
        return Err(BasesError::new(format!(
            "Type error in \"endsWith\", parameter expects String, given {}",
            describe(query)
        ))
        .with_construct("endsWith"));
    };
    Ok(BasesValue::Bool(s.ends_with(query.as_str())))
}

fn m_str_lower(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::String(as_str(target, "lower")?.to_lowercase()))
}

fn m_str_title(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::String(title_case(&as_str(target, "title")?)))
}

fn m_str_trim(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::String(
        as_str(target, "trim")?.trim().to_string(),
    ))
}

fn m_str_reverse(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::String(
        as_str(target, "reverse")?.chars().rev().collect(),
    ))
}

fn m_str_repeat(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "repeat")?;
    let Some(count) = required_arg(args, 0, "repeat")? else {
        return Ok(BasesValue::Null);
    };
    let n = to_number_loose(count).unwrap_or(0.0);
    let count = n.max(0.0).floor() as usize;
    // Refused before it is built rather than shortened: a silently truncated
    // string is a wrong answer that looks like a right one.
    ValueBudget::new("repeat").spend_units(s.len().saturating_mul(count))?;
    Ok(BasesValue::String(s.repeat(count)))
}

fn m_str_slice(target: &BasesValue, args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let s: Vec<char> = as_str(target, "slice")?.chars().collect();
    let Some(start) = required_arg(args, 0, "slice")? else {
        return Ok(BasesValue::Null);
    };
    let start = clamp_index(to_number_loose(start).unwrap_or(0.0), s.len());
    let end =
        optional_arg(args, 1).map(|e| clamp_index(to_number_loose(e).unwrap_or(0.0), s.len()));
    let slice: String = match end {
        Some(e) if e > start => s[start..e].iter().collect(),
        Some(_) => String::new(),
        None => s[start..].iter().collect(),
    };
    Ok(BasesValue::String(slice))
}

/// A JS-style index: negatives count from the end, out of range clamps.
fn clamp_index(n: f64, len: usize) -> usize {
    if n.is_nan() {
        return 0;
    }
    let n = n.trunc();
    if n < 0.0 {
        let from_end = len as f64 + n;
        if from_end < 0.0 { 0 } else { from_end as usize }
    } else if n as usize > len {
        len
    } else {
        n as usize
    }
}

fn m_str_split(target: &BasesValue, args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let s = as_str(target, "split")?;
    let Some(sep) = required_arg(args, 0, "split")? else {
        return Ok(BasesValue::Null);
    };
    let limit = optional_arg(args, 1).and_then(to_number_loose);
    // Truncated toward zero, and a negative count is none.
    let wanted = limit.map_or(usize::MAX, |n| n.max(0.0) as usize);
    // One past the cap is enough to know the list was too long.
    let take = wanted.min(MAX_LIST_ELEMENTS + 1);
    let owned = |part: &str| BasesValue::String(part.to_string());
    let parts: Vec<BasesValue> = match sep {
        BasesValue::String(sep) if sep.is_empty() => s
            .chars()
            .take(take)
            .map(|c| BasesValue::String(c.to_string()))
            .collect(),
        BasesValue::String(sep) => s.split(sep.as_str()).take(take).map(owned).collect(),
        BasesValue::Regex(sep) => compile_regex(sep)?
            .split(&s)
            .take(take)
            .map(owned)
            .collect(),
        other => {
            return Err(BasesError::new(format!(
                "Type error in \"split\", separator expects String, given {}",
                describe(other)
            ))
            .with_construct("split"));
        }
    };
    if parts.len() > MAX_LIST_ELEMENTS {
        return Err(too_many_elements("split"));
    }
    Ok(BasesValue::List(parts))
}

/// `replace` accepts a String or a regex literal. The replacement supports `$1`
/// capture references, which is how real vaults reorder names.
fn m_str_replace(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = as_str(target, "replace")?;
    let Some(pattern) = required_arg(args, 0, "replace")? else {
        return Ok(BasesValue::Null);
    };
    let Some(replacement) = required_arg(args, 1, "replace")? else {
        return Ok(BasesValue::Null);
    };
    let replacement = replacement.to_display_string();
    match pattern {
        // An empty needle matches nothing here. Measured on 1.16.2:
        // `"ab".replace("", "-")` is "ab".
        BasesValue::String(pat) if pat.is_empty() => Ok(BasesValue::String(s)),
        BasesValue::String(pat) => {
            let matches = s.matches(pat.as_str()).count();
            ValueBudget::new("replace")
                .spend_units(s.len() + matches.saturating_mul(replacement.len()))?;
            Ok(BasesValue::String(s.replace(pat.as_str(), &replacement)))
        }
        BasesValue::Regex(pattern) => replace_regex(&s, pattern, &replacement),
        other => Err(BasesError::new(format!(
            "Type error in \"replace\", pattern expects String or RegExp, given {}",
            describe(other)
        ))
        .with_construct("replace")),
    }
}

thread_local! {
    static REGEX_CACHE: std::cell::RefCell<Vec<(RegexLiteral, Rc<regex::Regex>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

const REGEX_CACHE_LIMIT: usize = 32;

/// A regex literal, compiled and kept in a small most-recently-used list.
///
/// The lexer already compiled it once to reject a bad pattern, but the AST keeps
/// only its text, and a column applies one literal to every note in the vault.
///
/// Shared by `Rc` and not cloned: a cloned `Regex` starts with no scratch space,
/// and would allocate it again for every row.
fn compile_regex(literal: &RegexLiteral) -> Result<Rc<regex::Regex>> {
    REGEX_CACHE.with_borrow_mut(|cache| {
        if let Some(at) = cache.iter().position(|(known, _)| known == literal) {
            let entry = cache.remove(at);
            let compiled = Rc::clone(&entry.1);
            cache.push(entry);
            return Ok(compiled);
        }
        let compiled = regex::Regex::new(&literal.to_pattern())
            .map_err(|e| BasesError::new(format!("Invalid regular expression: {e}")))?;
        let compiled = Rc::new(compiled);
        cache.push((literal.clone(), Rc::clone(&compiled)));
        if cache.len() > REGEX_CACHE_LIMIT {
            cache.remove(0);
        }
        Ok(compiled)
    })
}

/// JavaScript's `String.replace` with a regex: the first match only, unless the
/// literal carries `g`.
fn replace_regex(text: &str, pattern: &RegexLiteral, replacement: &str) -> Result<BasesValue> {
    let compiled = compile_regex(pattern)?;
    let limit = if pattern.flags.contains('g') {
        usize::MAX
    } else {
        1
    };
    let mut budget = ValueBudget::new("replace");
    budget.spend_units(text.len())?;
    let mut out = String::with_capacity(text.len());
    let mut tail = 0;
    for found in compiled.captures_iter(text).take(limit) {
        let whole = found.get(0).expect("group 0 is the match");
        out.push_str(&text[tail..whole.start()]);
        expand_replacement(replacement, &found, &mut out, &mut budget)?;
        tail = whole.end();
    }
    out.push_str(&text[tail..]);
    Ok(BasesValue::String(out))
}

/// Expand `$1`, `$&` and `$$` as JavaScript does.
///
/// Not `Captures::expand`: the `regex` crate reads `$1st` as a group NAMED
/// `1st` and drops it, where JavaScript reads group 1 followed by `st`.
fn expand_replacement(
    template: &str,
    found: &regex::Captures<'_>,
    out: &mut String,
    budget: &mut ValueBudget,
) -> Result<()> {
    // Spent before each push: `$&` repeated in the template multiplies a long
    // match, so one expansion alone can outgrow the limit.
    let mut push = |text: &str| -> Result<()> {
        budget.spend_units(text.len())?;
        out.push_str(text);
        Ok(())
    };
    let group = |digits: &str| {
        digits
            .parse::<usize>()
            .ok()
            .filter(|n| (1..found.len()).contains(n))
    };
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        push(&rest[..at])?;
        let after = &rest[at + 1..];
        let digits = after.bytes().take(2).take_while(u8::is_ascii_digit).count();
        // Two digits when that group exists, one otherwise.
        let numbered = (1..=digits)
            .rev()
            .find_map(|len| group(&after[..len]).map(|n| (n, len)));
        rest = if let Some(after) = after.strip_prefix('$') {
            push("$")?;
            after
        } else if let Some(after) = after.strip_prefix('&') {
            push(&found[0])?;
            after
        } else if let Some((n, len)) = numbered {
            push(found.get(n).map_or("", |m| m.as_str()))?;
            &after[len..]
        } else {
            push("$")?;
            after
        };
    }
    push(rest)
}

fn m_regex_matches(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::Regex(pattern) = target else {
        return Ok(BasesValue::Null);
    };
    let Some(text) = required_arg(args, 0, "matches")? else {
        return Ok(BasesValue::Null);
    };
    let text = as_str(text, "matches")?;
    Ok(BasesValue::Bool(compile_regex(pattern)?.is_match(&text)))
}

fn m_str_as_file(
    target: &BasesValue,
    _args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    // Only a plain String has `asFile`. A URL has no such method at all
    // (measured against Obsidian 1.14.4: `url.asFile()` is a hard error), and
    // a Link has its own `asFile`, which resolves the link's target.
    let BasesValue::String(s) = target else {
        return Err(BasesError::new(format!(
            "Type error in \"asFile\", parameter expects String, given {}",
            describe(target)
        ))
        .with_construct("asFile"));
    };
    Ok(match (ctx.file.accessors.resolve)(s) {
        Some(f) => BasesValue::File(Arc::new(f)),
        None => BasesValue::Null,
    })
}

fn m_num_abs(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::Number(as_number(target, "abs")?.abs()))
}
fn m_num_ceil(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    Ok(BasesValue::Number(as_number(target, "ceil")?.ceil()))
}
fn m_num_floor(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::Number(as_number(target, "floor")?.floor()))
}

/// JavaScript's `Math.round`: a half goes UP, so `(2.5).round()` is 3 and
/// `(-2.5).round()` is -2. Measured on 1.16.2.
///
/// Only a POSITIVE digit count scales: Obsidian computes
/// `Math.round(x * 10^digits) / 10^digits` when `digits > 0` and plain
/// `Math.round(x)` otherwise, so `(12.5).round(-1)` is 13, not 10.
fn m_num_round(target: &BasesValue, args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let value = as_number(target, "round")?;
    let digits = to_number_loose(&arg(args, 0)).unwrap_or(0.0);
    let factor = if digits > 0.0 {
        10f64.powi(digits as i32)
    } else {
        1.0
    };
    let scaled = value * factor;
    // Past the precision of a double there is nothing to round.
    if factor == 0.0 || !scaled.is_finite() {
        return Ok(BasesValue::Number(value));
    }
    let floor = scaled.floor();
    let rounded = if scaled - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    Ok(BasesValue::Number(rounded / factor))
}

fn m_num_to_fixed(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let digits = to_number_loose(&arg(args, 0)).unwrap_or(0.0).trunc();
    // JavaScript's own range and wording, which Obsidian passes through.
    if !(0.0..=100.0).contains(&digits) {
        return Err(
            BasesError::new("toFixed() digits argument must be between 0 and 100")
                .with_construct("toFixed"),
        );
    }
    let value = as_number(target, "toFixed")?;
    Ok(BasesValue::String(to_fixed(value, digits as usize)))
}

/// JavaScript's `Number.prototype.toFixed`: an exact half rounds away from zero, so `(2.5).toFixed(0)`
/// is `3`, where Rust's formatter rounds it to the even `2`. Measured on 1.16.2.
fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() || value.abs() >= 1e21 {
        return format_number(value);
    }
    if value == 0.0 {
        return format!("{:.digits$}", 0.0);
    }
    let away_from_zero = if value > 0.0 {
        value.next_up()
    } else {
        value.next_down()
    };
    let rounded = if is_exact_half(value, digits) {
        away_from_zero
    } else {
        value
    };
    format!("{rounded:.digits$}")
}

fn is_exact_half(value: f64, digits: usize) -> bool {
    const LONGEST_F64_FRACTION: usize = 1074;
    let exact = format!("{value:.LONGEST_F64_FRACTION$}");
    exact
        .split_once('.')
        .and_then(|(_, fraction)| fraction.get(digits..))
        .is_some_and(|rest| rest.trim_end_matches('0') == "5")
}

fn as_number(v: &BasesValue, fn_name: &str) -> Result<f64> {
    match v {
        BasesValue::Number(n) => Ok(*n),
        other => Err(BasesError::new(format!(
            "Type error in \"{fn_name}\", parameter expects Number, given {}",
            describe(other)
        ))
        .with_construct(fn_name)),
    }
}

fn m_list_contains(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "contains")?;
    let needle = args
        .first()
        .ok_or_else(|| not_enough_arguments("contains"))?;
    // The needle is COMPARED, never answered with null (D12): `contains` takes
    // the `text` union, whose type list is `Any`, and the list's own `includes`
    // compares with loose equality. So no needle type is a type error either.
    // A Date used to fall into one; Obsidian compares it by the same day rule
    // `==` uses, so it reaches `dates_equal` through this path too.
    Ok(BasesValue::Bool(
        items.iter().any(|item| loose_equals(item, needle, ctx)),
    ))
}

/// Whether a list holds a tag matching the needle.
///
/// Obsidian's `contains` on a TAG LIST is a tag match, not an equality: it is
/// case-insensitive, it accepts the needle with or without its `#`, and it
/// matches on a `/` boundary so `project` matches `#project/alpha` while `proj`
/// matches nothing. Measured against Obsidian 1.14.4.
///
/// A list that holds no tags at all falls back to the ordinary equality rule,
/// so `plain.contains("alpha")` behaves like any other list.
fn list_has_tag(items: &[BasesValue], needle: &BasesValue) -> Option<bool> {
    let needle_text = match needle {
        BasesValue::String(text) => text.clone(),
        BasesValue::Tag(text) => text.clone(),
        _ => return None,
    };
    if needle_text.is_empty() {
        // An empty needle never matches a tag.
        return Some(false);
    }
    let tags: Vec<&str> = items.iter().filter_map(BasesValue::as_tag).collect();
    if tags.is_empty() {
        return None;
    }
    Some(
        tags.iter()
            .any(|tag| crate::value::tag_matches(tag, &needle_text)),
    )
}

/// Whether a list holds the needle, by the tag rule if it holds tags and by
/// loose equality otherwise.
fn list_includes(items: &[BasesValue], needle: &BasesValue, ctx: &EvalContext) -> bool {
    list_has_tag(items, needle)
        .unwrap_or_else(|| items.iter().any(|item| loose_equals(item, needle, ctx)))
}

/// The needles of a `containsAll`/`containsAny` call.
///
/// Obsidian's list `containsAll` and `containsAny` take either a list of needles
/// or one list to expand: the body is `if (1 === args.length && args[0]
/// instanceof List)` then walk its elements, else walk the arguments. Measured
/// against Obsidian 1.14.4: `tags.containsAll(["project"])` is TRUE, which our
/// varargs-only reading got wrong because a one-element list of a bare string is
/// not loose-equal to a tag.
fn needles(args: &[BasesValue]) -> Vec<&BasesValue> {
    match args {
        [BasesValue::List(items)] => items.iter().collect(),
        _ => args.iter().collect(),
    }
}

fn m_tag_list_contains(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "contains")?;
    let needle = arg(args, 0);
    if let Some(hit) = list_has_tag(items, &needle) {
        return Ok(BasesValue::Bool(hit));
    }
    m_list_contains(target, args, ctx)
}

fn m_list_contains_all(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "containsAll")?;
    Ok(BasesValue::Bool(
        needles(args)
            .iter()
            .all(|needle| list_includes(items, needle, ctx)),
    ))
}

fn m_list_contains_any(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "containsAny")?;
    Ok(BasesValue::Bool(
        needles(args)
            .iter()
            .any(|needle| list_includes(items, needle, ctx)),
    ))
}

fn m_list_join(target: &BasesValue, args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let items = as_list(target, "join")?;
    let sep = match args.first() {
        None | Some(BasesValue::Null) => String::new(),
        Some(v) => v.to_display_string(),
    };
    let mut budget = ValueBudget::new("join");
    budget.spend_units(sep.len().saturating_mul(items.len()))?;
    let mut out = String::new();
    for (i, item) in items.iter().enumerate() {
        budget.spend(item)?;
        let text = item.element_text();
        // A map's text can outweigh the map.
        budget.spend_units(text.len())?;
        if i > 0 {
            out.push_str(&sep);
        }
        out.push_str(&text);
    }
    Ok(BasesValue::String(out))
}

/// Strict, type-sensitive equality for `unique`: `1` and `"1"` are distinct,
/// booleans never equal numbers, and nulls collapse to one.
///
/// Loose equality would merge those across types because Obsidian's `==`
/// coerces, but `unique` compares with strict equality, so the type is part of
/// the answer. Links are the one exception: two links are the same element
/// when they resolve to the same note and subpath, which is the link rule
/// `==` uses, because `[link("ZzB"), link("ZzB.md")]` holds one place twice.
fn strict_equals(a: &BasesValue, b: &BasesValue, ctx: &EvalContext) -> bool {
    match (a, b) {
        (BasesValue::Null, BasesValue::Null) => true,
        (
            BasesValue::Link {
                target: a_target,
                resolved: a_resolved,
                ..
            },
            BasesValue::Link {
                target: b_target,
                resolved: b_resolved,
                ..
            },
        ) => links_equal(
            a_target,
            a_resolved,
            b_target,
            b_resolved,
            &ctx_resolve(ctx),
        ),
        (BasesValue::List(x), BasesValue::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(xa, ya)| strict_equals(xa, ya, ctx))
        }
        (BasesValue::Bool(x), BasesValue::Bool(y)) => x == y,
        (BasesValue::Number(x), BasesValue::Number(y)) => x == y,
        (BasesValue::String(x), BasesValue::String(y)) => x == y,
        (BasesValue::Tag(x), BasesValue::Tag(y)) => x == y,
        (BasesValue::Date(x), BasesValue::Date(y)) => x == y,
        (BasesValue::Duration(x), BasesValue::Duration(y)) => x == y,
        (BasesValue::Url { text: x }, BasesValue::Url { text: y }) => x == y,
        (BasesValue::Regex(x), BasesValue::Regex(y)) => x == y,
        (BasesValue::File(x), BasesValue::File(y)) => x.path == y.path,
        (BasesValue::Namespace(x), BasesValue::Namespace(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|((xk, xv), (yk, yv))| xk == yk && strict_equals(xv, yv, ctx))
        }
        _ => false,
    }
}

fn m_list_unique(
    target: &BasesValue,
    _args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "unique")?;
    let mut seen = Seen::default();
    Ok(BasesValue::List(
        items
            .iter()
            .filter(|item| seen.is_new(item, ctx))
            .cloned()
            .collect(),
    ))
}

/// The elements `unique` has met, found by hash where a value has one, so that a
/// column of links is resolved once per link and not once per pair.
/// [`strict_equals`] is the rule this answers for.
#[derive(Default)]
struct Seen<'a> {
    scalars: HashSet<(std::mem::Discriminant<BasesValue>, String)>,
    dates: HashSet<&'a BasesDate>,
    places: HashSet<(String, String)>,
    resolved_targets: HashSet<&'a str>,
    unresolved_targets: HashSet<&'a str>,
    others: Vec<&'a BasesValue>,
}

impl<'a> Seen<'a> {
    fn is_new(&mut self, item: &'a BasesValue, ctx: &EvalContext) -> bool {
        let scalar = match item {
            BasesValue::Link {
                target, resolved, ..
            } => return self.is_new_link(target, resolved, ctx),
            BasesValue::Date(date) => return self.dates.insert(date),
            BasesValue::Null => String::new(),
            BasesValue::Bool(flag) => flag.to_string(),
            BasesValue::Number(number) if !number.is_nan() => format_number(*number),
            BasesValue::String(text) | BasesValue::Tag(text) | BasesValue::Url { text } => {
                text.clone()
            }
            BasesValue::File(file) => file.path.clone(),
            other => {
                let is_new = !self
                    .others
                    .iter()
                    .any(|existing| strict_equals(existing, other, ctx));
                if is_new {
                    self.others.push(other);
                }
                return is_new;
            }
        };
        self.scalars.insert((std::mem::discriminant(item), scalar))
    }

    fn is_new_link(
        &mut self,
        target: &'a str,
        resolved: &Option<String>,
        ctx: &EvalContext,
    ) -> bool {
        match link_resolved_path(target, resolved, &ctx_resolve(ctx)) {
            Some(path) => {
                let is_new = !self.unresolved_targets.contains(target)
                    && self.places.insert((path, link_subpath(target)));
                if is_new {
                    self.resolved_targets.insert(target);
                }
                is_new
            }
            None => {
                !self.resolved_targets.contains(target) && self.unresolved_targets.insert(target)
            }
        }
    }
}

fn m_list_flat(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "flat")?;
    let mut out = Vec::new();
    for v in items {
        match v {
            BasesValue::List(inner) => out.extend(inner.iter().cloned()),
            other => out.push(other.clone()),
        }
    }
    Ok(BasesValue::List(out))
}

fn m_list_reverse(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "reverse")?;
    let mut out = items.to_vec();
    out.reverse();
    Ok(BasesValue::List(out))
}

fn m_list_sort(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "sort")?;
    let mut out = items.to_vec();
    out.sort_by(compare_loose);
    Ok(BasesValue::List(out))
}

fn m_list_slice(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "slice")?;
    let Some(start) = required_arg(args, 0, "slice")? else {
        return Ok(BasesValue::Null);
    };
    let start = clamp_index(to_number_loose(start).unwrap_or(0.0), items.len());
    let end =
        optional_arg(args, 1).map(|e| clamp_index(to_number_loose(e).unwrap_or(0.0), items.len()));
    let slice = match end {
        Some(e) if e > start => &items[start..e],
        Some(_) => &[][..],
        None => &items[start..],
    };
    Ok(BasesValue::List(slice.to_vec()))
}

/// The numbers in a list, and nothing else.
///
/// The aggregates count only real Numbers: a string that spells one, a boolean
/// and a null are ignored rather than coerced, because Obsidian's `sum` and
/// friends skip every element that is not a Number. Coercing would make
/// `[1, "2", true, null].sum()` answer 4 where Obsidian answers 1.
fn list_numbers(items: &[BasesValue]) -> Vec<f64> {
    items
        .iter()
        .filter_map(|v| match v {
            BasesValue::Number(n) => Some(*n),
            _ => None,
        })
        .collect()
}

fn m_list_sum(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let items = as_list(target, "sum")?;
    let numbers = list_numbers(items);
    if numbers.is_empty() {
        return Ok(BasesValue::Null);
    }
    Ok(BasesValue::Number(numbers.iter().sum()))
}

fn m_list_mean(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let items = as_list(target, "mean")?;
    let numbers = list_numbers(items);
    if numbers.is_empty() {
        return Ok(BasesValue::Null);
    }
    // Divided by the WHOLE list length, ignored elements included: Obsidian
    // sums the numbers it finds and divides by `values.length`, so
    // `[1, 2, 4, null].mean()` is 1.75 rather than the 2.33 a numbers-only
    // divisor would give.
    let total: f64 = numbers.iter().sum();
    Ok(BasesValue::Number(total / items.len() as f64))
}

fn m_list_count(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::Number(as_list(target, "count")?.len() as f64))
}

fn m_list_min(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let numbers = list_numbers(as_list(target, "min")?);
    Ok(numbers
        .into_iter()
        .reduce(f64::min)
        .map_or(BasesValue::Null, BasesValue::Number))
}

fn m_list_max(target: &BasesValue, _args: &[BasesValue], _ctx: &EvalContext) -> Result<BasesValue> {
    let numbers = list_numbers(as_list(target, "max")?);
    Ok(numbers
        .into_iter()
        .reduce(f64::max)
        .map_or(BasesValue::Null, BasesValue::Number))
}

/// The middle number of a list, or the mean of the two middle ones.
///
/// The middle of the NUMBERS only, unlike `mean`'s whole-list divisor, because
/// a median is a position in the sorted numbers and ignored elements have no
/// position in one. Null when the list holds no numbers.
fn m_list_median(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let mut numbers = list_numbers(as_list(target, "median")?);
    if numbers.is_empty() {
        return Ok(BasesValue::Null);
    }
    numbers.sort_by(f64::total_cmp);
    let mid = numbers.len() / 2;
    let median = if numbers.len() % 2 == 1 {
        numbers[mid]
    } else {
        (numbers[mid - 1] + numbers[mid]) / 2.0
    };
    Ok(BasesValue::Number(median))
}

/// The POPULATION standard deviation of a list's numbers.
///
/// Population rather than sample because Obsidian divides by the count of
/// numbers, so `[1]` has a spread of 0 and `[1, 2, 4]` is
/// 1.247219128924647. Null when the list holds no numbers.
fn m_list_stddev(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let numbers = list_numbers(as_list(target, "stddev")?);
    if numbers.is_empty() {
        return Ok(BasesValue::Null);
    }
    let mean = numbers.iter().sum::<f64>() / numbers.len() as f64;
    let squared: f64 = numbers.iter().map(|n| (n - mean).powi(2)).sum();
    Ok(BasesValue::Number((squared / numbers.len() as f64).sqrt()))
}

/// The dates in a list: the Dates, and the strings that parse as one.
///
/// Anything else, numbers included, is ignored rather than coerced to an epoch
/// instant, because `earliest`/`latest` read what a column holds and a number
/// in it is not a date someone wrote down.
fn list_dates(items: &[BasesValue]) -> Vec<BasesDate> {
    items
        .iter()
        .filter_map(|v| match v {
            BasesValue::Date(d) => Some(d.clone()),
            BasesValue::String(s) => parse_date_loose(s),
            _ => None,
        })
        .collect()
}

/// The earliest date in a list, always WITH a time component.
///
/// Obsidian answers a datetime even for date-only inputs, so the winner's
/// `date_only` flag is cleared: a date-only flag would render the bare day and
/// read as a different answer than the one measured.
fn m_list_earliest(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(list_dates(as_list(target, "earliest")?)
        .into_iter()
        .min()
        .map_or(BasesValue::Null, |d| {
            BasesValue::Date(BasesDate::new(d.at, false))
        }))
}

/// The latest date in a list, always WITH a time component. See
/// [`m_list_earliest`] for why the flag is cleared.
fn m_list_latest(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(list_dates(as_list(target, "latest")?)
        .into_iter()
        .max()
        .map_or(BasesValue::Null, |d| {
            BasesValue::Date(BasesDate::new(d.at, false))
        }))
}

fn m_date_format(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let d = as_date(target, "format")?;
    let pattern = arg(args, 0);
    let BasesValue::String(pattern) = &pattern else {
        return Err(BasesError::new(format!(
            "Type error in \"format\", parameter expects String, given {}",
            describe(&pattern)
        ))
        .with_construct("format"));
    };
    Ok(BasesValue::String(format_date(&d, pattern)))
}

fn m_date_date(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let d = as_date(target, "date")?;
    Ok(BasesValue::String(format!(
        "{:04}-{:02}-{:02}",
        d.year(),
        d.month(),
        d.day()
    )))
}

fn m_date_time(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let d = as_date(target, "time")?;
    Ok(BasesValue::String(format!(
        "{:02}:{:02}:{:02}",
        d.hour(),
        d.minute(),
        d.second()
    )))
}

fn m_date_relative(
    target: &BasesValue,
    _args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let d = as_date(target, "relative")?;
    Ok(BasesValue::String(relative_time(&d, now_millis(ctx)?)))
}

fn m_date_as_link(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let d = as_date(target, "asLink")?;
    Ok(BasesValue::Link {
        target: d.to_string(),
        display: None,
        resolved: None,
    })
}

fn m_date_as_file(
    _target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    Ok(BasesValue::Null)
}

fn m_link_as_file(
    target: &BasesValue,
    _args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::Link {
        target, resolved, ..
    } = target
    else {
        return Ok(BasesValue::Null);
    };
    // A link's target may carry a `#heading` or a `#^block` suffix, and
    // Obsidian resolves the note the heading is IN: measured against 1.14.4,
    // `[[Some Note#Section]].asFile().path` is `Notes/Some Note.md`. The suffix
    // is stripped before resolution and kept in the target, so the link's own
    // text still spells the heading.
    let path = resolved.as_deref().map_or_else(
        || target.split('#').next().unwrap_or(target).to_string(),
        str::to_string,
    );
    Ok(match (ctx.file.accessors.resolve)(&path) {
        Some(f) => BasesValue::File(Arc::new(f)),
        None => BasesValue::Null,
    })
}

fn m_link_links_to(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::Link {
        target, resolved, ..
    } = target
    else {
        return Ok(BasesValue::Bool(false));
    };
    let other = arg(args, 0);
    if matches!(other, BasesValue::Null) {
        return Ok(BasesValue::Bool(false));
    }
    let resolve = ctx_resolve(ctx);
    let own = link_resolved_path(target, resolved, &resolve);
    let hit = match &other {
        BasesValue::File(f) => own.as_deref() == Some(f.path.as_str()),
        BasesValue::Link {
            target: other_target,
            resolved: other_resolved,
            ..
        } => own.is_some() && own == link_resolved_path(other_target, other_resolved, &resolve),
        _ => false,
    };
    Ok(BasesValue::Bool(hit))
}

/// `subcategory.contains(link("Note#Heading", "Alias"))` is a documented
/// pattern, so a Link receiver compares against the link text.
///
/// A Link is a SUBCLASS of String whose data is the RAW TARGET. See
/// `docs/divergences.md` D11.
fn m_link_contains(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let s = match target {
        BasesValue::Link { target, .. } => target.clone(),
        other => other.to_display_string(),
    };
    let Some(needle) = required_arg(args, 0, "contains")? else {
        return Ok(BasesValue::Null);
    };
    match needle {
        BasesValue::Link { target, .. } => Ok(BasesValue::Bool(str_contains(&s, target))),
        BasesValue::File(f) => Ok(BasesValue::Bool(str_contains(&s, &f.path))),
        BasesValue::Namespace(_) | BasesValue::List(_) => Ok(BasesValue::Bool(false)),
        other => Ok(BasesValue::Bool(str_contains(
            &s,
            &other.to_display_string(),
        ))),
    }
}

fn m_file_as_link(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Null);
    };
    let display = match args.first() {
        None | Some(BasesValue::Null) => None,
        Some(v) => Some(v.to_display_string()),
    };
    Ok(BasesValue::Link {
        target: f.path.clone(),
        display,
        resolved: Some(f.path.clone()),
    })
}

/// A value as a tag text, with the `#` Obsidian stores.
///
/// Obsidian's `MW` forces the leading `#`, so `project` and `#project` are the
/// same tag. An empty tag has no text and is not a tag at all.
fn normalise_tag(v: &BasesValue) -> Option<String> {
    let s = v.to_display_string();
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "#" {
        None
    } else {
        Some(crate::value::ensure_hash(trimmed.to_string()))
    }
}

fn m_file_has_tag(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Bool(false));
    };
    let tags: Vec<String> = (f.accessors.tags)()
        .iter()
        .filter_map(normalise_tag)
        .collect();
    Ok(BasesValue::Bool(args.iter().any(|a| {
        let Some(want) = normalise_tag(a) else {
            return false;
        };
        // The tag match is case-insensitive and lands on a `/` boundary:
        // `hasTag("project")` is true for `#project/alpha`, and
        // `hasTag("PROJECT")` is true for `#project`. Measured against
        // Obsidian 1.14.4.
        tags.iter().any(|t| crate::value::tag_matches(t, &want))
    })))
}

fn m_file_in_folder(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Bool(false));
    };
    let want = arg(args, 0).to_display_string();
    let want = want.trim_end_matches('/').to_string();
    if want.is_empty() {
        return Ok(BasesValue::Bool(true));
    }
    if f.folder == want {
        return Ok(BasesValue::Bool(true));
    }
    // inFolder is recursive; `file.folder ==` is not.
    Ok(BasesValue::Bool(f.folder.starts_with(&format!("{want}/"))))
}

fn m_file_has_property(
    target: &BasesValue,
    args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Bool(false));
    };
    let name = arg(args, 0).to_display_string();
    if name.is_empty() {
        return Ok(BasesValue::Bool(false));
    }
    Ok(BasesValue::Bool(
        (f.accessors.properties)().contains_key(&name),
    ))
}

fn m_file_has_link(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Bool(false));
    };
    let other = arg(args, 0);
    if matches!(other, BasesValue::Null) {
        return Ok(BasesValue::Bool(false));
    }
    let links = (f.accessors.links)();
    let resolve = ctx_resolve(ctx);
    Ok(BasesValue::Bool(file_has_link(&links, &other, &resolve)))
}

fn m_file_contains(
    target: &BasesValue,
    args: &[BasesValue],
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let BasesValue::File(f) = target else {
        return Ok(BasesValue::Bool(false));
    };
    let needle = arg(args, 0);
    if !matches!(needle, BasesValue::Link { .. } | BasesValue::File(_)) {
        return Ok(BasesValue::Bool(false));
    }
    let links = (f.accessors.links)();
    let resolve = ctx_resolve(ctx);
    Ok(BasesValue::Bool(file_has_link(&links, &needle, &resolve)))
}

fn m_object_keys(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let names: Vec<BasesValue> = match target {
        BasesValue::Null => Vec::new(),
        BasesValue::File(_) => ["name", "path", "folder", "ext", "basename"]
            .iter()
            .map(|s| BasesValue::String(s.to_string()))
            .collect(),
        BasesValue::List(items) => (0..items.len())
            .map(|i| BasesValue::String(i.to_string()))
            .collect(),
        BasesValue::Namespace(map) => map.keys().map(|k| BasesValue::String(k.clone())).collect(),
        other => vec![BasesValue::String(other.to_display_string())],
    };
    Ok(BasesValue::List(names))
}

fn m_object_values(
    target: &BasesValue,
    _args: &[BasesValue],
    _ctx: &EvalContext,
) -> Result<BasesValue> {
    let values: Vec<BasesValue> = match target {
        BasesValue::Null => Vec::new(),
        BasesValue::File(f) => [
            f.name.clone(),
            f.path.clone(),
            f.folder.clone(),
            f.ext.clone(),
            f.basename.clone(),
        ]
        .into_iter()
        .map(BasesValue::String)
        .collect(),
        BasesValue::List(items) => items.to_vec(),
        BasesValue::Namespace(map) => map.values().cloned().collect(),
        other => vec![other.clone()],
    };
    Ok(BasesValue::List(values))
}

/// Invoke the lambda once, for element `index` with the given accumulator.
fn call(
    runner: &crate::evaluator::LambdaRunner<'_>,
    body: &crate::ast::Node,
    index: usize,
    value: &BasesValue,
    acc: Option<&BasesValue>,
    ctx: &EvalContext,
) -> Result<BasesValue> {
    runner(crate::evaluator::LambdaCall {
        body,
        value,
        index,
        acc,
        ctx,
    })
}

/// The largest list a formula may build. `map` and `flatMap` compose, and the
/// resolver is shared by every session, so an uncapped list is an OOM for all
/// of them rather than for the caller.
const MAX_LIST_ELEMENTS: usize = 65_536;

fn too_many_elements(construct: &str) -> BasesError {
    BasesError::new(format!(
        "`{construct}` built a list larger than {MAX_LIST_ELEMENTS} elements"
    ))
    .with_construct(construct)
}

/// How much one formula result may weigh, in bytes: the size of every value in it
/// plus the text each holds.
///
/// Close to what it really occupies, on purpose. Text rendered from a value is
/// never much longer than its weight, so weighing the operands of a `+` or a
/// `join` bounds the string they make.
///
/// Counting elements alone is not enough. `reduce(acc + acc, "x")` doubles a
/// string per element and `reduce([acc, acc], 1)` doubles a tree, so forty
/// elements is a terabyte from a list nobody would call large. The process is
/// shared by every session, so running out is an outage and not one failed
/// query.
const MAX_VALUE_WEIGHT: usize = 16 * 1024 * 1024;

/// How much the rows of one query may weigh together. A limit per value alone lets every
/// note in the vault hold one that large.
const MAX_QUERY_WEIGHT: usize = 256 * 1024 * 1024;

/// Accumulates the weight of a value while it is being built.
pub struct ValueBudget {
    construct: &'static str,
    spent: usize,
    limit: usize,
}

impl ValueBudget {
    pub fn new(construct: &'static str) -> Self {
        Self {
            construct,
            spent: 0,
            limit: MAX_VALUE_WEIGHT,
        }
    }

    /// For every row a query keeps.
    pub fn for_query() -> Self {
        Self {
            construct: "resolve_base",
            spent: 0,
            limit: MAX_QUERY_WEIGHT,
        }
    }

    /// For the formulas of one note, weighed together: `formula` on its own is all of them.
    pub fn for_formulas() -> Self {
        Self::new("formulas")
    }

    pub fn spent(&self) -> usize {
        self.spent
    }

    pub fn spend(&mut self, value: &BasesValue) -> Result<()> {
        self.spend_within(value, &crate::depth::Depth::new())
    }

    /// Depth is weighed as well as size. `reduce([acc], 0)` adds one level per
    /// element and almost no weight, and every walk over the result -- this one,
    /// `Clone`, `Drop` -- recurses, so a deep value ends the process.
    fn spend_within(&mut self, value: &BasesValue, depth: &crate::depth::Depth) -> Result<()> {
        let _level = depth.enter("List")?;
        self.spend_units(std::mem::size_of::<BasesValue>())?;
        match value {
            BasesValue::String(s) | BasesValue::Tag(s) | BasesValue::Url { text: s } => {
                self.spend_units(s.len())
            }
            BasesValue::Link {
                target, display, ..
            } => self.spend_units(target.len() + display.as_ref().map_or(0, String::len)),
            BasesValue::File(file) => self.spend_units(file.path.len()),
            BasesValue::Regex(literal) => self.spend_units(literal.to_pattern().len()),
            BasesValue::List(items) => items
                .iter()
                .try_for_each(|item| self.spend_within(item, depth)),
            // A record behind an `Arc` is cheap to hold and not to render.
            BasesValue::Namespace(map) => map.iter().try_for_each(|(key, item)| {
                self.spend_units(key.len())?;
                self.spend_within(item, depth)
            }),
            BasesValue::Null
            | BasesValue::Bool(_)
            | BasesValue::Number(_)
            | BasesValue::Date(_)
            | BasesValue::Duration(_) => Ok(()),
        }
    }

    pub fn spend_units(&mut self, units: usize) -> Result<()> {
        self.spent = self.spent.saturating_add(units);
        if self.spent > self.limit {
            return Err(BasesError::new(format!(
                "`{}` built a value larger than {} bytes",
                self.construct, self.limit
            ))
            .with_construct(self.construct));
        }
        Ok(())
    }
}

/// Run a higher-order method over a list. The evaluator supplies the closure
/// because only it can evaluate an AST; this function owns the iteration.
pub fn run_higher_order(
    target: &BasesValue,
    name: &str,
    _arity: u8,
    runner: crate::evaluator::LambdaRunner<'_>,
    body: &crate::ast::Node,
    seed: Option<BasesValue>,
    ctx: &EvalContext,
) -> Result<BasesValue> {
    let items: Vec<BasesValue> = match target {
        BasesValue::List(items) => items.clone(),
        // A bare value is a one-element list, which is what makes
        // `link("X").linksTo("Y")` work.
        other => vec![other.clone()],
    };

    Ok(match name {
        "filter" => {
            let mut out = Vec::new();
            for (i, v) in items.iter().enumerate() {
                let r = call(&runner, body, i, v, None, ctx)?;
                if r.is_truthy() {
                    out.push(v.clone());
                }
            }
            BasesValue::List(out)
        }
        "map" => {
            let mut out = Vec::with_capacity(items.len().min(MAX_LIST_ELEMENTS));
            let mut budget = ValueBudget::new("map");
            for (i, v) in items.iter().enumerate() {
                if out.len() >= MAX_LIST_ELEMENTS {
                    return Err(too_many_elements("map"));
                }
                let mapped = call(&runner, body, i, v, None, ctx)?;
                budget.spend(&mapped)?;
                out.push(mapped);
            }
            BasesValue::List(out)
        }
        "find" => {
            let mut found = BasesValue::Null;
            for (i, v) in items.iter().enumerate() {
                if call(&runner, body, i, v, None, ctx)?.is_truthy() {
                    found = v.clone();
                    break;
                }
            }
            found
        }
        "some" => {
            let mut any = false;
            for (i, v) in items.iter().enumerate() {
                if call(&runner, body, i, v, None, ctx)?.is_truthy() {
                    any = true;
                    break;
                }
            }
            BasesValue::Bool(any)
        }
        "every" => {
            let mut all = true;
            for (i, v) in items.iter().enumerate() {
                if !call(&runner, body, i, v, None, ctx)?.is_truthy() {
                    all = false;
                    break;
                }
            }
            BasesValue::Bool(all)
        }
        "flatMap" => {
            let mut out = Vec::new();
            let mut budget = ValueBudget::new("flatMap");
            for (i, v) in items.iter().enumerate() {
                let mapped = call(&runner, body, i, v, None, ctx)?;
                budget.spend(&mapped)?;
                match mapped {
                    BasesValue::List(inner) => {
                        if out.len() + inner.len() > MAX_LIST_ELEMENTS {
                            return Err(too_many_elements("flatMap"));
                        }
                        out.extend(inner);
                    }
                    other => {
                        if out.len() >= MAX_LIST_ELEMENTS {
                            return Err(too_many_elements("flatMap"));
                        }
                        out.push(other);
                    }
                }
            }
            BasesValue::List(out)
        }
        "reduce" => {
            // The accumulator starts at the explicit seed, which real vaults
            // set to `0` for a sum or `null` for the documented max idiom, so
            // it must not default to the first element.
            let mut acc = seed.unwrap_or(BasesValue::Null);
            for (i, v) in items.iter().enumerate() {
                acc = call(&runner, body, i, v, Some(&acc), ctx)?;
                // Fresh each step: what matters is the accumulator's size now,
                // not the sum of every size it has had.
                ValueBudget::new("reduce").spend(&acc)?;
            }
            acc
        }
        other => {
            return Err(
                BasesError::new(format!("Unknown higher-order method \"{other}\""))
                    .with_construct(other),
            );
        }
    })
}

/// The value path of a higher-order method. Unreachable: the evaluator
/// intercepts these before evaluating arguments, so reaching this is a bug in
/// the dispatch rather than a user error.
fn unreachable_higher_order(
    _: &BasesValue,
    _: &[BasesValue],
    _: &EvalContext,
) -> Result<BasesValue> {
    Err(BasesError::new(
        "Internal error: higher-order method reached the value path",
    ))
}

fn define_global(g: &mut GlobalMap, name: &'static str, body: GlobalBody) {
    g.insert(name, GlobalDef { body });
}

fn define_method(m: &mut MethodMap, receiver: ReceiverType, name: &'static str, f: MethodFn) {
    m.entry(receiver.key()).or_default().insert(
        name,
        MethodDef {
            fn_body: f,
            lambda_arity: None,
        },
    );
}

fn define_any(m: &mut MethodMap, name: &'static str, f: MethodFn) {
    for r in [
        ReceiverType::String,
        ReceiverType::Number,
        ReceiverType::Boolean,
        ReceiverType::Date,
        ReceiverType::Duration,
        ReceiverType::List,
        ReceiverType::Link,
        ReceiverType::File,
        ReceiverType::Object,
        ReceiverType::Regex,
        ReceiverType::Null,
    ] {
        define_method(m, r, name, f);
    }
}

fn define_higher_order(m: &mut MethodMap, receiver: ReceiverType, name: &'static str, arity: u8) {
    m.entry(receiver.key()).or_default().insert(
        name,
        MethodDef {
            fn_body: unreachable_higher_order,
            lambda_arity: Some(arity),
        },
    );
}

/// Construct both registries. The only place a built-in is named, so a missing
/// one is a compile error rather than a runtime "is not a method on String".
fn build() -> Registries {
    let mut globals: GlobalMap = BTreeMap::new();
    let mut methods: MethodMap = BTreeMap::new();
    let g = &mut globals;
    let m = &mut methods;

    define_global(g, "if", g_if);
    define_global(g, "number", g_number);
    define_global(g, "string", g_string);
    define_global(g, "toString", g_string);
    define_global(g, "list", g_list);
    define_global(g, "min", g_min);
    define_global(g, "max", g_max);
    define_global(g, "date", g_date);
    define_global(g, "duration", g_duration);
    define_global(g, "today", g_today);
    define_global(g, "now", g_now);
    define_global(g, "random", g_random);
    define_global(g, "escapeHTML", g_escape_html);
    define_global(g, "html", g_html);
    define_global(g, "icon", g_icon);
    define_global(g, "image", g_image);
    define_global(g, "link", g_link);
    define_global(g, "file", g_file);

    define_any(m, "toString", m_to_string);
    define_any(m, "isTruthy", m_is_truthy);
    define_any(m, "isType", m_is_type);
    define_any(m, "isEmpty", m_is_empty);

    define_method(m, ReceiverType::String, "contains", m_str_contains);
    define_method(m, ReceiverType::String, "containsAll", m_str_contains_all);
    define_method(m, ReceiverType::String, "containsAny", m_str_contains_any);
    define_method(m, ReceiverType::String, "startsWith", m_str_starts_with);
    define_method(m, ReceiverType::String, "endsWith", m_str_ends_with);
    define_method(m, ReceiverType::String, "lower", m_str_lower);
    define_method(m, ReceiverType::String, "title", m_str_title);
    define_method(m, ReceiverType::String, "trim", m_str_trim);
    define_method(m, ReceiverType::String, "reverse", m_str_reverse);
    define_method(m, ReceiverType::String, "repeat", m_str_repeat);
    define_method(m, ReceiverType::String, "slice", m_str_slice);
    define_method(m, ReceiverType::String, "split", m_str_split);
    define_method(m, ReceiverType::String, "replace", m_str_replace);
    define_method(m, ReceiverType::String, "asFile", m_str_as_file);

    define_method(m, ReceiverType::Regex, "matches", m_regex_matches);

    define_method(m, ReceiverType::Number, "abs", m_num_abs);
    define_method(m, ReceiverType::Number, "ceil", m_num_ceil);
    define_method(m, ReceiverType::Number, "floor", m_num_floor);
    define_method(m, ReceiverType::Number, "round", m_num_round);
    define_method(m, ReceiverType::Number, "toFixed", m_num_to_fixed);

    define_method(m, ReceiverType::List, "contains", m_tag_list_contains);
    define_method(m, ReceiverType::List, "containsAll", m_list_contains_all);
    define_method(m, ReceiverType::List, "containsAny", m_list_contains_any);
    define_method(m, ReceiverType::List, "join", m_list_join);
    define_method(m, ReceiverType::List, "unique", m_list_unique);
    define_method(m, ReceiverType::List, "flat", m_list_flat);
    define_method(m, ReceiverType::List, "reverse", m_list_reverse);
    define_method(m, ReceiverType::List, "sort", m_list_sort);
    define_method(m, ReceiverType::List, "slice", m_list_slice);
    define_method(m, ReceiverType::List, "sum", m_list_sum);
    define_method(m, ReceiverType::List, "mean", m_list_mean);
    define_method(m, ReceiverType::List, "count", m_list_count);
    define_method(m, ReceiverType::List, "min", m_list_min);
    define_method(m, ReceiverType::List, "max", m_list_max);
    define_method(m, ReceiverType::List, "median", m_list_median);
    define_method(m, ReceiverType::List, "stddev", m_list_stddev);
    define_method(m, ReceiverType::List, "earliest", m_list_earliest);
    define_method(m, ReceiverType::List, "latest", m_list_latest);

    define_method(m, ReceiverType::Date, "format", m_date_format);
    define_method(m, ReceiverType::Date, "date", m_date_date);
    define_method(m, ReceiverType::Date, "time", m_date_time);
    define_method(m, ReceiverType::Date, "relative", m_date_relative);
    define_method(m, ReceiverType::Date, "asLink", m_date_as_link);
    define_method(m, ReceiverType::Date, "asFile", m_date_as_file);

    define_method(m, ReceiverType::Link, "asFile", m_link_as_file);
    define_method(m, ReceiverType::Link, "linksTo", m_link_links_to);
    define_method(m, ReceiverType::Link, "contains", m_link_contains);

    define_method(m, ReceiverType::File, "asLink", m_file_as_link);
    define_method(m, ReceiverType::File, "hasTag", m_file_has_tag);
    define_method(m, ReceiverType::File, "inFolder", m_file_in_folder);
    define_method(m, ReceiverType::File, "hasProperty", m_file_has_property);
    define_method(m, ReceiverType::File, "hasLink", m_file_has_link);
    define_method(m, ReceiverType::File, "contains", m_file_contains);

    define_method(m, ReceiverType::Object, "keys", m_object_keys);
    define_method(m, ReceiverType::Object, "values", m_object_values);

    define_higher_order(m, ReceiverType::List, "filter", 2);
    define_higher_order(m, ReceiverType::List, "map", 2);
    define_higher_order(m, ReceiverType::List, "find", 2);
    define_higher_order(m, ReceiverType::List, "some", 2);
    define_higher_order(m, ReceiverType::List, "every", 2);
    define_higher_order(m, ReceiverType::List, "flatMap", 2);
    define_higher_order(m, ReceiverType::List, "reduce", 3);

    Registries { globals, methods }
}

/// A namespace of frontmatter, presented to the evaluator as an object.
pub fn namespace(map: BTreeMap<String, BasesValue>) -> BasesValue {
    BasesValue::Namespace(Arc::new(map))
}

/// Re-exported so `service.rs` need not reach into `evaluator` for a type it
/// only stores.
pub use crate::value::BasesDate as Date;

/// Move a date by calendar months, letting a day past the end of the month run
/// into the next one.
///
/// JavaScript's `setMonth`, and so Obsidian's: 31 January plus a month is
/// 3 March, not 28 February. Measured on 1.16.2, both ways:
/// `date("2026-03-31") - "1M"` is 2026-03-03.
pub fn add_months(d: &BasesDate, months: i64) -> Result<BasesDate> {
    let wall = d.at.naive_local();
    let shifted = (|| {
        let index = (i64::from(wall.year()) * 12 + i64::from(wall.month0())).checked_add(months)?;
        let year = i32::try_from(index.div_euclid(12)).ok()?;
        let month = index.rem_euclid(12) as u32 + 1;
        let day = NaiveDate::from_ymd_opt(year, month, 1)?
            .checked_add_days(Days::new(u64::from(wall.day0())))?;
        // Shifting months does not give the value a time it did not have.
        d.at_wall_clock(day.and_time(wall.time()))
    })();
    shifted.ok_or_else(|| BasesError::new("Date arithmetic overflowed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_regex_cache_stays_bounded() {
        for index in 0..40 {
            let literal = RegexLiteral {
                body: format!("pattern{index}"),
                flags: String::new(),
            };
            let compiled = compile_regex(&literal).expect("the pattern compiles");
            assert!(compiled.is_match(&format!("pattern{index}")));
        }
        REGEX_CACHE.with_borrow(|cache| {
            assert!(
                cache.len() <= REGEX_CACHE_LIMIT,
                "the cache holds {} entries",
                cache.len()
            );
        });

        let first = RegexLiteral {
            body: "alpha".to_string(),
            flags: String::new(),
        };
        let second = RegexLiteral {
            body: "beta".to_string(),
            flags: String::new(),
        };
        for _ in 0..3 {
            assert!(compile_regex(&first).expect("compiles").is_match("alpha"));
            assert!(compile_regex(&second).expect("compiles").is_match("beta"));
            assert!(!compile_regex(&first).expect("compiles").is_match("beta"));
        }
    }
}
