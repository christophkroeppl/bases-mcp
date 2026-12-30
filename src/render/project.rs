//! The Projection, and the reconciler that takes an edited one apart.
//!
//! A Projection is the agent-facing rendering of a note: each Base region
//! replaced by a ```base-rendered fence carrying its provenance. The fence
//! language is deliberately NOT `base` -- Obsidian treats a ```base fence as
//! live base YAML, so rendered markdown inside one would fail to parse. Any
//! other language renders as an inert code block, which is exactly what a fence
//! the agent is about to hand back has to be.
//!
//! A Projection is NEVER written to disk. Writing it would leave a dead copy of
//! the rendered rows in the note and destroy the live region. Patches are
//! applied by RECONCILING the agent's text against the original segments, never
//! by writing the projection, and that is what [`reconcile_note`] does.
//!
//! It works off [`crate::note`]'s segmentation rather than re-parsing anything:
//! a Base region is already a byte span there, and re-finding it with a second
//! parser is how a note gets written back with one of its regions silently
//! dropped.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use serde::Serialize;

use crate::note::{
    ParsedNote, Segment, escape_attr, fence_attrs, fence_infos, is_base_region,
    parse_note_with_embeds, serialise,
};

/// The fence language for a rendered base. Deliberately not `base`.
///
/// The spelling is duplicated from [`crate::note::RENDER_FENCE_LANG`] rather than
/// imported, because the note parser has to recognise this fence before the
/// renderer can emit it. `tests/render.rs` pins the two together, so a rename
/// cannot leave them disagreeing.
pub const RENDER_FENCE: &str = "base-rendered";

/// Where a rendered region came from, and how much of it there was.
///
/// Every field is optional because the shapes are genuinely different: a live
/// inline fence has a view but no Base path, a file embed has a path and
/// possibly a view, and only a host-bound render has a context.
///
/// Serialized for `get_note`'s `regions`, which is the provenance an agent needs
/// to reason about a fence it is about to hand back. Absent fields are skipped
/// rather than emitted as null, because a fence info string never carried them
/// and an agent comparing the two must not see a difference that is not there.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FenceProvenance {
    /// The `.base` file the region came from, when it was a file embed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The view name rendered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// The host note bound to `this`, when one was supplied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// Rows the view resolved to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<usize>,
    /// Why the region could not be rendered, when it could not.
    ///
    /// For `get_note`'s `regions` only. The fence says so in its body, and an
    /// info string is no place for a sentence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FenceProvenance {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        self.path = Some(path.into());
        self
    }

    pub fn with_view(mut self, view: impl Into<String>) -> Self {
        self.view = Some(view.into());
        self
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    pub fn with_rows(mut self, rows: usize) -> Self {
        self.rows = Some(rows);
        self
    }

    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }
}

/// The rendered body that stands in for one Base region.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedRegion {
    /// The fence block, ready to splice into a Projection. Carries no trailing
    /// newline; [`project`] adds it.
    pub text: String,
    pub provenance: FenceProvenance,
}

/// Build the fence info string, e.g. `base-rendered path="T.base" view="All"`.
///
/// A bare language, then the attributes in a fixed order, so the same render
/// always produces the same bytes.
pub fn fence_info(provenance: &FenceProvenance) -> String {
    let mut parts = vec![RENDER_FENCE.to_string()];
    for (key, value) in [
        ("path", &provenance.path),
        ("view", &provenance.view),
        ("context", &provenance.context),
    ] {
        if let Some(value) = value {
            parts.push(format!("{key}=\"{}\"", escape_attr(value)));
        }
    }
    if let Some(rows) = provenance.rows {
        parts.push(format!("rows=\"{rows}\""));
    }
    parts.join(" ")
}

