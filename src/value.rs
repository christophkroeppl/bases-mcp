//! The value lattice.
//!
//! Bases has a small closed set of value types and the evaluator is total over
//! it. The one decision worth defending: `null` and "absent" are the same thing
//! here, because Obsidian's JSON does the same. Everywhere else a missing
//! property is genuinely `Null`.
//!
//! Dates and durations are distinct types and stay distinct. The official docs
//! say date subtraction yields milliseconds; the runtime returns a `Duration`
//! and `number(duration)` throws. Real vaults depend on BOTH idioms, so both
//! are supported rather than picking a side. See `docs/divergences.md` in the
//! TypeScript tree.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, Offset, TimeZone};

use crate::lexer::RegexLiteral;

/// An instant, kept with its offset so `file.mtime` round-trips the way it was
/// read rather than being silently normalised to UTC.
///
/// `date_only` records that the source carried no time component. It is NOT
/// part of the value's identity: `Eq`, `Ord` and `Hash` are written by hand over
/// `at` alone, so a date-only value and a midnight datetime with the same
/// instant sort together and compare equal as values, whatever the flag says.
/// The flag is read where Obsidian's behaviour does depend on it — `values_equal`
/// (a date-only value matches every datetime on its day) and `Display` (a
/// date-only value renders `YYYY-MM-DD`). Deriving the traits would fold the
/// flag into ordering, which the query pipeline's sort depends on staying
/// instant-based.
#[derive(Debug, Clone)]
pub struct BasesDate {
    /// The instant, in the offset it was read in.
    pub at: DateTime<FixedOffset>,
    /// Whether the source carried no time component.
    pub date_only: bool,
}

impl BasesDate {
    pub fn new(at: DateTime<FixedOffset>, date_only: bool) -> Self {
        Self { at, date_only }
    }

    pub fn year(&self) -> i32 {
        use chrono::Datelike;
        self.at.year()
    }
    pub fn month(&self) -> u32 {
        use chrono::Datelike;
        self.at.month()
    }
    pub fn day(&self) -> u32 {
        use chrono::Datelike;
        self.at.day()
    }
    pub fn hour(&self) -> u32 {
        use chrono::Timelike;
        self.at.hour()
    }
    pub fn minute(&self) -> u32 {
        use chrono::Timelike;
        self.at.minute()
    }
    pub fn second(&self) -> u32 {
        use chrono::Timelike;
        self.at.second()
    }
    pub fn millisecond(&self) -> u32 {
        self.at.timestamp_subsec_millis()
    }

    pub fn from_millis(millis: i64) -> Self {
        let dt = DateTime::from_timestamp_millis(millis)
            .unwrap_or_else(|| DateTime::from_timestamp_millis(0).expect("epoch is representable"));
        Self {
            at: dt.fixed_offset(),
            date_only: false,
        }
    }

    /// The instant `millis` names, read in LOCAL time.
    ///
    /// What `date(<number>)` means: Obsidian's date is a JavaScript `Date`,
    /// which has no frame of its own and answers `.hour` in the host's.
    pub fn local_from_millis(millis: i64) -> Option<Self> {
        DateTime::from_timestamp_millis(millis)
            .map(|at| Self::new(at.with_timezone(&Local).fixed_offset(), false))
    }

    pub fn millis(&self) -> i64 {
        self.at.timestamp_millis()
    }

    /// The same value moved by `millis` of wall clock, keeping its day flag.
    ///
    /// [`Self::from_millis`] cannot do this: it rebuilds from a timestamp, and
    /// `DateTime::from_timestamp_millis` is always UTC, so a local date shifts
    /// into another frame and `today() + "1d"` stays "today" for part of every
    /// day outside UTC. Moving the wall clock keeps the frame the backend
    /// reported. Hours move it too, not only days: measured on 1.16.2, 01:30 plus
    /// "2h" is 03:30 on the days the clocks change in either direction.
    ///
    /// `None` when the result is outside the representable range.
    pub fn shifted_by_millis(&self, millis: i64) -> Option<Self> {
        let span = chrono::Duration::try_milliseconds(millis)?;
        self.at_wall_clock(self.at.naive_local().checked_add_signed(span)?)
    }

    /// The same instant as a datetime, so it displays its time of day.
    pub fn with_time_of_day(self) -> Self {
        Self::new(self.at, false)
    }

