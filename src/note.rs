//! Note segmentation.
//!
//! A note is parsed into ordered segments that concatenate back to the original
//! bytes exactly. That invariant is what makes the write path safe: a Base
//! region is a byte span that can be preserved verbatim while everything around
//! it is editable.
//!
//! Each segment carries its own source text, so serialising a parsed note is
//! [`serialise`] over its segments -- never a reformat. Every span is a BYTE
//! offset into the note, and [`Segment::slice`] is the only public constructor:
//! a segment's text is by construction the note's bytes in that span, so the
//! invariant cannot be violated by a caller.
//!
//! Three shapes of fence matter here, and conflating any two of them is how a
//! note gets corrupted:
//!
//!   * a live ` ```base ` fence carries base YAML that Obsidian will parse;
//!   * a ` ```base-rendered ` fence is a Base region handed back by a
//!     Projection, carrying provenance on its info string and no YAML at all;
//!   * any other fence is prose.
//!
//! [`BaseFence`] is an enum rather than a struct with optional fields for
//! exactly that reason: live and rendered are the same type only if a value
//! cannot claim to be both.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::OnceLock;

use regex::Regex;
use serde_yaml::Value as Yaml;

use crate::ast::Span;
use crate::value::BasesValue;

/// Note properties: the frontmatter of a note, as the evaluator reads them.
pub type Properties = BTreeMap<String, BasesValue>;

/// Which of the four segment shapes this is.
///
/// The spellings are the TypeScript's, because they are what a note's own text
/// calls them: `baseEmbed` is `![[X.base]]` and `baseFence` is ` ```base `.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentKind {
    Frontmatter,
    Prose,
    BaseEmbed,
    BaseFence,
}

impl SegmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SegmentKind::Frontmatter => "frontmatter",
            SegmentKind::Prose => "prose",
            SegmentKind::BaseEmbed => "baseEmbed",
            SegmentKind::BaseFence => "baseFence",
        }
    }
}

/// What a segment is, beyond its bytes and its span.
#[derive(Debug, Clone, PartialEq)]
pub enum SegmentBody {
    /// The frontmatter block at the top of the note.
    Frontmatter(Frontmatter),
    /// Anything editable: the note's own text.
    Prose,
    /// An inline `![[Foo.base]]` embed, on a line of its own.
    BaseEmbed(BaseEmbed),
    /// An inline ` ```base ` fenced block.
    BaseFence(BaseFence),
}

impl SegmentBody {
    pub fn kind(&self) -> SegmentKind {
        match self {
            SegmentBody::Frontmatter(_) => SegmentKind::Frontmatter,
            SegmentBody::Prose => SegmentKind::Prose,
            SegmentBody::BaseEmbed(_) => SegmentKind::BaseEmbed,
            SegmentBody::BaseFence(_) => SegmentKind::BaseFence,
        }
    }
}

/// The frontmatter block at the top of a note.
#[derive(Debug, Clone, PartialEq)]
pub struct Frontmatter {
    /// The parsed properties, shared with [`ParsedNote::frontmatter`] so a
    /// lookup is not a second copy of the block.
    pub data: Arc<Properties>,
    /// True when the block was present but failed to parse.
    pub malformed: bool,
}

/// An inline `![[Foo.base]]` embed: a Base region, and the only `.base` form
/// that can appear in prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseEmbed {
    /// The `.base` file this embed points at, as written in the link.
    pub base_path: String,
    /// The `#View` selector, when the embed pins one.
    pub view_name: Option<String>,
}

/// An inline ` ```base ` fenced block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseFence {
    /// A live fence. The YAML lives in the note rather than in a `.base` file,
    /// and Obsidian binds `this` to the containing note.
    Live {
        /// The base YAML carried in the fence.
        yaml: String,
    },
    /// A ` ```base-rendered ` fence: a Base region handed back by a Projection.
    ///
    /// It has no live YAML, so it is replaced rather than stored -- Obsidian
    /// would keep it as an inert block, leaving a dead copy of the rendered
    /// rows in the note.
    Rendered {
        /// The Base it was rendered from, from the fence's `path=` attribute.
        base_path: Option<String>,
        /// The `#View` it pinned, from the fence's `view=` attribute.
        view_name: Option<String>,
    },
}

impl BaseFence {
    /// The base YAML of a live fence. `None` for a rendered one, which has none.
    pub fn yaml(&self) -> Option<&str> {
        match self {
            BaseFence::Live { yaml } => Some(yaml),
            BaseFence::Rendered { .. } => None,
        }
    }

    /// `None` for a live fence, which carries its YAML instead of a path.
    pub fn base_path(&self) -> Option<&str> {
        match self {
            BaseFence::Live { .. } => None,
            BaseFence::Rendered { base_path, .. } => base_path.as_deref(),
        }
    }

    /// The `#View` a rendered fence pinned, from its `view=` attribute.
    pub fn view_name(&self) -> Option<&str> {
        match self {
            BaseFence::Live { .. } => None,
            BaseFence::Rendered { view_name, .. } => view_name.as_deref(),
        }
    }

    /// True for a fence a Projection produced rather than one Obsidian parses.
    pub fn is_rendered(&self) -> bool {
        matches!(self, BaseFence::Rendered { .. })
    }
}

/// One span of a note, carrying the bytes it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    span: Span,
    raw: String,
    body: SegmentBody,
}

impl Segment {
    /// A segment covering `[span]` of `note`, holding exactly those bytes.
    ///
    /// Taking the note and the span together is deliberate: the round-trip
    /// invariant is only worth anything if no caller can invent a segment whose
    /// text disagrees with its span.
    pub fn slice(note: &str, span: Span, body: SegmentBody) -> Self {
        Self::new(note[span.start..span.end].to_string(), span, body)
    }

    fn new(raw: String, span: Span, body: SegmentBody) -> Self {
        Self { span, raw, body }
    }

    /// Exact source text, including any delimiters.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// The byte span this segment occupies in its note.
    pub fn span(&self) -> Span {
        self.span
    }

    pub fn start(&self) -> usize {
        self.span.start
    }

    pub fn end(&self) -> usize {
        self.span.end
    }

    pub fn kind(&self) -> SegmentKind {
        self.body.kind()
    }

    pub fn body(&self) -> &SegmentBody {
        &self.body
    }

    pub fn frontmatter(&self) -> Option<&Frontmatter> {
        match &self.body {
            SegmentBody::Frontmatter(fm) => Some(fm),
            _ => None,
        }
    }