/// Parse a fence info string back into provenance, or `None` for any other.
///
/// A `rows` attribute that is not a number is dropped rather than recorded as
/// zero: a count nobody can read is worse than no count.
pub fn parse_fence_info(info: &str) -> Option<FenceProvenance> {
    let trimmed = info.trim();
    // The whole first token: `base-renderedish` is somebody else's language.
    if trimmed.split_whitespace().next() != Some(RENDER_FENCE) {
        return None;
    }
    let mut out = FenceProvenance::new();
    for (key, value) in fence_attrs(trimmed) {
        match key.as_str() {
            "path" => out.path = Some(value),
            "view" => out.view = Some(value),
            "context" => out.context = Some(value),
            "rows" => out.rows = value.parse().ok(),
            // An unknown attribute is not provenance this port knows how to
            // round-trip, and guessing would put it in the wrong field.
            _ => {}
        }
    }
    Some(out)
}

/// Wrap a rendered body in a fence carrying its provenance.
///
/// The fence is one backtick longer than any run in the body. A cell can hold
/// `` ``` `` -- a property is arbitrary text, and a newline in one splits the row
/// -- and a fence of the same length would end there, leaving the remaining rows
/// as prose that `write_note` would write to disk.
pub fn wrap_in_fence(body: &str, provenance: &FenceProvenance) -> RenderedRegion {
    let ticks = "`".repeat(3.max(longest_run(body) + 1));
    let text = [
        format!("{ticks}{}", fence_info(provenance)),
        body.trim_end_matches('\n').to_string(),
        ticks,
    ]
    .join("\n");
    RenderedRegion {
        text,
        provenance: provenance.clone(),
    }
}

/// The most backticks on a Projection's fence, unless the rows need more. One line of
/// the note sets the length of every fence, so without a bound a small note could ask
/// for a very large Projection.
const LONGEST_PROJECTED_FENCE: usize = 64;

/// How long [`project`] makes its fences at least: longer than any the note has itself,
/// so none of those can end one.
fn projected_ticks(note: &ParsedNote) -> usize {
    let longest = note
        .segments
        .iter()
        .filter(|segment| !is_base_region(segment))
        .flat_map(|segment| segment.raw().lines())
        .map(|line| leading_ticks(Margin::IndentOrQuote.strip(line)))
        .max()
        .unwrap_or_default();
    (longest + 1).min(LONGEST_PROJECTED_FENCE)
}

fn leading_ticks(line: &str) -> usize {
    line.bytes().take_while(|&byte| byte == b'`').count()
}

/// The last line inside each fence of a Projection, one the note does not hold.
///
/// Backticks alone cannot say where the rows end. When a closing line is lost, the
/// fence closes on the next line that would do, and takes the text in between along.
/// The marker also gives away rows that were moved to where no fence is looked for.
fn end_marker(note: &str) -> String {
    let mut marker = "<!-- end of rows -->".to_string();
    let mut number = 1;
    while note.contains(&marker) {
        number += 1;
        marker = format!("<!-- end of rows {number} -->");
    }
    marker
}

fn longest_run(text: &str) -> usize {
    text.split(|c| c != '`')
        .map(str::len)
        .max()
        .unwrap_or_default()
}

/// The same fence with at least `ticks` backticks and `marker` as its last line, or
/// `text` when it is not one. Rows that hold the marker themselves have it escaped.
fn seal_fence(text: &str, ticks: usize, marker: &str) -> String {
    let run = leading_ticks(text);
    match text[run..].strip_suffix(&text[..run]) {
        Some(inside) if run >= 3 => {
            let fence = "`".repeat(run.max(ticks));
            let inside = inside.replace(marker, &marker.replacen('<', "&lt;", 1));
            format!("{fence}{inside}{marker}\n{fence}")
        }
        _ => text.to_string(),
    }
}

/// Identifies one Base region within a note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRegionRef {
    /// Index of the region among the note's Base regions.
    pub index: usize,
    /// The `.base` file, for an embed or a rendered fence. `None` for a live
    /// inline fence, which carries YAML instead of a path.
    pub base_path: Option<String>,
    /// The `#View` selector the region pinned, if any.
    pub view_name: Option<String>,
    /// Inline base YAML, for a ```base fence.
    pub yaml: Option<String>,
    /// True for a ```base-rendered fence: a region handed back by a Projection.
    pub rendered: bool,
    /// Byte span in the original note.
    pub start: usize,
    /// Byte span end in the original note.
    pub end: usize,
}