    /// This value with its wall clock replaced, in the same frame.
    ///
    /// A local value has its offset looked up again, because the new day may
    /// sit on the other side of a clock change: reusing January's offset in July
    /// would name an instant an hour away from the July date beside it.
    pub fn at_wall_clock(&self, wall: NaiveDateTime) -> Option<Self> {
        let at = if self.is_local() {
            local_datetime(&wall)?
        } else {
            self.at.offset().from_local_datetime(&wall).single()?
        };
        Some(Self::new(at, self.date_only))
    }

    fn is_local(&self) -> bool {
        Local.offset_from_utc_datetime(&self.at.naive_utc()).fix() == *self.at.offset()
    }
}

const DAY_MILLIS: i64 = 86_400_000;

/// A local wall-clock time as an instant, total over clock changes.
///
/// A repeated hour takes the FIRST occurrence and a skipped one moves forward
/// by the size of the gap, which are JavaScript's rules and so Obsidian's.
/// Refusing either would turn a real date in a note into a string.
pub fn local_datetime(wall: &NaiveDateTime) -> Option<DateTime<FixedOffset>> {
    if let Some(at) = Local.from_local_datetime(wall).earliest() {
        return Some(at.fixed_offset());
    }
    let before_gap = wall.checked_sub_signed(chrono::Duration::hours(24))?;
    let offset = Local
        .from_local_datetime(&before_gap)
        .earliest()?
        .offset()
        .fix();
    let at = offset.from_local_datetime(wall).single()?;
    Some(at.with_timezone(&Local).fixed_offset())
}

/// Equality and ordering are over the INSTANT alone. Two dates with one instant
/// are the same value however they were spelled; the date-only flag is a
/// property of the spelling, read by `values_equal` and `Display` instead.
impl PartialEq for BasesDate {
    fn eq(&self, other: &Self) -> bool {
        self.at == other.at
    }
}
impl Eq for BasesDate {}
impl PartialOrd for BasesDate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for BasesDate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.at.cmp(&other.at)
    }
}
impl Hash for BasesDate {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.at.hash(state);
    }
}

impl fmt::Display for BasesDate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use chrono::Datelike;
        use chrono::Timelike;
        if self.date_only {
            return write!(
                f,
                "{:04}-{:02}-{:02}",
                self.at.year(),
                self.at.month(),
                self.at.day()
            );
        }
        // The stored offset's own fields, with no suffix: Obsidian renders a
        // datetime in the offset it was read in (`2026-01-05T17:30:00`, not
        // `…+01:00`), and a coerced frontmatter datetime is read in local time.
        write!(
            f,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.at.year(),
            self.at.month(),
            self.at.day(),
            self.at.hour(),
            self.at.minute(),
            self.at.second()
        )
    }
}

/// A span in milliseconds.
///
/// Both `.days` and `number()` are supported, so `((number(date(due)) -
/// number(today())) / 86400000).floor()` and `(now() - file.mtime).days` both
/// work. See the module docs of `lib.rs` and `docs/divergences.md`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Duration {
    /// The fixed span, whole days included.
    pub millis: i64,
    /// The part of `millis` that was given in hours or smaller units.
    ///
    /// Obsidian keeps the two apart, and it shows: a day plus "1d" is a day, and
    /// a day plus "24h" is a datetime at midnight.
    pub clock_millis: i64,
    /// Calendar months, kept separately because a month is not a fixed span.
    pub months: i64,
    /// Calendar years, likewise.
    pub years: i64,
}

/// By length alone: "24h" and "1d" are equal however differently they move a day.
impl PartialEq for Duration {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Duration {}
impl PartialOrd for Duration {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Duration {
    fn cmp(&self, other: &Self) -> Ordering {
        let key = |d: &Self| (d.millis, d.months, d.years);
        key(self).cmp(&key(other))
    }
}

impl Duration {
    pub const ZERO: Duration = Duration {
        millis: 0,
        clock_millis: 0,
        months: 0,
        years: 0,
    };

    pub fn from_millis(millis: i64) -> Self {
        Self {
            millis,
            clock_millis: millis,
            months: 0,
            years: 0,
        }
    }