    pub fn base_embed(&self) -> Option<&BaseEmbed> {
        match &self.body {
            SegmentBody::BaseEmbed(embed) => Some(embed),
            _ => None,
        }
    }

    pub fn base_fence(&self) -> Option<&BaseFence> {
        match &self.body {
            SegmentBody::BaseFence(fence) => Some(fence),
            _ => None,
        }
    }

    /// The `.base` file this region points at, whether from a link or from a
    /// rendered fence's `path=` attribute. `None` for a live fence, which
    /// carries its YAML instead of a path.
    pub fn base_path(&self) -> Option<&str> {
        match &self.body {
            SegmentBody::BaseEmbed(embed) => Some(&embed.base_path),
            SegmentBody::BaseFence(fence) => fence.base_path(),
            _ => None,
        }
    }

    /// The `#View` this region pins, if any.
    pub fn view_name(&self) -> Option<&str> {
        match &self.body {
            SegmentBody::BaseEmbed(embed) => embed.view_name.as_deref(),
            SegmentBody::BaseFence(fence) => fence.view_name(),
            _ => None,
        }
    }

    /// The live base YAML of a ` ```base ` fence, and nothing else.
    pub fn yaml(&self) -> Option<&str> {
        self.base_fence().and_then(BaseFence::yaml)
    }

    /// True for a fence a Projection produced.
    pub fn is_rendered(&self) -> bool {
        self.base_fence().is_some_and(BaseFence::is_rendered)
    }
}

/// `![[Target]]` with an optional `#heading`, `#^block` and `|display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WikiLink {
    pub target: String,
    /// The `#...` subpath, if any. Not used for link equality.
    pub subpath: Option<String>,
    pub display: Option<String>,
    pub embedded: bool,
    /// Byte offsets into the note text.
    pub start: usize,
    pub end: usize,
}

impl WikiLink {
    pub fn span(&self) -> Span {
        Span {
            start: self.start,
            end: self.end,
        }
    }
}

/// A checkbox in the body, with the text after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskItem {
    pub checked: bool,
    /// The text after the checkbox, with the checkbox stripped.
    pub text: String,
    /// The 0-based line within the body, i.e. after the frontmatter block.
    pub line: usize,
}

/// A note, segmented, plus the facts Bases derives from it.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedNote {
    pub path: String,
    pub segments: Vec<Segment>,
    /// The note's frontmatter properties, shared with its frontmatter segment.
    pub frontmatter: Arc<Properties>,
    /// The links in the frontmatter as target and text, in the order `file.links`
    /// lists them, which [`Properties`] has already lost.
    pub frontmatter_links: Vec<(String, Option<String>)>,
    /// Every link in the body, in document order.
    pub links: Vec<WikiLink>,
    /// The embeds among those links, in document order.
    pub embeds: Vec<WikiLink>,
    /// Checkboxes found in the body, in document order.
    pub tasks: Vec<TaskItem>,
    /// Inline `#tags` found in the body, without the `#`.
    pub inline_tags: Vec<String>,
    pub malformed_frontmatter: bool,
}

/// Segment kinds that occupy a Base region: an embed or a fence.
pub fn is_base_region(segment: &Segment) -> bool {
    matches!(
        segment.kind(),
        SegmentKind::BaseEmbed | SegmentKind::BaseFence
    )
}

/// Segment kinds that are a `.base` embed rather than an inline fence.
pub fn is_base_embed(segment: &Segment) -> bool {
    segment.kind() == SegmentKind::BaseEmbed
}

/// Serialise segments back to text. Byte-exact when unmodified.
pub fn serialise(segments: &[Segment]) -> String {
    segments.iter().map(Segment::raw).collect()
}

/// Parse a note into ordered segments plus the derived facts Bases needs.
pub fn parse_note(path: impl Into<String>, text: &str) -> ParsedNote {
    let mut segments: Vec<Segment> = Vec::new();
    let mut pos = 0;

    // Frontmatter must be the very first thing in the file.
    let mut properties: Arc<Properties> = Arc::new(Properties::new());
    let mut malformed = false;
    let mut frontmatter_links = Vec::new();
    if let Some(block) = frontmatter_block(text) {
        match parse_frontmatter(block.yaml) {
            Some(yaml) => {
                properties = Arc::new(yaml_properties(&yaml));
                collect_frontmatter_links(&yaml, &mut frontmatter_links);
            }
            None => malformed = true,
        }
        let span = Span {
            start: 0,
            end: block.raw.len(),
        };
        let body = SegmentBody::Frontmatter(Frontmatter {
            data: Arc::clone(&properties),
            malformed,
        });
        segments.push(Segment::slice(text, span, body));
        pos = span.end;
    }

    let body_start = pos;
    for block in code_blocks(&text[body_start..]) {
        let Some(fence) = block.fence.filter(|fence| fence.at_line_start) else {
            continue;
        };
        let body = match fence_language(&fence.info).as_str() {
            // A live fence: the base lives in the note.
            "base" => SegmentBody::BaseFence(BaseFence::Live {
                yaml: fence.body.to_string(),
            }),
            // A rendered fence is a Base region the agent got back from a
            // Projection. It carries no live YAML, so it must never reach
            // disk. Tagging it here lets reconciliation swap it back for the
            // region it replaced, matched on the Base path it records.
            RENDER_FENCE_LANG => {
                let attrs = fence_attrs(&fence.info);
                SegmentBody::BaseFence(BaseFence::Rendered {
                    base_path: attrs.get("path").cloned(),
                    view_name: attrs.get("view").cloned(),
                })
            }
            _ => SegmentBody::Prose,
        };
        let span = Span {
            start: body_start + block.span.start,
            end: body_start + block.span.end,
        };
        if span.start > pos {
            let prose = Span {
                start: pos,
                end: span.start,
            };
            segments.push(Segment::slice(text, prose, SegmentBody::Prose));
        }
        segments.push(Segment::slice(text, span, body));
        pos = span.end;
    }
    if pos < text.len() {
        let prose = Span {
            start: pos,
            end: text.len(),
        };
        segments.push(Segment::slice(text, prose, SegmentBody::Prose));
    }

    let links = extract_links(text);
    ParsedNote {
        path: path.into(),
        malformed_frontmatter: malformed,
        frontmatter: properties,
        frontmatter_links,
        // The embeds are the links that are embeds; nothing else produces one.
        embeds: links.iter().filter(|link| link.embedded).cloned().collect(),
        tasks: extract_tasks(text),
        inline_tags: extract_inline_tags(text),
        segments,
        links,
    }
}