/// Identify one Base region.
///
/// A rendered fence carries the Base it came from on its info string, which is
/// what lets it be paired with the region it replaced. A live ```base fence
/// carries its YAML instead and is matched on that.
fn segment_ref(segment: &Segment) -> BaseRegionRef {
    BaseRegionRef {
        index: 0,
        base_path: segment.base_path().map(str::to_string),
        view_name: segment.view_name().map(str::to_string),
        yaml: segment.yaml().map(str::to_string),
        rendered: segment.is_rendered(),
        start: segment.start(),
        end: segment.end(),
    }
}

/// Every Base region in a note, in document order and 0-indexed.
pub fn base_regions(note: &ParsedNote) -> Vec<BaseRegionRef> {
    note.segments
        .iter()
        .filter(|segment| is_base_region(segment))
        .enumerate()
        .map(|(index, segment)| {
            let mut region = segment_ref(segment);
            region.index = index;
            region
        })
        .collect()
}

/// Build the Projection of a note by substituting each Base region.
///
/// `render` receives a region's identity and returns the markdown that stands in
/// for it -- [`wrap_in_fence`]'s output, for the Projection proper. It is a
/// closure rather than an argument list because resolving a region reads the
/// target `.base` file, which is the caller's business, not this module's.
pub fn project<F>(note: &ParsedNote, mut render: F) -> String
where
    F: FnMut(&BaseRegionRef) -> String,
{
    let mut regions = base_regions(note).into_iter();
    let ticks = projected_ticks(note);
    let marker = end_marker(&serialise(&note.segments));
    let mut out = String::new();
    for (at, segment) in note.segments.iter().enumerate() {
        if !is_base_region(segment) {
            out.push_str(segment.raw());
            continue;
        }
        let region = regions.next().expect("every Base region has a ref");
        out.push_str(&seal_fence(&render(&region), ticks, &marker));
        if !ends_its_own_line(&out, note.segments.get(at + 1)) {
            out.push('\n');
        }
    }
    out
}

/// Whether a rendered region leaves the cursor at a line boundary.
///
/// A Base region occupies whole lines, so its replacement has to end with a
/// newline or it runs into the prose after it. It does NOT get one added when
/// the boundary is already there, and it usually is: the prose following a
/// region begins with the newline that ended the region's own line, and a region
/// at the end of a note has no prose after it at all. Adding one anyway left a
/// stray newline in every Projection, and since `write_note` reconciles rather
/// than writes, that newline came back out as a spurious edit to the host note.
///
/// There is one boundary and no second form of it. Every note above the backend
/// is LF — [`crate::vault::normalise_line_endings`] runs on the way in — so
/// "already at a line boundary" is one question with one answer, and the
/// TypeScript tree's separate question about a `\r\n` in the wrong place no
/// longer has a second opinion to disagree with.
fn ends_its_own_line(out: &str, next: Option<&Segment>) -> bool {
    out.ends_with('\n')
        || match next {
            // Nothing follows the region, so there is no prose for it to run into.
            None => true,
            // A following segment that begins with the region's own terminator
            // means the boundary is already there.
            Some(following) => following.raw().starts_with('\n'),
        }
}

/// A Base region an agent tried to change, and what to do instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedRegion {
    /// The region's index among the edited note's Base regions.
    pub index: usize,
    /// The base the region belongs to, when it is an embed.
    pub base_path: Option<String>,
    pub reason: String,
    /// Actionable guidance, including what the agent should do instead.
    pub guidance: String,
}

/// The outcome of reconciling an edited note against the stored original.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileResult {
    /// The note text to write, with Base regions restored.
    pub text: String,
    /// Base regions the agent tried to change.
    pub refused: Vec<RefusedRegion>,
    /// True when the agent deleted a Base region outright.
    pub removed_region: bool,
    /// True when a Base region that is a fence was changed or added. It then ends
    /// wherever the edit made it end, so [`refuse_reconciled`] does not let the text be
    /// written.
    pub changed_fence: bool,
    /// Lines of the note that are gone from the text and were in a rendered fence. See
    /// [`report_lost_text`].
    pub among_rows: Vec<AmongRows>,
}