    /// Whole days in the span. `M`/month is a CALENDAR field, not this.
    pub fn days(&self) -> i64 {
        self.millis.div_euclid(86_400_000)
    }
    pub fn hours(&self) -> i64 {
        self.millis.div_euclid(3_600_000)
    }
    /// Whole minutes in the span, from `m`. The calendar `months` field is
    /// reached as `.months`, which is why the method cannot be named that.
    pub fn minutes(&self) -> i64 {
        self.millis.div_euclid(60_000)
    }
    pub fn seconds(&self) -> i64 {
        self.millis.div_euclid(1_000)
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Moment's `humanize`, which is what Obsidian renders: rounded to one
        // unit, unsigned, and switching unit at Moment's own thresholds.
        // Measured on 1.16.2: "36h" is `2 days`, "-3d" is `3 days` and a zero
        // span is `a few seconds`. See `docs/divergences.md`.
        const DAYS_PER_MONTH: f64 = 146_097.0 / 4_800.0;
        let own_days = self.millis as f64 / DAY_MILLIS as f64;
        let own_months = self.months as f64 + self.years as f64 * 12.0;
        let days = (own_days + own_months * DAYS_PER_MONTH).abs();
        let months = (own_months + own_days / DAYS_PER_MONTH).abs();

        let round = |n: f64| n.round() as i64;
        let (seconds, minutes, hours) = (
            round(days * 86_400.0),
            round(days * 1_440.0),
            round(days * 24.0),
        );
        let (days, whole_months, years) = (round(days), round(months), round(months / 12.0));
        if seconds < 45 {
            f.write_str("a few seconds")
        } else if minutes <= 1 {
            f.write_str("a minute")
        } else if minutes < 45 {
            write!(f, "{minutes} minutes")
        } else if hours <= 1 {
            f.write_str("an hour")
        } else if hours < 22 {
            write!(f, "{hours} hours")
        } else if days <= 1 {
            f.write_str("a day")
        } else if days < 26 {
            write!(f, "{days} days")
        } else if whole_months <= 1 {
            f.write_str("a month")
        } else if whole_months < 11 {
            write!(f, "{whole_months} months")
        } else if years <= 1 {
            f.write_str("a year")
        } else {
            write!(f, "{years} years")
        }
    }
}

/// A value, as an expression produces it.
#[derive(Debug, Clone, PartialEq)]
pub enum BasesValue {
    /// A missing property, an explicit `null`, and the empty list all render
    /// blank in Obsidian's JSON, so they share this.
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    /// A tag: a string that Obsidian treats as a type of its own.
    ///
    /// Obsidian has a `TagValue` class that extends `StringValue`, and a
    /// `TagListValue` that extends `ListValue`. The class is load-bearing:
    /// `looseEquals` compares `constructor`s, so a tag is NOT loose-equal to a
    /// plain string. Measured against Obsidian 1.14.4: `tags == "project"` is
    /// false for every tag shape, while `tags[0] == "#project"` is true.
    ///
    /// The text carries the `#`. Obsidian stores a tag as `#project` and
    /// `tags[0].length` is 8, so the prefix is data rather than a display
    /// convention.
    Tag(String),
    Date(BasesDate),
    Duration(Duration),
    /// A regular-expression literal, which `matches`, `replace` and `split`
    /// take. A type of its own rather than its source text: as a string,
    /// `replace(/a.c/, "x")` would look for the three characters `a.c`.
    Regex(RegexLiteral),
    List(Vec<BasesValue>),
    /// A link to another note.
    ///
    /// `resolved` is the path it points at, when the vault could resolve it.
    /// Link equality compares resolved targets, not text, so `[[Note]]` and a
    /// frontmatter link to the same file compare equal.
    Link {
        target: String,
        display: Option<String>,
        resolved: Option<String>,
    },
    /// An external URL.
    ///
    /// A distinct type from [`BasesValue::String`] because Obsidian's own
    /// `isType` answers "url" for it, and because its method set is the
    /// String one minus `asFile`. Measured against Obsidian 1.14.4 — see
    /// `docs/divergences.md`.
    Url {
        /// The URL as written.
        text: String,
    },
    /// A file, and the lazy accessors that need the vault. Only usable inside
    /// method calls.
    File(std::sync::Arc<FileValue>),
    /// A property namespace: `note`, `formula`, or `file.properties`.
    ///
    /// A `BTreeMap` rather than a struct because these come from YAML and from
    /// user keys, so the set of names is only known at runtime. Member access on
    /// it yields the stored value; `.keys()` and `.values()` work on it.
    Namespace(std::sync::Arc<std::collections::BTreeMap<String, BasesValue>>),
}

/// Turn a link-ish string into a `FileValue`, or `None` when unresolvable.
pub type Resolver = std::sync::Arc<dyn Fn(&str) -> Option<FileValue> + Send + Sync>;

/// A file plus the accessors the vault supplies.
///
/// `Arc` rather than `Rc`, and `Send + Sync` rather than plain: rmcp serves the
/// tool surface across worker threads, so the closures have to be able to cross
/// them.
#[derive(Debug, Clone)]
pub struct FileValue {
    pub path: String,
    pub name: String,
    pub basename: String,
    /// The containing folder. The vault ROOT is `"/"`, not `""` -- confirmed
    /// against `base:query format=json` on Obsidian 1.13.7, where a root note
    /// emits `"folder": "/"` while a nested one emits `"folder": "Projects"`.
    pub folder: String,
    pub ext: String,
    pub accessors: std::sync::Arc<FileAccessors>,
    /// The host note's frontmatter, when this value stands in for `this`.
    ///
    /// `this` has to answer both as a File and as a bag of frontmatter keys,
    /// because real vaults write `this.path` and `this.projects` with the same
    /// receiver. Rust has no proxy, so the extra keys ride along here and
    /// `read_member` consults them first.
    pub overrides: Option<std::sync::Arc<std::collections::BTreeMap<String, BasesValue>>>,
}

impl PartialEq for FileValue {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
    }
}

/// The vault-side operations a `FileValue` needs.
///
/// These are the only calls into the vault from inside the evaluator, which is
/// what keeps the evaluator testable without one.
///
/// `Debug` is hand-written rather than derived: the closures cannot implement
/// it, and a derive would force every `FileValue` in a debug log to be
/// unprintable.
#[derive(Clone)]
pub struct FileAccessors {
    pub tags: std::sync::Arc<dyn Fn() -> Vec<BasesValue> + Send + Sync>,
    pub links: std::sync::Arc<dyn Fn() -> Vec<BasesValue> + Send + Sync>,
    pub embeds: std::sync::Arc<dyn Fn() -> Vec<BasesValue> + Send + Sync>,
    pub backlinks: std::sync::Arc<dyn Fn() -> Vec<BasesValue> + Send + Sync>,
    pub properties:
        std::sync::Arc<dyn Fn() -> std::collections::BTreeMap<String, BasesValue> + Send + Sync>,
    pub ctime: std::sync::Arc<dyn Fn() -> BasesDate + Send + Sync>,
    pub mtime: std::sync::Arc<dyn Fn() -> BasesDate + Send + Sync>,
    pub size: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    /// `file.tasks` is an extension: absent in Obsidian 1.13.7, which returns
    /// `null`. See `docs/divergences.md` D3.
    pub tasks: std::sync::Arc<dyn Fn() -> Vec<BasesValue> + Send + Sync>,
    pub resolve: Resolver,
    pub links_to: std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

impl std::fmt::Debug for FileAccessors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FileAccessors { .. }")
    }
}