/// Parse a note and split base embeds into their own segments.
pub fn parse_note_with_embeds(path: impl Into<String>, text: &str) -> ParsedNote {
    let mut note = parse_note(path, text);
    note.segments = merge_adjacent_prose(split_base_embeds(&note.segments, &outside_code(text)));
    note
}

/// Split the prose into base-embed segments and the prose between them.
///
/// A `.base` embed occupies its own region; the surrounding prose is untouched.
/// `outside_code` is the whole note with its code blocks blanked: an embed quoted
/// in one is an example, and Obsidian renders nothing there.
fn split_base_embeds(segments: &[Segment], outside_code: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::with_capacity(segments.len());
    for segment in segments {
        let SegmentBody::Prose = segment.body() else {
            out.push(segment.clone());
            continue;
        };
        let raw = segment.raw();
        let mut cursor = 0;
        // Matches `![[Foo.base]]` / `![[Foo.base#View]]`, optionally with a
        // display suffix, on a line of its own.
        for caps in base_embed_re().captures_iter(&outside_code[segment.start()..segment.end()]) {
            let whole = caps.get(0).expect("group 0 of a match always participates");
            if whole.start() > cursor {
                push_prose(
                    &mut out,
                    &raw[cursor..whole.start()],
                    segment.start() + cursor,
                    segment.start() + whole.start(),
                );
            }
            let subpath = caps.get(3).and_then(|m| m.as_str().strip_prefix('#'));
            // The match runs one byte past the region on a CRLF line; see
            // `region_end`.
            let end = region_end(raw, whole.end());
            out.push(Segment::new(
                raw[whole.start()..end].to_string(),
                Span {
                    start: segment.start() + whole.start(),
                    end: segment.start() + end,
                },
                SegmentBody::BaseEmbed(BaseEmbed {
                    base_path: caps
                        .get(2)
                        .expect("group 2 is the target")
                        .as_str()
                        .to_string(),
                    view_name: subpath.filter(|s| !s.is_empty()).map(str::to_string),
                }),
            ));
            cursor = end;
        }
        if cursor < raw.len() {
            push_prose(
                &mut out,
                &raw[cursor..],
                segment.start() + cursor,
                segment.end(),
            );
        }
    }
    out
}

/// Where a `base_embed_re` match ending at `matched_end` really ends.
///
/// A match is one byte longer than the Base region on a CRLF line, and that
/// byte is load-bearing. See `docs/divergences.md` D8.
///
/// A match always contains the embed itself, so trimming one byte can never
/// produce an empty or inverted span.
fn region_end(raw: &str, matched_end: usize) -> usize {
    if raw[..matched_end].ends_with('\r') {
        matched_end - 1
    } else {
        matched_end
    }
}

/// A prose segment carrying `raw`, which spans `[start, end)` of its note.
fn push_prose(out: &mut Vec<Segment>, raw: &str, start: usize, end: usize) {
    out.push(Segment::new(
        raw.to_string(),
        Span { start, end },
        SegmentBody::Prose,
    ));
}

/// Merge prose that ended up split, so a note reads as the blocks it has.
fn merge_adjacent_prose(segments: Vec<Segment>) -> Vec<Segment> {
    let mut merged: Vec<Segment> = Vec::with_capacity(segments.len());
    for segment in segments {
        let joins = merged.last().is_some_and(|prev| {
            prev.kind() == SegmentKind::Prose
                && segment.kind() == SegmentKind::Prose
                && prev.end() == segment.start()
        });
        if !joins {
            merged.push(segment);
            continue;
        }
        let prev = merged
            .last_mut()
            .expect("there is a previous segment to join");
        prev.raw.push_str(&segment.raw);
        prev.span.end = segment.end();
    }
    merged
}

/// A matched frontmatter block: its whole source text, and its YAML body.
struct FrontmatterBlock<'a> {
    raw: &'a str,
    yaml: &'a str,
}

/// The frontmatter block, when the note opens with one.
///
/// Frontmatter must be the very first thing in the file. The leading BOM is
/// Obsidian's, and the closing `---` may sit at EOF with no newline after it.
fn frontmatter_block(text: &str) -> Option<FrontmatterBlock<'_>> {
    let caps = frontmatter_re().captures(text)?;
    let whole = caps.get(0).expect("group 0 of a match always participates");
    Some(FrontmatterBlock {
        raw: &text[..whole.end()],
        yaml: caps.get(1).map_or("", |m| m.as_str()),
    })
}

/// The properties of a frontmatter block, and whether it failed to parse.
///
/// A malformed block degrades to "no properties" rather than failing the whole
/// note, matching how loaders generally behave. A block that parses to
/// something other than a mapping -- a bare list, a scalar -- has no properties
/// either, and that is not malformed.
fn parse_frontmatter(yaml: &str) -> Option<Yaml> {
    serde_yaml::from_str::<Yaml>(yaml).ok()
}

/// Every link in the frontmatter, at any depth, as Obsidian walks it.
///
/// A string is a link when all of it is one, `[[wiki]]` or `[markdown](style)`, and
/// that goes for a tag too. The order is the written one, except that whole-number
/// keys come first and in ascending order: Obsidian holds a mapping as a JavaScript
/// object. Measured on 1.16.2.
fn collect_frontmatter_links(value: &Yaml, out: &mut Vec<(String, Option<String>)>) {
    match value {
        Yaml::String(text) => out.extend(frontmatter_link(text)),
        Yaml::Sequence(items) => items
            .iter()
            .for_each(|item| collect_frontmatter_links(item, out)),
        Yaml::Mapping(entries) => {
            let mut entries: Vec<(String, &Yaml)> = entries
                .iter()
                .map(|(key, item)| (yaml_key(key), item))
                .collect();
            // A stable sort, so every other key keeps its place.
            entries.sort_by_key(|(key, _)| array_index(key).unwrap_or(u32::MAX));
            for (_, item) in entries {
                collect_frontmatter_links(item, out);
            }
        }
        Yaml::Tagged(tagged) => collect_frontmatter_links(&tagged.value, out),
        _ => {}
    }
}