/// Lines in one rendered fence that may have been text of the note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmongRows {
    /// The region's index among the stored note's Base regions.
    index: usize,
    base_path: Option<String>,
    /// How often the fence held each of them.
    lines: BTreeMap<String, usize>,
}

/// Reconcile an agent's edited note against the stored original.
///
/// Rules, in order:
///  1. A Base region present in both and unchanged is kept as-is.
///  2. A Base region present in both but modified is RESTORED to the original.
///     For an embed or a live fence the attempt is also reported -- adding rows
///     to a rendered base is not a supported edit: rows come from notes, not from
///     the base. The fences of a Projection never get here: [`restore_rendered`] put
///     them back silently, which D6 is about.
///  3. A Base region the agent DELETED is restored, and reported.
///  4. A Base region the agent ADDED is dropped, and reported.
///  5. All non-base changes are applied.
///
/// The result therefore applies the agent's real edits while guaranteeing the
/// Base regions survive byte for byte.
pub fn reconcile_note(note_path: &str, original: &str, edited: &str) -> ReconcileResult {
    let before = parse_note_with_embeds(note_path, original);
    let original_regions = base_regions(&before);
    let (edited, restored) = restore_rendered(original, &original_regions, edited);
    let edited = &edited;
    let after = parse_note_with_embeds(note_path, edited);
    let edited_regions = base_regions(&after);

    let pairs = pair_regions(original, &original_regions, edited, &edited_regions);

    // Rebuild: walk the edited segments, restore the paired regions, and drop
    // anything the agent added.
    //
    // A region the agent deleted is re-inserted according to its position among
    // the OTHER regions, using the original index as the ordering key. Byte
    // offsets are not usable here: an offset into the original text refers to a
    // document that the agent's edits have already changed, so anchoring on one
    // put the embed wherever the edit happened to shift things to -- in the
    // middle of a sentence the agent had just written.
    let mut refused: Vec<RefusedRegion> = Vec::new();
    let mut out = String::new();
    let mut regions = edited_regions.iter();
    // Missing regions still to emit, ascending by original index.
    let paired: BTreeSet<usize> = pairs.values().copied().collect();
    let mut pending: VecDeque<&BaseRegionRef> = original_regions
        .iter()
        .filter(|region| !paired.contains(&region.index))
        .collect();

    // `push_line` is the only place this reconciliation GENERATES bytes rather
    // than copying them, so it is the only place a line ending can be invented —
    // and it invents `\n`, because every note above the backend is LF.
    // `normalise_line_endings` runs on the way in, so there is no second ending to
    // match and no way to get this wrong by reading the wrong byte of the note.

    let mut removed_any = false;
    let mut changed_fence = false;

    for segment in &after.segments {
        if !is_base_region(segment) {
            out.push_str(segment.raw());
            continue;
        }
        let region = regions.next().expect("every Base region has a ref");
        let Some(&paired) = pairs.get(&region.index) else {
            changed_fence |= segment.base_embed().is_none();
            refused.push(RefusedRegion {
                index: region.index,
                base_path: embed_base_path(segment),
                reason: "A new base region was inserted.".to_string(),
                guidance: "Adding a base region to a note is not supported by default. Edit the \
.base file itself, then re-read this note."
                    .to_string(),
            });
            continue;
        };
        // Anything the agent deleted that belongs BEFORE this region goes back
        // first, so the original ordering survives. "Before" is a question about
        // the ORIGINAL note, so it is the paired region's index that answers it:
        // this region's own index has already moved up past whatever was deleted.
        while let Some(earlier) = pending.pop_front_if(|earlier| earlier.index < paired) {
            push_line(&mut out, &original[earlier.start..earlier.end]);
            refused.push(removal_refusal(earlier));
            removed_any = true;
        }
        let original_region = &original_regions[paired];
        let original_raw = &original[original_region.start..original_region.end];
        if original_raw != segment.raw() {
            changed_fence |= segment.base_embed().is_none();
            refused.push(RefusedRegion {
                index: region.index,
                base_path: embed_base_path(segment),
                reason: "The rendered base region was modified.".to_string(),
                guidance: "Rows in a base come from notes, not from the base file. To add a row, \
create a note whose properties satisfy the base's filter, then re-read the host note. Use \
add_note_to_base to be guided through creating a matching note."
                    .to_string(),
            });
        }
        out.push_str(original_raw);
    }

    // Whatever is still pending belongs after every surviving region.
    while let Some(later) = pending.pop_front() {
        push_line(&mut out, &original[later.start..later.end]);
        refused.push(removal_refusal(later));
        removed_any = true;
    }

    ReconcileResult {
        removed_region: removed_any,
        changed_fence,
        among_rows: among_rows(&restored, original, &out),
        text: out,
        refused,
    }
}