impl FileValue {
    pub fn new(path: impl Into<String>, accessors: FileAccessors) -> Self {
        let path = path.into();
        let base = path.rsplit('/').next().unwrap_or(&path).to_string();
        let (stem, ext) = match base.rfind('.') {
            Some(i) if i > 0 => (base[..i].to_string(), base[i + 1..].to_string()),
            _ => (base.clone(), String::new()),
        };
        Self {
            folder: folder_of(&path),
            name: base.clone(),
            basename: stem,
            path,
            ext,
            accessors: std::sync::Arc::new(accessors),
            overrides: None,
        }
    }
}

/// The root is `"/"`.
pub fn folder_of(path: &str) -> String {
    match path.rfind('/') {
        Some(i) => path[..i].to_string(),
        None => "/".to_string(),
    }
}

/// A path without its extension. A leading dot is not an extension.
pub fn strip_extension(path: &str) -> String {
    match path.rfind('.') {
        Some(i) if i > 0 => path[..i].to_string(),
        _ => path.to_string(),
    }
}

/// A path without the `.md` a link may leave out, in any case.
///
/// `.md` and nothing else: `[[Foo.base]]` and `[[Foo.pdf]]` name other files, so
/// they must not reach `Foo.md`, and the note `v1.2.md` is linked as `[[v1.2]]`,
/// where the `.2` is part of its name. Measured on 1.16.2.
pub fn strip_note_extension(path: &str) -> &str {
    match path.rfind('.') {
        Some(i) if i > 0 && path[i..].eq_ignore_ascii_case(".md") => &path[..i],
        _ => path,
    }
}