fn frontmatter_link(text: &str) -> Option<(String, Option<String>)> {
    let inner = text
        .strip_prefix("[[")
        .and_then(|rest| rest.strip_suffix("]]"));
    let (target, display) = if let Some(inner) = inner {
        split_wikilink(inner)
    } else {
        let caps = frontmatter_md_link_re().captures(text)?;
        let href = caps.get(2)?.as_str();
        let href = href
            .strip_prefix('<')
            .and_then(|href| href.strip_suffix('>'))
            .unwrap_or(href)
            .trim();
        if !is_vault_href(href) {
            return None;
        }
        let display = caps.get(1).map(|display| display.as_str().to_string());
        // Unlike the body, the frontmatter keeps an href it cannot decode.
        let href = decode_uri(href).unwrap_or_else(|| href.to_string());
        (link_target_text(&href), display)
    };
    (!target.is_empty()).then_some((target, display))
}

/// Whether a markdown href names something in the vault: anything with a colon is
/// a URL to Obsidian, unless it says that it is relative.
fn is_vault_href(href: &str) -> bool {
    href.starts_with("./") || href.starts_with("../") || !href.contains(':')
}

/// The number a key spells, when JavaScript would order the key by it.
fn array_index(key: &str) -> Option<u32> {
    key.parse::<u32>()
        .ok()
        .filter(|index| *index < u32::MAX && index.to_string() == key)
}

/// A YAML mapping as note properties.
///
/// Keys are taken in sorted order because [`BasesValue`] has no map type but
/// `BTreeMap`; that is the one place a note's property order is not the order it
/// was written in. `file.links` needs that order, and has
/// [`collect_frontmatter_links`] for it.
///
/// The `tags` property is special: Obsidian types it as a TAG LIST, and a tag
/// is a distinct type rather than a plain string. That is load-bearing for
/// equality -- `tags == "project"` is false in Obsidian because a tag list is
/// never loose-equal to a bare string, while `tags[0] == "#project"` is true
/// because the `#` is part of the tag's text.
fn yaml_properties(value: &Yaml) -> Properties {
    let Yaml::Mapping(entries) = value else {
        return Properties::new();
    };
    entries
        .iter()
        .map(|(key, item)| {
            let key = yaml_key(key);
            (key.clone(), yaml_property_value(&key, item))
        })
        .collect()
}

/// One property value, which its KEY can type: `tags` holds tags.
pub(crate) fn yaml_property_value(key: &str, value: &Yaml) -> BasesValue {
    let value = yaml_value(value);
    if key.eq_ignore_ascii_case("tags") {
        tag_list(value)
    } else {
        value
    }
}

/// A `tags` property as Obsidian types it: a list of tags.
///
/// Obsidian's frontmatter loader only builds a tag list when the value is a
/// list of strings, or a single string; anything else keeps its own shape.
/// Measured against Obsidian 1.14.4: `tags: [project]` gives `["#project"]`,
/// `tags: project` gives `["#project"]`, and `tags: [42]` stays `[42]` -- a
/// Number, whose `isType("string")` is false and whose `.length` is an error.
///
/// A MIXED list (`tags: [project, 42]`) is an ordinary list, so its strings keep
/// whatever `#` the page carried and are coerced like those of any other
/// property: `tags: [42, "2024-01-01"]` holds a Date. Measured on 1.16.2.
fn tag_list(value: BasesValue) -> BasesValue {
    match &value {
        BasesValue::String(text) => BasesValue::List(vec![BasesValue::tag(text.clone())]),
        BasesValue::List(items)
            if items
                .iter()
                .all(|item| matches!(item, BasesValue::String(_))) =>
        {
            BasesValue::List(
                items
                    .iter()
                    .map(|item| match item {
                        BasesValue::String(text) => BasesValue::tag(text.clone()),
                        other => other.clone(),
                    })
                    .collect(),
            )
        }
        _ => value,
    }
}

/// A YAML value as the value lattice reads it.
///
/// A nested mapping is a namespace, so `note.x.y` reaches into it. A tagged
/// value is the value it tags, which is what an explicit `!!str 3` asks for.
fn yaml_value(value: &Yaml) -> BasesValue {
    match value {
        Yaml::Null => BasesValue::Null,
        Yaml::Bool(b) => BasesValue::Bool(*b),
        Yaml::Number(n) => yaml_number(n),
        Yaml::String(s) => BasesValue::String(s.clone()),
        Yaml::Sequence(items) => BasesValue::List(items.iter().map(yaml_value).collect()),
        Yaml::Mapping(_) => BasesValue::Namespace(Arc::new(yaml_properties(value))),
        Yaml::Tagged(tagged) => yaml_value(&tagged.value),
    }
}

/// A YAML number as a `BasesValue::Number`.
///
/// `.nan` and `.inf` have no number in the lattice, and a property that cannot
/// be compared must not claim to hold one.
fn yaml_number(number: &serde_yaml::Number) -> BasesValue {
    match number.as_f64() {
        Some(n) if n.is_finite() => BasesValue::Number(n),
        _ => BasesValue::Null,
    }
}

/// A YAML key as the property name Bases looks it up by.
///
/// YAML allows non-string keys, and JavaScript coerced them to strings when it
/// built the object, so the same spellings are used rather than dropping the
/// property.
fn yaml_key(key: &Yaml) -> String {
    match key {
        Yaml::String(s) => s.clone(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Null => "null".to_string(),
        Yaml::Number(n) => match yaml_number(n) {
            BasesValue::Number(n) => crate::value::format_number(n),
            _ => "null".to_string(),
        },
        other => serde_yaml::to_string(other)
            .map_or_else(|_| String::new(), |s| s.trim_end().to_string()),
    }
}

/// The fence language of a rendered Base region.
///
/// Duplicated rather than imported from the renderer: the renderer depends on
/// this parser, so importing the constant back would close the cycle. The
/// renderer emits this exact string, and the round-trip test in `tests/note.rs`
/// pins the two spellings together.
pub const RENDER_FENCE_LANG: &str = "base-rendered";

/// A block of code, and the fence around it when it has one.
struct CodeBlock<'a> {
    /// From the start of its first line to the end of its last, or to the end of the
    /// note for a fence nothing closes.
    span: Span,
    fence: Option<Fence<'a>>,
}

struct Fence<'a> {
    /// A backtick fence with nothing before it on its line, which is the only kind
    /// that can hold a Base region.
    at_line_start: bool,
    /// Everything after the opening fence, e.g. `base-rendered path="T.base"`.
    info: String,
    /// The text between the opening and closing fences.
    body: &'a str,
}