/// The edited note with every rendered fence back as the region it stands for.
///
/// Before anything is parsed, because a fence that replaced one line can change what
/// the lines after it mean: it ends a list, and a fence left open further up would
/// close on it. An unedited Projection comes out as the note it was made from. Each
/// region put back comes with the fence it replaced.
fn restore_rendered<'a>(
    original: &str,
    originals: &'a [BaseRegionRef],
    edited: &'a str,
) -> (String, Vec<(&'a BaseRegionRef, &'a str)>) {
    let quoted = longest_quoted_fence(original, originals);
    let fences: Vec<BaseRegionRef> = rendered_fences(edited, Margin::None)
        .into_iter()
        .filter(|fence| fence.closed && fence.ticks > quoted)
        .enumerate()
        .map(|(index, fence)| BaseRegionRef {
            index,
            ..fence.region
        })
        .collect();
    let pairs = pair_regions(original, originals, edited, &fences);

    let mut out = String::with_capacity(edited.len());
    let mut restored = Vec::new();
    let mut cursor = 0;
    for fence in &fences {
        if let Some(&paired) = pairs.get(&fence.index) {
            let region = &originals[paired];
            out.push_str(&edited[cursor..fence.start]);
            out.push_str(&original[region.start..region.end]);
            cursor = fence.end;
            restored.push((region, &edited[fence.start..fence.end]));
        }
    }
    out.push_str(&edited[cursor..]);
    (out, restored)
}

/// The most backticks on a rendered fence the note quotes in its own code, or 0.
///
/// [`project`] leaves those alone and makes its own fences longer, so the length says
/// whose a fence is, whatever was edited in or around it.
fn longest_quoted_fence(original: &str, originals: &[BaseRegionRef]) -> usize {
    rendered_fences(original, Margin::None)
        .into_iter()
        .filter(|fence| {
            !originals
                .iter()
                .any(|region| (region.start..region.end).contains(&fence.region.start))
        })
        .map(|fence| fence.ticks)
        .max()
        .unwrap_or_default()
}

struct RenderedFence {
    region: BaseRegionRef,
    ticks: usize,
    /// False for one that runs into another fence or the end of the note.
    closed: bool,
}

/// What may stand before a fence on its line.
#[derive(Clone, Copy, PartialEq)]
enum Margin {
    None,
    IndentOrQuote,
}

impl Margin {
    fn strip(self, line: &str) -> &str {
        match self {
            Margin::None => line,
            Margin::IndentOrQuote => line.trim_start_matches([' ', '\t', '>']),
        }
    }
}

/// Every rendered fence, whatever is around it.
///
/// [`wrap_in_fence`] makes the fence longer than any run in its body, so a line that
/// starts with as many backticks and does not close it is not part of the body.
fn rendered_fences(text: &str, margin: Margin) -> Vec<RenderedFence> {
    struct Open {
        start: usize,
        run: usize,
        provenance: FenceProvenance,
    }
    let mut fences: Vec<RenderedFence> = Vec::new();
    let mut open: Option<Open> = None;
    let mut end = |open: Open, end: usize, closed: bool| {
        let index = fences.len();
        fences.push(RenderedFence {
            region: BaseRegionRef {
                index,
                base_path: open.provenance.path,
                view_name: open.provenance.view,
                yaml: None,
                rendered: true,
                start: open.start,
                end,
            },
            ticks: open.run,
            closed,
        });
    };
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let fenced = margin.strip(content);
        let ticks = leading_ticks(fenced);
        let rest = &fenced[ticks..];
        if let Some(fence) = open.take_if(|fence| ticks >= fence.run) {
            let closed = rest.trim().is_empty();
            end(
                fence,
                if closed { start + content.len() } else { start },
                closed,
            );
            if closed {
                start += line.len();
                continue;
            }
        }
        if open.is_none() && ticks >= 3 {
            open = parse_fence_info(rest).map(|provenance| Open {
                start,
                run: ticks,
                provenance,
            });
        }
        start += line.len();
    }
    if let Some(fence) = open {
        end(fence, text.len(), false);
    }
    fences
}