/// How much text a nested value may build, every level counted, before it is
/// written plainly instead.
/// See [`BasesValue::nested_text`].
const NESTED_TEXT_LIMIT: usize = 64 * 1024;

impl BasesValue {
    /// Obsidian's truthiness: an empty list is falsy, a zero is truthy, and
    /// `""` is truthy. Only the empty list and null are falsy among the
    /// non-boolean types.
    pub fn is_truthy(&self) -> bool {
        match self {
            BasesValue::Null => false,
            BasesValue::Bool(b) => *b,
            BasesValue::List(items) => !items.is_empty(),
            _ => true,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            BasesValue::Null => true,
            BasesValue::List(items) => items.is_empty(),
            _ => false,
        }
    }

    pub fn as_tag(&self) -> Option<&str> {
        match self {
            BasesValue::Tag(text) => Some(text),
            _ => None,
        }
    }

    /// A tag, built from a frontmatter value.
    ///
    /// Obsidian forces the leading `#` on every tag (`MW`), so `project` and
    /// `#project` are the same tag. A value that is not a string is NOT a tag:
    /// Obsidian's frontmatter loader only builds a tag list when every element
    /// is a string, and a mixed list keeps its elements as they are.
    pub fn tag(text: impl Into<String>) -> Self {
        BasesValue::Tag(ensure_hash(text.into()))
    }

    pub fn as_number(&self) -> Option<f64> {
        match self {
            BasesValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// A string, or the numeric/boolean spelling of a scalar.
    ///
    /// This is what makes `==` work across types the way Obsidian's does: a
    /// number compared with the string that spells it is equal.
    pub fn to_display_string(&self) -> String {
        match self {
            BasesValue::Null => String::new(),
            BasesValue::Bool(b) => b.to_string(),
            BasesValue::Number(n) => format_number(*n),
            BasesValue::String(s) => s.clone(),
            // A tag renders as its text, `#` and all.
            BasesValue::Tag(s) => s.clone(),
            BasesValue::Date(d) => d.to_string(),
            BasesValue::Duration(d) => d.to_string(),
            BasesValue::Regex(r) => format!("/{}/{}", r.body, r.flags),
            BasesValue::List(items) if !self.holds_map() => items
                .iter()
                .map(BasesValue::element_text)
                .collect::<Vec<_>>()
                .join(", "),
            BasesValue::Link {
                target, display, ..
            } => match display {
                Some(d) => format!("[[{target}|{d}]]"),
                None => format!("[[{target}]]"),
            },
            BasesValue::Url { text } => text.clone(),
            BasesValue::File(f) => f.path.clone(),
            BasesValue::List(_) | BasesValue::Namespace(_) => self
                .nested_text(&mut { NESTED_TEXT_LIMIT })
                .unwrap_or_else(|| self.plain_nested_text()),
        }
    }

    fn holds_map(&self) -> bool {
        match self {
            BasesValue::Namespace(_) => true,
            BasesValue::List(items) => items.iter().any(BasesValue::holds_map),
            _ => false,
        }
    }

    /// The text of a map, or of a list that holds one, as Obsidian writes it.
    ///
    /// JSON, but of each value's TEXT: `{a: 2}` reads `{"a":"2"}`, and a map inside
    /// a map is a string of JSON inside the JSON. Every level escapes the quotes of
    /// the level below again, so the text doubles per level, and a note of a few
    /// hundred bytes could ask for more memory than there is. `budget` is what may
    /// still be built, over the whole value and not per map; `None` is past it.
    fn nested_text(&self, budget: &mut usize) -> Option<String> {
        let text = match self {
            BasesValue::List(items) => items
                .iter()
                .map(|item| item.nested_text(budget))
                .collect::<Option<Vec<_>>>()?
                .join(", "),
            BasesValue::Namespace(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| Some((k.clone(), v.nested_text(budget)?.into())))
                    .collect::<Option<_>>()?,
            )
            .to_string(),
            scalar => scalar.element_text(),
        };
        *budget = budget.checked_sub(text.len())?;
        Some(text)
    }

    /// The same past [`NESTED_TEXT_LIMIT`]: maps nest as JSON objects, which grows
    /// with the value. A map that holds no other reads the same either way.
    fn plain_nested_text(&self) -> String {
        match self {
            BasesValue::List(items) => items
                .iter()
                .map(BasesValue::plain_nested_text)
                .collect::<Vec<_>>()
                .join(", "),
            BasesValue::Namespace(_) => self.plain_nested_json().to_string(),
            scalar => scalar.element_text(),
        }
    }

    fn plain_nested_json(&self) -> serde_json::Value {
        match self {
            BasesValue::Namespace(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), v.plain_nested_json()))
                    .collect(),
            ),
            BasesValue::List(items) if self.holds_map() => {
                items.iter().map(BasesValue::plain_nested_json).collect()
            }
            other => other.element_text().into(),
        }
    }

    /// The text of a value held in a list or a map.
    ///
    /// Null is blank as a cell and `null` in here, so `[1, null]` reads `1, null`.
    /// Measured on 1.16.2, in cells, `toString()` and `join()` alike.
    pub fn element_text(&self) -> String {
        match self {
            BasesValue::Null => "null".to_string(),
            other => other.to_display_string(),
        }
    }

    /// The list view, used by `contains` and by list methods. A scalar is a
    /// one-element list; null is the empty list.
    pub fn to_list(&self) -> Vec<BasesValue> {
        match self {
            BasesValue::List(items) => items.clone(),
            BasesValue::Null => Vec::new(),
            other => vec![other.clone()],
        }
    }

    /// An empty namespace, used where a namespace is required but absent.
    pub fn empty_namespace() -> Self {
        BasesValue::Namespace(std::sync::Arc::new(std::collections::BTreeMap::new()))
    }

    pub fn link_target(&self) -> Option<&str> {
        match self {
            BasesValue::Link {
                target, resolved, ..
            } => Some(resolved.as_deref().unwrap_or(target)),
            _ => None,
        }
    }
}