/// The info string of every fence, in lists and quotes and with tildes as well.
pub(crate) fn fence_infos(text: &str) -> Vec<String> {
    code_blocks(text)
        .into_iter()
        .filter_map(|block| block.fence.map(|fence| fence.info))
        .collect()
}

/// A fence that has opened and not closed yet.
struct OpenFence {
    start: usize,
    mark: u8,
    run: usize,
    quoted: bool,
    /// The column the list item around it starts its content at.
    container: usize,
    at_line_start: bool,
    info: String,
    body_start: usize,
}

impl OpenFence {
    fn is_closed_by(&self, line: &LineShape<'_>) -> bool {
        let (mark, run, rest) = line.run();
        mark == self.mark
            && run >= self.run
            && rest.trim().is_empty()
            && line.quoted == self.quoted
            && line.item.is_none()
            && line.indent < self.container + CODE_INDENT
    }

    /// Whether the quote or list item around the fence goes on in this line.
    fn holds(&self, line: &LineShape<'_>) -> bool {
        if self.quoted {
            line.quoted
        } else {
            line.is_blank() || line.outer_indent >= self.container
        }
    }

    fn into_block(self, text: &str, body_end: usize, end: usize) -> CodeBlock<'_> {
        CodeBlock {
            span: Span {
                start: self.start,
                end,
            },
            fence: Some(Fence {
                at_line_start: self.at_line_start,
                info: self.info,
                body: &text[self.body_start..body_end.max(self.body_start)],
            }),
        }
    }
}

/// A list item a line opens or continues.
#[derive(Clone, Copy)]
struct ListItem {
    /// The column its content starts at.
    content: usize,
    /// The column from which a line after a blank one is code. A first-to-ninth
    /// numbered item is read as if its number had a space before it.
    code: usize,
}

const CODE_INDENT: usize = 4;

/// Every fenced and indented code block, in order.
///
/// One reading for Base regions, links, tags and tasks alike. The rules were
/// measured on Obsidian 1.16.2 and are tabled in `docs/divergences.md`, D11. They
/// are CommonMark's, except where [`ListItem::code`] says otherwise.
fn code_blocks(text: &str) -> Vec<CodeBlock<'_>> {
    let mut blocks = Vec::new();
    let mut open: Option<OpenFence> = None;
    let mut list: Option<ListItem> = None;
    let mut indented_code = false;
    let mut after_blank = true;
    let mut previous_end = 0;
    for line in Lines::from(text.as_bytes(), 0) {
        let shape = LineShape::of(&text[line.start..line.content_end]);
        let blank = shape.is_blank();
        if let Some(fence) = open.take() {
            let held = fence.holds(&shape);
            if held && fence.is_closed_by(&shape) {
                blocks.push(fence.into_block(text, line.start, line.content_end));
                after_blank = true;
                previous_end = line.content_end;
                continue;
            }
            // A line that leaves the container still belongs to the fence, the way
            // a paragraph runs on, unless something else can start there.
            let lazy = !after_blank && !blank && !shape.interrupts(None);
            if held || lazy {
                open = Some(fence);
                after_blank = blank;
                previous_end = line.content_end;
                continue;
            }
            blocks.push(fence.into_block(text, line.start, previous_end));
            after_blank = true;
        }
        previous_end = line.content_end;

        let starts_a_block = shape.interrupts(list);
        if let Some(item) = shape.item {
            list = Some(item);
        } else if !blank && (after_blank || starts_a_block) {
            list = list.and_then(|item| item.left_by(shape.outer_indent));
        }
        if shape.opens_fence(list) {
            let (mark, run, rest) = shape.run();
            open = Some(OpenFence {
                start: line.start,
                mark,
                run,
                quoted: shape.quoted,
                container: if shape.quoted {
                    0
                } else {
                    list.map_or(0, |item| item.content)
                },
                at_line_start: mark == b'`' && shape.inner == 0,
                info: rest.trim().to_string(),
                body_start: line.next.unwrap_or(text.len()),
            });
            indented_code = false;
            after_blank = false;
            continue;
        }
        if !blank {
            let code_from = list.map_or(CODE_INDENT, |item| item.code);
            indented_code = !shape.quoted
                && shape.item.is_none()
                && shape.indent >= code_from
                && (after_blank || indented_code);
            if indented_code {
                blocks.push(CodeBlock {
                    span: Span {
                        start: line.start,
                        end: line.content_end,
                    },
                    fence: None,
                });
            }
        }
        after_blank = blank || (shape.is_heading() && shape.is_near(list));
    }
    if let Some(fence) = open {
        // With no line after the opening one there is no body, and no Base in it.
        let has_body = fence.body_start < text.len();
        let mut block = fence.into_block(text, text.len(), text.len());
        if let Some(fence) = &mut block.fence {
            fence.at_line_start &= has_body;
        }
        blocks.push(block);
    }
    blocks
}

impl ListItem {
    fn left_by(self, indent: usize) -> Option<Self> {
        if indent >= self.content {
            return Some(self);
        }
        (indent >= 2).then_some(Self {
            content: indent,
            code: indent + CODE_INDENT,
        })
    }
}

/// What a line has in front of its text.
struct LineShape<'a> {
    /// The columns before anything at all.
    outer_indent: usize,
    /// The columns between the last quote mark, or the start, and what follows it.
    indent: usize,
    quoted: bool,
    /// The innermost list item the line opens.
    item: Option<ListItem>,
    /// Where the text starts, past every quote mark and list marker.
    inner: usize,
    /// The columns between the innermost list marker's content and the text.
    inner_indent: usize,
    text: &'a str,
}

impl<'a> LineShape<'a> {
    fn of(line: &'a str) -> Self {
        let bytes = line.as_bytes();
        let mut shape = LineShape {
            outer_indent: 0,
            indent: 0,
            quoted: false,
            item: None,
            inner: 0,
            inner_indent: 0,
            text: line,
        };
        let mut base = 0;
        let (mut at, mut column) = skip_spacing(bytes, 0, 0);
        shape.outer_indent = column;
        loop {
            shape.indent = if shape.item.is_none() {
                column - base
            } else {
                shape.indent
            };
            shape.inner = at;
            shape.inner_indent = column - base;
            if bytes.get(at) == Some(&b'>') && column - base < CODE_INDENT {
                shape.quoted = true;
                at += 1;
                column += 1;
                if bytes.get(at) == Some(&b' ') {
                    at += 1;
                    column += 1;
                }
                base = column;
                (at, column) = skip_spacing(bytes, at, column);
                continue;
            }
            let Some(marker) = list_marker(&bytes[at..]) else {
                break;
            };
            let after = column + marker.width;
            let (next, next_column) = skip_spacing(bytes, at + marker.width, after);
            // Nothing but spacing, or code from the first line on.
            let content = if next == bytes.len() || next_column - after > CODE_INDENT {
                after + 1
            } else {
                next_column
            };
            let slack = usize::from(marker.single_digit && (content - column) % 2 == 1);
            shape.item = Some(ListItem {
                content,
                code: content + slack + CODE_INDENT,
            });
            base = content;
            (at, column) = (next, next_column.max(content));
        }
        shape
    }