/// Why a reconciled note must not be written, or `None` when it may be.
///
/// Reconciling replaces a rendered fence whole, which is only safe while the fence
/// ends where its rows do and every fence was recognised.
pub fn refuse_reconciled(
    original: &str,
    edited: &str,
    result: &ReconcileResult,
) -> Option<&'static str> {
    if breaks_a_fence(original, edited) {
        return Some(
            "The first line or the last two lines of a `base-rendered` fence are missing or were \
             changed, so where its rows end is unclear and other text could be lost with them. \
             Read the note with raw=true, edit that, and write it back.",
        );
    }
    if result.changed_fence {
        return Some(if ends_in_an_open_base(original) {
            "Its last inline `base` fence has no closing line, so text after it would become part \
             of the base. Close the fence in Obsidian first."
        } else {
            "A `base` or `base-rendered` fence was added, changed or has lost its closing line. A \
             note edit cannot do that, and text after the fence could be lost with it. Read the \
             note with raw=true and leave those fences as they are."
        });
    }
    if keeps_rendered_rows(original, &result.text) {
        return Some(
            "It still holds a `base-rendered` fence that stands for no region of the note, and its \
         rows would be a dead copy. Read the note with raw=true, edit that, and write it back.",
        );
    }
    (region_texts(&result.text) != region_texts(original)).then_some(
        "A base region of the note would end up inside a code block and stop working. Close the \
         code fence above it, or keep the list item or paragraph its indentation belongs to.",
    )
}

/// The text of every Base region, in any order: an edit may move one.
fn region_texts(note: &str) -> Vec<String> {
    let mut texts: Vec<String> = base_regions(&parse_note_with_embeds("", note))
        .iter()
        .map(|region| note[region.start..region.end].to_string())
        .collect();
    texts.sort();
    texts
}

/// Whether the note ends in an inline Base that nothing closes, as Obsidian accepts.
fn ends_in_an_open_base(note: &str) -> bool {
    let regions = base_regions(&parse_note_with_embeds("", note));
    regions.last().is_some_and(|region| {
        let fence = &note[region.start..region.end];
        let last = fence.trim_end().lines().next_back().unwrap_or_default();
        let closed =
            leading_ticks(last) >= leading_ticks(fence) && last.trim_matches('`').is_empty();
        region.yaml.is_some() && !closed
    })
}

/// Whether a fence of the Projection is no longer the whole of one, from its opening
/// line to the end marker and the closing line under it.
fn breaks_a_fence(original: &str, edited: &str) -> bool {
    let marker = end_marker(original);
    let regions = base_regions(&parse_note_with_embeds("", original));
    let quoted = longest_quoted_fence(original, &regions);
    let mut whole = 0;
    for fence in rendered_fences(edited, Margin::None) {
        let text = &edited[fence.region.start..fence.region.end];
        if fence.closed && ends_with_marker(text, &marker) {
            whole += 1;
        } else if fence.ticks > quoted && !original.contains(text) {
            return true;
        }
    }
    edited.matches(&marker).count() != whole
}

fn ends_with_marker(fence: &str, marker: &str) -> bool {
    fence
        .rsplit_once('\n')
        .is_some_and(|(above, _)| above.lines().next_back() == Some(marker))
}