/// A stable, total string for a namespace, used only for ordering.
fn render_namespace(map: &std::collections::BTreeMap<String, BasesValue>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={}", v.to_display_string()))
        .collect::<Vec<_>>()
        .join("\u{1}")
}

/// The tag text with a leading `#`, which is how Obsidian stores one.
///
/// Obsidian's `MW`: a tag is `#name`, and the `#` is part of the data rather
/// than a display convention -- `tags[0].length` is 8 for `#project`.
pub fn ensure_hash(text: String) -> String {
    if text.starts_with('#') {
        text
    } else {
        format!("#{text}")
    }
}

/// Whether a tag matches a needle, the way Obsidian's `tagMatches` does.
///
/// The rule, measured against Obsidian 1.14.4:
///   * both sides are lowercased, so the match is case-insensitive;
///   * the needle is normalised to a `#`-prefixed tag, so `project` and
///     `#project` are the same needle;
///   * the match is a PREFIX match on the tag, not an equality: `project`
///     matches `#project/alpha`, but `proj` matches nothing;
///   * the prefix must land on a `/` boundary, so `project` does not match
///     `#projectile`;
///   * an empty needle never matches.
///
/// This is what `tags.contains(x)` and `file.hasTag(x)` do. It is NOT what
/// `==` does, which compares the text exactly.
pub fn tag_matches(tag: &str, needle: &str) -> bool {
    let tag_lower = tag.to_lowercase();
    let needle_lower = ensure_hash(needle.to_string()).to_lowercase();
    if needle_lower.len() > tag_lower.len() {
        return false;
    }
    if !tag_lower.starts_with(&needle_lower) {
        return false;
    }
    tag_lower.len() == needle_lower.len() || tag_lower.as_bytes()[needle_lower.len()] == b'/'
}

/// A number as Obsidian spells it, which is JavaScript's `Number.prototype.toString`: `1`, `1e+21`,
/// `1e-7`, `Infinity`. Measured on 1.16.2.
pub fn format_number(n: f64) -> String {
    if n == 0.0 {
        return "0".to_string();
    }
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if (1e-6..1e21).contains(&n.abs()) {
        return format!("{n}");
    }
    let exponential = format!("{n:e}");
    if n.abs() < 1.0 {
        exponential
    } else {
        exponential.replace('e', "e+")
    }
}