    fn rest(&self) -> &'a str {
        &self.text[self.inner..]
    }

    fn is_blank(&self) -> bool {
        self.item.is_none() && self.rest().trim().is_empty() && !self.quoted
    }

    fn is_heading(&self) -> bool {
        let level = self.rest().bytes().take_while(|&byte| byte == b'#').count();
        (1..=6).contains(&level) && matches!(self.rest().as_bytes().get(level), None | Some(b' '))
    }

    /// The fence character the text starts with, how many of it, and what follows.
    fn run(&self) -> (u8, usize, &'a str) {
        let rest = self.rest();
        let mark = match rest.as_bytes().first() {
            Some(&mark @ (b'`' | b'~')) => mark,
            _ => return (0, 0, rest),
        };
        let run = rest.bytes().take_while(|&byte| byte == mark).count();
        (mark, run, &rest[run..])
    }

    fn opens_fence(&self, list: Option<ListItem>) -> bool {
        let (mark, run, rest) = self.run();
        // A backtick in the info string makes the line inline code.
        run >= 3 && !(mark == b'`' && rest.contains('`')) && self.is_near(list)
    }

    /// Whether the text is less than a code block's indentation past its container.
    fn is_near(&self, list: Option<ListItem>) -> bool {
        let container = match list {
            Some(item) if self.item.is_none() && !self.quoted => item.content,
            _ => 0,
        };
        self.inner_indent < container + CODE_INDENT
    }

    /// Whether the line starts something of its own rather than running on.
    fn interrupts(&self, list: Option<ListItem>) -> bool {
        self.item.is_some() || self.quoted || self.is_heading() || self.opens_fence(list)
    }
}

struct ListMarker {
    width: usize,
    single_digit: bool,
}

/// The bullet or number `bytes` starts with, spacing after it not included.
fn list_marker(bytes: &[u8]) -> Option<ListMarker> {
    let digits = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let width = match bytes.get(digits)? {
        b'-' | b'*' | b'+' if digits == 0 => 1,
        b'.' | b')' if (1..=9).contains(&digits) => digits + 1,
        _ => return None,
    };
    matches!(bytes.get(width), None | Some(b' ' | b'\t')).then_some(ListMarker {
        width,
        single_digit: digits == 1,
    })
}

/// Past the spaces and tabs from `at`, counting columns from `column`.
fn skip_spacing(bytes: &[u8], mut at: usize, mut column: usize) -> (usize, usize) {
    while let Some(&byte) = bytes.get(at) {
        match byte {
            b' ' => column += 1,
            b'\t' => column += 4 - column % 4,
            _ => break,
        }
        at += 1;
    }
    (at, column)
}

/// The `key="value"` pairs on a fence info string.
///
/// The Projection writes ```` ```base-rendered path="Tickets.base" view="All" ````,
/// and those are the only thing tying a rendered fence back to the Base region
/// it came from. Reading them is what lets `write_note` round-trip a Projection
/// the agent edited, instead of writing the rendered fence to disk.
pub fn fence_attrs(info: &str) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    for caps in fence_attr_re().captures_iter(info) {
        let key = caps.get(1).expect("group 1 is the key").as_str();
        let value = caps.get(2).expect("group 2 is the value").as_str();
        attrs.insert(key.to_string(), unescape_attr(value));
    }
    attrs
}

/// Escape a value for a quoted attribute on a fence info string.
///
/// The info string is one line and may hold no backtick, so those are escaped
/// along with the quote and the backslash: a view called `` a`b `` or one with a
/// line break in its name would otherwise stop the line from being a fence at
/// all, and the rendered rows would reach disk as prose. Lives beside
/// [`fence_attrs`] so that writing and reading are one rule.
pub fn escape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '`' => out.push_str("\\x60"),
            other => out.push(other),
        }
    }
    out
}

/// The inverse of [`escape_attr`]. An escape it does not know is kept as
/// written, since a fence can be typed by hand.
fn unescape_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let known = [
            ("\\", '\\'),
            ("\"", '"'),
            ("n", '\n'),
            ("r", '\r'),
            ("x60", '`'),
        ];
        match known.iter().find(|(code, _)| rest.starts_with(code)) {
            Some((code, c)) => {
                out.push(*c);
                rest = &rest[code.len()..];
            }
            None => out.push('\\'),
        }
    }
    out.push_str(rest);
    out
}