/// Whether rows of the Projection are left in the text, indented or quoted ones too.
///
/// A note may quote such a fence and have the quote edited, so only one more of them
/// than before counts when it has no end marker.
fn keeps_rendered_rows(original: &str, text: &str) -> bool {
    let fences = |text: &str| rendered_fences(text, Margin::IndentOrQuote).len();
    let blocks = |text: &str| {
        fence_infos(text)
            .iter()
            .filter(|info| parse_fence_info(info).is_some())
            .count()
    };
    text.contains(&end_marker(original))
        || fences(text) > fences(original)
        || blocks(text) > blocks(original)
}

/// The report for a Base region the agent deleted outright.
fn removal_refusal(region: &BaseRegionRef) -> RefusedRegion {
    RefusedRegion {
        index: region.index,
        base_path: region.base_path.clone(),
        reason: "The base region was removed.".to_string(),
        guidance: "Base regions are never removed by a note edit. Restore the embed, or delete \
the base region deliberately outside this tool."
            .to_string(),
    }
}

/// The lines of the restored fences that the note held and the written text lacks.
fn among_rows(
    restored: &[(&BaseRegionRef, &str)],
    original: &str,
    written: &str,
) -> Vec<AmongRows> {
    let written = line_counts(written);
    let gone: BTreeSet<&str> = line_counts(original)
        .into_iter()
        .filter(|(line, count)| {
            !line.trim().is_empty() && *count > written.get(line).copied().unwrap_or_default()
        })
        .map(|(line, _)| line)
        .collect();
    if gone.is_empty() {
        return Vec::new();
    }
    restored
        .iter()
        .map(|(region, fence)| AmongRows {
            index: region.index,
            base_path: region.base_path.clone(),
            lines: line_counts(fence)
                .into_iter()
                .filter(|(line, _)| gone.contains(line))
                .map(|(line, count)| (line.to_string(), count))
                .collect(),
        })
        .filter(|among| !among.lines.is_empty())
        .collect()
}

fn line_counts(text: &str) -> HashMap<&str, usize> {
    let mut counts = HashMap::new();
    for line in text.lines() {
        *counts.entry(line).or_default() += 1;
    }
    counts
}

/// Report the lines of the note that an edit moved in between the rows of a fence.
///
/// They cannot be told from edited rows and go with them. `projection` is that of the
/// stored note: a line its fence holds as often is a row, and the note's own line that
/// looks the same was changed on purpose.
pub fn report_lost_text(result: &mut ReconcileResult, original: &str, projection: &str) {
    let marker = end_marker(original);
    let rendered: Vec<HashMap<&str, usize>> = rendered_fences(projection, Margin::None)
        .into_iter()
        .map(|fence| &projection[fence.region.start..fence.region.end])
        .filter(|fence| ends_with_marker(fence, &marker))
        .map(line_counts)
        .collect();
    for among in std::mem::take(&mut result.among_rows) {
        let rows = rendered.get(among.index);
        let lost: Vec<&str> = among
            .lines
            .iter()
            .filter(|(line, count)| {
                let as_rows = rows.and_then(|rows| rows.get(line.as_str()));
                **count > as_rows.copied().unwrap_or_default()
            })
            .map(|(line, _)| line.as_str())
            .collect();
        if !lost.is_empty() {
            result.refused.push(RefusedRegion {
                index: among.index,
                base_path: among.base_path,
                reason: "Text of the note was among the rendered rows and was removed with them."
                    .to_string(),
                guidance: format!(
                    "These lines are no longer in the note. If they should be, write it again \
with them outside the fence:\n{}",
                    lost.join("\n")
                ),
            });
        }
    }
}

/// Append `line` to `out` as a whole line, joined with `\n` on both sides.
///
/// A Base region is always a complete line in a note, so it has to start on one
/// and end on one. Assuming the surrounding text already cooperates is what let a
/// restore splice an embed into the middle of a sentence the agent had just
/// written: the insertion point was a byte offset from the *original* text, and
/// the agent's edits had shifted everything after it.
///
/// These two joins are the only bytes this function invents. `line` itself is
/// copied out of the original, but an inline ```base fence spans no terminator at
/// all and an embed at end of file spans none either, so the byte after a restored
/// region is always one this function chose. It chooses `\n` because
/// [`crate::vault::normalise_line_endings`] guarantees it: every note reaching
/// this module has been through the backend, so there is exactly one ending to
/// write and no judgement call left to make here.
fn push_line(out: &mut String, line: &str) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(line);
    out.push('\n');
}