/// The union of equality, ordering, and truthiness into one total comparison.
///
/// Returns `None` when the two values are not comparable at all, which is what
/// lets `==` be false rather than an error for mismatched types.
pub fn compare(a: &BasesValue, b: &BasesValue) -> Option<std::cmp::Ordering> {
    use BasesValue::*;
    use std::cmp::Ordering;

    match (a, b) {
        (Null, Null) => Some(Ordering::Equal),
        (Null, _) | (_, Null) => Some(Ordering::Less),
        (Bool(x), Bool(y)) => Some(x.cmp(y)),
        (Number(x), Number(y)) => x.partial_cmp(y),
        (String(x), String(y)) => Some(x.cmp(y)),
        // A TAG IS A STRING, AND THE `#` IS PART OF THE TEXT.
        //
        // Obsidian stores a tag as `#project`, so `tags[0] == "#project"` is
        // true and `tags[0] == "project"` is false. The `#` is data, not a
        // display convention: `tags[0].length` is 8 for `#project`.
        (Tag(x), Tag(y)) => Some(x.cmp(y)),
        // A tag against a plain string compares the TEXT, so `#project` and
        // `#project` are equal but `#project` and `project` are not.
        (Tag(x), String(y)) => Some(x.cmp(y)),
        (String(x), Tag(y)) => Some(x.cmp(y)),
        (Date(x), Date(y)) => Some(x.cmp(y)),
        // A date orders against a string that spells one, so
        // `due > "2026-01-01"` filters. Measured on 1.16.2.
        (Date(x), String(s)) => crate::stdlib::parse_date_loose(s).map(|y| x.cmp(&y)),
        (String(s), Date(y)) => crate::stdlib::parse_date_loose(s).map(|x| x.cmp(y)),
        (Duration(x), Duration(y)) => Some(x.cmp(y)),
        (List(x), List(y)) => {
            for (xa, ya) in x.iter().zip(y.iter()) {
                match compare(xa, ya) {
                    Some(Ordering::Equal) | None => continue,
                    other => return other,
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        // A list compares equal to a bare scalar only when it holds exactly one
        // element, which is Obsidian's ListValue.looseEquals against a
        // non-list. Wrapping the pair in lists instead would recurse forever,
        // because the wrapper is itself a list.
        (List(x), other) => match x.as_slice() {
            [only] => compare(only, other),
            _ => None,
        },
        (other, List(y)) => match y.as_slice() {
            [only] => compare(other, only),
            _ => None,
        },
        (Link { .. }, Link { .. }) => Some(a.link_target().cmp(&b.link_target())),
        // A URL compares as its own text, and against a STRING as that string:
        // Obsidian's `url == "https://example.com"` is true, and the URL class
        // inherits `String`'s equality. Measured against Obsidian 1.14.4.
        (Url { text }, Url { text: other }) => Some(text.cmp(other)),
        (Url { text }, String(s)) => Some(text.cmp(s)),
        (String(s), Url { text }) => Some(s.cmp(text)),
        (File(x), File(y)) => Some(x.path.cmp(&y.path)),
        // Namespaces compare by rendered content: `BasesValue` is not `Ord`, and
        // a namespace only ever reaches here when a filter sorts on it.
        (Namespace(x), Namespace(y)) => Some(render_namespace(x).cmp(&render_namespace(y))),
        // A number and the string that spells it compare equal, which is what
        // makes `file.size == 42` and `status == "active"` both behave.
        //
        // The empty string coerces to 0 rather than failing to parse, because
        // Obsidian compares raw data with JavaScript `==` and ToNumber("") is 0.
        // A string that does not convert is genuinely unordered against a
        // number, which is why `"abc" > 1` is false for every operator.
        // Split rather than merged into one `|` arm, because the arms below are
        // not symmetric: merging them compares the parsed string against the
        // number on both sides, which reverses the answer.
        (Number(n), String(s)) => js_to_number(s).and_then(|p| n.partial_cmp(&p)),
        (String(s), Number(n)) => js_to_number(s).and_then(|p| p.partial_cmp(n)),
        // A checkbox crosses with a number the same way, because a boolean's raw
        // data is 1 or 0: `true == 1`, `false == 0`, `true == 2` false.
        (Bool(x), Number(n)) => f64::from(u8::from(*x)).partial_cmp(n),
        (Number(n), Bool(x)) => n.partial_cmp(&f64::from(u8::from(*x))),
        (Bool(x), String(s)) => f64::from(u8::from(*x)).partial_cmp(&js_to_number(s)?),
        (String(s), Bool(x)) => js_to_number(s)?.partial_cmp(&f64::from(u8::from(*x))),
        _ => None,
    }
}

/// JavaScript's ToNumber for a string, as `==` and `<`/`>` apply it.
///
/// The empty string is 0, which is load-bearing: it is why `"" == 0` and
/// `"" == false` both hold in Obsidian. Anything that does not convert is None,
/// which reads as "not comparable" rather than as an error.
fn js_to_number(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Some(0.0);
    }
    trimmed.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// Equality as Bases defines it: link equality by resolved target, scalars
/// across types by their string form.
pub fn values_equal(a: &BasesValue, b: &BasesValue) -> bool {
    // Only null equals null. Obsidian's looseEquals is false for null against
    // anything else, which is what makes an empty string and an empty list both
    // *not* null: `"" == null` and `[] == null` are both false, so `!= null` is
    // the test for "this property has a value at all".
    match (a, b) {
        (BasesValue::Null, BasesValue::Null) => true,
        (BasesValue::Null, _) | (_, BasesValue::Null) => false,
        // A Link equals a STRING when the string is its target or its
        // `[[...]]` spelling: Obsidian's Link inherits String's equality and
        // compares the text. Measured against Obsidian 1.14.4:
        // `link == "Some Note"` and `link == "[[Some Note]]"` are both true.
        (
            BasesValue::Link {
                target, display, ..
            },
            BasesValue::String(s),
        )
        | (
            BasesValue::String(s),
            BasesValue::Link {
                target, display, ..
            },
        ) => {
            s == target
                || s == &format!("[[{target}]]")
                || display
                    .as_deref()
                    .is_some_and(|alias| s == &format!("[[{target}|{alias}]]"))
        }
        // A Date equals a STRING that spells it, in any form Obsidian accepts.
        // Measured against Obsidian 1.14.4: `d == "2026-01-05"` is true for a
        // date-only `d`, and `d == "2026-01-05T17:30:00"` is true for a
        // datetime `d` on the same day.
        (BasesValue::Date(x), BasesValue::String(s))
        | (BasesValue::String(s), BasesValue::Date(x)) => {
            match crate::stdlib::parse_date_loose(s) {
                Some(other) => dates_equal(x, &other),
                None => false,
            }
        }
        (BasesValue::Date(x), BasesValue::Date(y)) => dates_equal(x, y),
        // Element by element, by this same rule. `compare` cannot answer: it
        // steps over a pair it cannot order, so `[1]` and `["a"]` would tie.
        (BasesValue::List(x), BasesValue::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(xa, ya)| values_equal(xa, ya))
        }
        (BasesValue::Regex(x), BasesValue::Regex(y)) => x == y,
        _ => compare(a, b) == Some(std::cmp::Ordering::Equal),
    }
}

/// Whether two dates are equal as Obsidian's `==` sees them.
///
/// A date-only value on EITHER side compares by LOCAL CALENDAR DAY, so a
/// date-only `2026-01-05` equals every datetime on the 5th:
/// `d_only == "2026-01-05T17:30:00"`, `d_only == d_dt` and
/// `d_only == "2026-01-04T23:00:00Z"` (midnight local on the 5th) are all true.
///
/// Two datetimes compare by INSTANT, so the same local time at a different
/// offset is not equal: `d_dt == "2026-01-05T16:30:00Z"` is true while
/// `d_dt == "2026-01-05T16:30:00"` is false.
///
/// All measured against Obsidian 1.14.4. Note this is deliberately NOT
/// [`compare`]: `==` and the sort operators are different questions here, and
/// the sort has to stay instant-based.
fn dates_equal(x: &BasesDate, y: &BasesDate) -> bool {
    if x.date_only || y.date_only {
        return (x.year(), x.month(), x.day()) == (y.year(), y.month(), y.day());
    }
    x.millis() == y.millis()
}