/// The language of a fence: the FIRST whitespace-delimited token of its info
/// string.
///
/// The rest of the info string is attributes.
/// ```` ```base-rendered path="Tickets.base" ```` is a rendered region, not
/// prose, and a language that swallowed `path="..."` would match neither.
fn fence_language(info: &str) -> String {
    info.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

/// Every wikilink and markdown link in the body, with offsets relative to
/// `text`. A link in the frontmatter is a property value, and the vault reads it
/// from there.
pub fn extract_links(text: &str) -> Vec<WikiLink> {
    let mut out: Vec<WikiLink> = Vec::new();
    // A link quoted in code is not a link, in Obsidian or here.
    let blanked = blank_code(text);
    let text = blanked.as_str();
    for caps in wiki_link_re().captures_iter(text) {
        let whole = caps.get(0).expect("group 0 of a match always participates");
        let inner = caps.get(2).expect("group 2 is the link body").as_str();
        let (target_with_subpath, display) = split_wikilink(inner);
        // A subpath may also appear before the pipe.
        let (target, subpath) = match target_with_subpath.split_once('#') {
            Some((target, subpath)) => (target.to_string(), Some(subpath.to_string())),
            None => (target_with_subpath, None),
        };
        out.push(WikiLink {
            target,
            subpath,
            display,
            embedded: caps.get(1).is_some(),
            start: whole.start(),
            end: whole.end(),
        });
    }

    for caps in md_link_re().captures_iter(text) {
        let whole = caps.get(0).expect("group 0 of a match always participates");
        // `![alt](image.png)` is an embed, exactly as `![[image.png]]` is.
        let embedded = text[..whole.start()].ends_with('!');
        let href = caps
            .get(2)
            .or_else(|| caps.get(3))
            .expect("one of the two href spellings matched")
            .as_str();
        if !is_vault_href(href) {
            continue;
        }
        // A markdown href is a URL, so `My%20Note.md` names `My Note.md`.
        let Some(href) = decode_uri(href) else {
            continue;
        };
        let (target, subpath) = match href.split_once('#') {
            Some((target, subpath)) => (target, Some(subpath.to_string())),
            None => (href.as_str(), None),
        };
        out.push(WikiLink {
            target: target.to_string(),
            subpath,
            display: caps
                .get(1)
                .map(|m| m.as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_string),
            embedded,
            start: whole.start() - usize::from(embedded),
            end: whole.end(),
        });
    }

    out.sort_by_key(|link| link.start);
    out
}

/// The target and the alias of what stands between `[[` and `]]`.
///
/// The first `|` divides them, and a backslash before it belongs to neither:
/// `[[Note\|Alias]]` is how a link is written inside a table. A `|` at the very start
/// divides nothing. Measured on 1.16.2, in the body and in the frontmatter.
fn split_wikilink(inner: &str) -> (String, Option<String>) {
    let (target, display) = match inner.split_once('|') {
        Some((target, display)) if !target.is_empty() => (target, Some(display.to_string())),
        _ => (inner, None),
    };
    let target = target.trim();
    let target = target.strip_suffix('\\').unwrap_or(target);
    (link_target_text(target), display)
}

/// A non-breaking space is a space in a link, as Obsidian has it in a file name.
fn link_target_text(text: &str) -> String {
    text.replace('\u{a0}', " ").trim().to_string()
}

/// JavaScript's `decodeURI`: `%20` and its kin decoded, but not an escape that stands
/// for a character with a meaning in a URL, so `A%23B.md` is no link into `A`.
///
/// `None` when an escape is not one or does not come to UTF-8.
fn decode_uri(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let digit = |at: usize| bytes.get(at).and_then(|&b| char::from(b).to_digit(16));
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            out.push(bytes[at]);
            at += 1;
            continue;
        }
        // Two hex digits are at most 255.
        let byte = (digit(at + 1)? * 16 + digit(at + 2)?) as u8;
        if b";/?:@&=+$,#".contains(&byte) {
            out.extend_from_slice(&bytes[at..at + 3]);
        } else {
            out.push(byte);
        }
        at += 3;
    }
    String::from_utf8(out).ok()
}

/// Inline `#tags`, deduplicated in document order.
///
/// Code is excluded, which is where a naive regex picks up hex colours like
/// `#FFF` inside `style="color: #FFF"`, and so are HTML comments. Every rule here
/// was measured on Obsidian 1.16.2; see `docs/divergences.md`.
pub fn extract_inline_tags(text: &str) -> Vec<String> {
    let mut stripped = blank_code(text);
    if stripped.contains("<!--") {
        stripped = html_comment_re()
            .replace_all(&stripped, |caps: &regex::Captures<'_>| {
                blank_out(caps[0].as_bytes())
            })
            .into_owned();
    }
    // A wikilink's `#` opens a subpath or belongs to its alias, never a tag.
    let stripped = wikilink_span_re().replace_all(&stripped, |caps: &regex::Captures<'_>| {
        blank_out(caps[0].as_bytes())
    });
    let mut out: Vec<String> = Vec::new();
    for caps in tag_re().captures_iter(&stripped) {
        let whole = caps.get(0).expect("group 0 of a match always participates");
        let mut tag = caps.get(1).expect("group 1 is the tag").as_str();
        let before = &stripped[..whole.start()];
        if !opens_a_tag(before) {
            continue;
        }
        // `_#x_` is the tag `x` in italics.
        if before.ends_with('_') {
            tag = tag.trim_end_matches('_');
        }
        // A tag needs one character that is not a digit, or `#2024` and an issue
        // number would both be tags.
        if tag.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        if !out.iter().any(|seen| seen == tag) {
            out.push(tag.to_string());
        }
    }
    out
}

/// Whether a `#` after `before` can open a tag.
///
/// It can at the start of a line, after whitespace, and just inside inline
/// markup. It cannot after a letter or other punctuation: `(#x)` and `,#x` are
/// not tags in Obsidian, surprising as the first one is.
fn opens_a_tag(before: &str) -> bool {
    let line = &before[before.rfind('\n').map_or(0, |at| at + 1)..];
    match line.chars().next_back() {
        None => true,
        // A wikilink that was never closed.
        Some('[') if line.ends_with("[[") => false,
        Some(c) if c.is_whitespace() => true,
        Some('*' | '_' | '~' | '=' | '[' | ']') => true,
        // A blockquote marker, or the end of an HTML tag.
        Some('>') => {
            line.chars().all(|c| matches!(c, ' ' | '\t' | '>'))
                || line[..line.len() - 1]
                    .rfind(['<', '>'])
                    .is_some_and(|at| line[at..].starts_with('<'))
        }
        // A cell boundary, when the line is a table row.
        Some('|') => line.trim_start().starts_with('|'),
        Some(_) => false,
    }
}

/// Checkboxes in the body. Powers the documented `file.tasks` extension.
pub fn extract_tasks(text: &str) -> Vec<TaskItem> {
    // Frontmatter is not the body, so a `- [ ]` in a property is not a task.
    let body = strip_frontmatter(text);
    // Nor is a checkbox quoted in a code block.
    let body = &blank_code_blocks(body);
    let mut out: Vec<TaskItem> = Vec::new();
    for (line, span) in Lines::from(body.as_bytes(), 0).enumerate() {
        let Some(caps) = task_re().captures(&body[span.start..span.content_end]) else {
            continue;
        };
        let mark = caps.get(1).expect("group 1 is the checkbox mark").as_str();
        out.push(TaskItem {
            checked: mark.eq_ignore_ascii_case("x"),
            text: caps.get(2).map_or("", |m| m.as_str()).trim().to_string(),
            line,
        });
    }
    out
}

fn strip_frontmatter(text: &str) -> &str {
    frontmatter_block(text).map_or(text, |block| &text[block.raw.len()..])
}