/// Which original region each edited one replaces, by index.
///
/// The rules run from the strongest evidence to the weakest, and each one looks
/// at the same position before it looks anywhere else. Every edited region gets
/// a chance at a rule before any of them falls to the next, so a region with
/// weak evidence can never take the original a later one names exactly.
///
///  1. A live region whose text is untouched is the region with that text.
///  2. A rendered fence names its Base and its view on its info string.
///  3. The view on a fence is not always the region's own -- a caller may have
///     asked `get_note` for another -- so the Base alone is next.
///  4. A rendered INLINE base has no Base to name. All it can say is that it came
///     from one of the note's inline regions.
///  5. An EDITED live region is identified by its position, or not at all.
///
/// An original is claimed once, so duplicating a fence cannot restore the same
/// region twice and lose another.
fn pair_regions(
    original: &str,
    originals: &[BaseRegionRef],
    edited: &str,
    edits: &[BaseRegionRef],
) -> BTreeMap<usize, usize> {
    let untouched = |edit: &BaseRegionRef, candidate: &BaseRegionRef| {
        edited[edit.start..edit.end] == original[candidate.start..candidate.end]
    };
    let same_base = |edit: &BaseRegionRef, candidate: &BaseRegionRef| {
        edit.rendered && edit.base_path.is_some() && edit.base_path == candidate.base_path
    };
    let same_view = |edit: &BaseRegionRef, candidate: &BaseRegionRef| {
        same_base(edit, candidate) && edit.view_name == candidate.view_name
    };
    let inline = |edit: &BaseRegionRef, candidate: &BaseRegionRef| {
        edit.rendered && edit.base_path.is_none() && candidate.base_path.is_none()
    };
    let edited_in_place = |edit: &BaseRegionRef, candidate: &BaseRegionRef| {
        edit.index == candidate.index && same_region(edit, candidate)
    };
    type Rule<'a> = &'a dyn Fn(&BaseRegionRef, &BaseRegionRef) -> bool;
    let rules: [Rule<'_>; 5] = [
        &untouched,
        &same_view,
        &same_base,
        &inline,
        &edited_in_place,
    ];

    let mut pairs: BTreeMap<usize, usize> = BTreeMap::new();
    let mut claimed: BTreeSet<usize> = BTreeSet::new();
    for rule in rules {
        for in_place in [true, false] {
            for edit in edits {
                if pairs.contains_key(&edit.index) {
                    continue;
                }
                // `index` is the position in `originals`, so in place there is
                // one candidate and nothing to search.
                let candidates = if in_place {
                    originals.get(edit.index..=edit.index).unwrap_or_default()
                } else {
                    originals
                };
                let hit = candidates
                    .iter()
                    .find(|candidate| !claimed.contains(&candidate.index) && rule(edit, candidate));
                if let Some(hit) = hit {
                    pairs.insert(edit.index, hit.index);
                    claimed.insert(hit.index);
                }
            }
        }
    }
    pairs
}

/// Do two regions name the same thing?
///
/// The Base has to match when both sides name one, and the pinned view has to
/// match either way -- `![[T.base#All]]` and `![[T.base#ByPriority]]` are two
/// different regions of the same file.
fn same_region(edited: &BaseRegionRef, original: &BaseRegionRef) -> bool {
    if edited.view_name != original.view_name {
        return false;
    }
    match (&edited.base_path, &original.base_path) {
        (Some(edited), Some(original)) => edited == original,
        (None, None) => true,
        _ => false,
    }
}

/// The `.base` file a region belongs to, when it is an embed.
///
/// An inline fence has no file behind it: a live one carries YAML instead, and a
/// rendered one is only ever an intermediate form on its way back to the region
/// it came from, so naming a Base for it would point at something the agent
/// never touched.
fn embed_base_path(segment: &Segment) -> Option<String> {
    segment.base_embed().map(|embed| embed.base_path.clone())
}