/// The note with its frontmatter and its code blanked, for scans that must not
/// see either.
///
/// Bytes are blanked one for one and newlines kept, so an offset into the result
/// still indexes the note it came from.
fn blank_code(text: &str) -> String {
    let front = frontmatter_block(text).map_or(0, |block| block.raw.len());
    let mut out = blank_out(&text.as_bytes()[..front]);
    out.push_str(&blank_inline_code(&blank_code_blocks(&text[front..])));
    out
}

/// Blank every fenced and indented code block.
fn blank_code_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for block in code_blocks(text) {
        out.push_str(&text[cursor..block.span.start]);
        out.push_str(&blank_out(
            &text.as_bytes()[block.span.start..block.span.end],
        ));
        cursor = block.span.end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// The note with its frontmatter and code blocks blanked, offsets kept.
fn outside_code(text: &str) -> String {
    let front = frontmatter_block(text).map_or(0, |block| block.raw.len());
    let mut out = blank_out(&text.as_bytes()[..front]);
    out.push_str(&blank_code_blocks(&text[front..]));
    out
}

/// Blank inline code spans.
///
/// A span is closed by a backtick run of the SAME length as the one that opened
/// it, and may cross a line but not a blank one. A run with no partner is
/// literal text.
fn blank_inline_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    let mut runs: Vec<Span> = Vec::new();
    // Paragraph by paragraph, so an unpaired run costs a scan of its own
    // paragraph and not of the rest of the note.
    let mut flush = |runs: &mut Vec<Span>| {
        let mut at = 0;
        while at < runs.len() {
            let open = &runs[at];
            let width = open.end - open.start;
            let close = runs[at + 1..]
                .iter()
                .position(|run| run.end - run.start == width);
            let Some(offset) = close else {
                at += 1;
                continue;
            };
            let close = &runs[at + 1 + offset];
            out.push_str(&text[cursor..open.start]);
            out.push_str(&blank_out(&text.as_bytes()[open.start..close.end]));
            cursor = close.end;
            at += offset + 2;
        }
        runs.clear();
    };
    let bytes = text.as_bytes();
    for line in Lines::from(bytes, 0) {
        let content = &bytes[line.start..line.content_end];
        if content.iter().all(u8::is_ascii_whitespace) {
            flush(&mut runs);
            continue;
        }
        let mut at = line.start;
        while at < line.content_end {
            if bytes[at] != b'`' {
                at += 1;
                continue;
            }
            let start = at;
            while at < line.content_end && bytes[at] == b'`' {
                at += 1;
            }
            runs.push(Span { start, end: at });
        }
    }
    flush(&mut runs);
    out.push_str(&text[cursor..]);
    out
}

/// Every byte replaced by a space, newlines kept.
fn blank_out(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    out.extend(bytes.iter().map(|&b| if b == b'\n' { '\n' } else { ' ' }));
    out
}

/// The span of one line: where it starts, where its content ends, and where the
/// next line begins.
///
/// `content_end` excludes a single trailing `\r`, which is what the TypeScript's
/// `split(/\r?\n/)` did and which makes the field mean what its name says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Line {
    start: usize,
    content_end: usize,
    /// The start of the next line, or `None` when this line ends the note.
    next: Option<usize>,
}

/// Line spans of a note, in order.
struct Lines<'a> {
    bytes: &'a [u8],
    next: Option<usize>,
}

impl<'a> Lines<'a> {
    /// Every line from `start` on.
    fn from(bytes: &'a [u8], start: usize) -> Self {
        Lines {
            bytes,
            next: Some(start),
        }
    }
}

impl Iterator for Lines<'_> {
    type Item = Line;

    fn next(&mut self) -> Option<Line> {
        let start = self.next?;
        if start >= self.bytes.len() {
            return None;
        }
        let end = match self.bytes[start..].iter().position(|&b| b == b'\n') {
            Some(offset) => start + offset,
            None => self.bytes.len(),
        };
        let content_end = if end > start && self.bytes[end - 1] == b'\r' {
            end - 1
        } else {
            end
        };
        self.next = (end < self.bytes.len()).then_some(end + 1);
        Some(Line {
            start,
            content_end,
            next: self.next,
        })
    }
}

macro_rules! pattern {
    ($name:ident, $re:literal) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            RE.get_or_init(|| Regex::new($re).expect(concat!("the ", $re, " pattern compiles")))
        }
    };
}

pattern!(wikilink_span_re, r"\[\[[^\[\]\n]*\]\]");
pattern!(
    frontmatter_re,
    r"^(?:\u{FEFF})?---[ \t]*\r?\n([\s\S]*?)\r?\n---[ \t]*(?:\r?\n|$)"
);
pattern!(
    fence_attr_re,
    r#"([A-Za-z_][A-Za-z0-9_-]*)\s*=\s*"((?:[^"\\]|\\.)*)""#
);
pattern!(wiki_link_re, r"(!)?\[\[([^\]\n]+?)\]\]");
pattern!(
    md_link_re,
    r#"\[([^\]\n]*)\]\([ \t]*(?:<([^>\n]+)>|([^)\s<][^)\s]*))(?:\s+"[^"]*")?[ \t]*\)"#
);
// Obsidian's own pattern for a frontmatter string. It allows a space in the href,
// and what follows the space is then taken for a title.
pattern!(
    frontmatter_md_link_re,
    r#"^\[(.*?)\]\(\s*(<[^>]*?>|[^ "]+?)(?:\s+(?:[^ ]+|"[^"]+"|'[^']+'|\([^']+\)))?\s*\)$"#
);
// Everything but whitespace and punctuation, with `-`, `_` and `/` let through:
// `#Überblick`, `#日本` and an emoji are all tags.
pattern!(
    tag_re,
    r##"#([^\s\u{2000}-\u{206F}\u{2E00}-\u{2E7F}!-,.:-@\[-^`{-~]+)"##
);
pattern!(html_comment_re, r"(?s)<!--.*?-->");
pattern!(task_re, r"^[ \t]*[-*+][ \t]+\[([ xX/-])\][ \t]*(.*)$");

// `base_embed_re` is anchored per line, so it needs the multi-line flag; every
// other pattern is applied to a single line or to the whole note.
fn base_embed_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // The trailing `\r?` matches nothing on any note this crate READ, and
        // is kept for the text the agent SENT. See `docs/divergences.md` D8.
        Regex::new(r"(?m)^([ \t]*)!\[\[([^\]|#]+?\.base)(#[^\]|]*)?(\|[^\]]*)?\]\][ \t]*\r?$")
            .expect("the base embed pattern compiles")
    })
}
