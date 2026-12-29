//! Note segmentation.
//!
//! Two things are pinned here. The first is that a ` ```base-rendered ` fence
//! is a Base REGION and not prose: it has to be matchable back to the region it
//! replaced, on the Base path in its info string, because that fence is what an
//! agent gets back from a Projection and must never reach disk.
//!
//! The second is the invariant the whole write path rests on: a note's segments
//! concatenate back to the note itself, byte for byte, and every segment's span
//! indexes its own text. That is asserted over the real testing vault rather
//! than over examples, because an offset bug only shows up on notes with
//! umlauts, embeds at the end of the file, and a Base region on the last line.
//!
//! CRLF is not one of those shapes any more: every note this crate reads has been
//! through `normalise_line_endings`. It still gets tested here because `write_note`
//! also parses what the AGENT sent, and a parser that dropped bytes on input it can
//! be handed would corrupt a Host note the moment an editor rewrote a line ending.

use std::fs;
use std::path::{Path, PathBuf};

#[allow(unused_imports)]
use bases_mcp::note::is_base_embed;
use bases_mcp::note::{
    BaseFence, ParsedNote, RENDER_FENCE_LANG, Segment, SegmentKind, TaskItem, extract_inline_tags,
    extract_links, extract_tasks, fence_attrs, is_base_region, parse_note, parse_note_with_embeds,
    serialise,
};
use bases_mcp::value::BasesValue;

/// A host note with one embedded base, as `test/vault` has.
const HOST: &str = "---\nstatus: active\n---\n\n## Tickets\n\n![[Tickets.base]]\n";

/// What `get_note` returns for `HOST`: the embed rendered into a fence, with the
/// provenance that ties it back to the region it replaced.
const PROJECTION: &str = concat!(
    "---\n",
    "status: active\n",
    "---\n",
    "\n",
    "## Tickets\n",
    "\n",
    "```base-rendered path=\"Tickets.base\"\n",
    "| file name |\n",
    "| --- |\n",
    "| Fix login redirect |\n",
    "```\n",
    "\n",
);

/// The Base regions of a note, in document order.
fn base_regions(note: &ParsedNote) -> Vec<&Segment> {
    note.segments.iter().filter(|s| is_base_region(s)).collect()
}

fn kinds(note: &ParsedNote) -> Vec<SegmentKind> {
    note.segments.iter().map(Segment::kind).collect()
}

#[test]
fn a_rendered_fence_is_a_base_region_not_prose() {
    let note = parse_note_with_embeds("Host.md", PROJECTION);
    assert_eq!(
        kinds(&note),
        [
            SegmentKind::Frontmatter,
            SegmentKind::Prose,
            SegmentKind::BaseFence,
            SegmentKind::Prose
        ]
    );
    let rendered = serialise(
        &note
            .segments
            .iter()
            .filter(|s| s.kind() == SegmentKind::Prose)
            .cloned()
            .collect::<Vec<_>>(),
    );
    assert!(
        !rendered.contains("base-rendered"),
        "the fence leaked into prose: {rendered}"
    );
}

#[test]
fn the_fence_keeps_the_base_path_and_view_from_its_info_string() {
    let note = parse_note_with_embeds("Host.md", PROJECTION);
    let fence = base_regions(&note)
        .pop()
        .expect("the projection has one region")
        .clone();

    assert_eq!(fence.base_path(), Some("Tickets.base"));
    assert_eq!(fence.view_name(), None, "no view was pinned");
    assert!(fence.is_rendered());
    assert!(fence.end() > fence.start());
}

#[test]
fn a_rendered_fence_carries_no_yaml_so_it_is_never_mistaken_for_live() {
    let note = parse_note_with_embeds("Host.md", PROJECTION);
    let fence = note
        .segments
        .iter()
        .find_map(Segment::base_fence)
        .expect("a fence");

    assert_eq!(fence.yaml(), None);
    assert!(matches!(fence, BaseFence::Rendered { .. }));
}

#[test]
fn every_provenance_attribute_survives_the_round_trip_through_the_info_string() {
    let text = concat!(
        "```base-rendered path=\"Tickets.base\" view=\"All\" context=\"Host.md\" rows=\"3\"\n",
        "| x |\n",
        "```\n",
    );
    let note = parse_note_with_embeds("Host.md", text);
    let fence = note
        .segments
        .iter()
        .find_map(Segment::base_fence)
        .expect("a fence");

    assert_eq!(fence.base_path(), Some("Tickets.base"));
    assert_eq!(fence.view_name(), Some("All"));
    assert_eq!(
        serialise(&note.segments),
        text,
        "the region must survive verbatim"
    );
}

#[test]
fn the_language_is_the_first_token_of_the_info_string() {
    // `path="Tickets.base"` is an attribute, not part of the language. Taking the
    // whole info string would make this fence match neither `base` nor
    // `base-rendered`, and the region would degrade to prose.
    let live = parse_note("A.md", "```base extra=\"x\"\nviews: []\n```\n");
    let fence = live
        .segments
        .iter()
        .find_map(Segment::base_fence)
        .expect("a live fence");
    assert_eq!(fence.yaml(), Some("views: []\n"));
    assert!(!fence.is_rendered());
    assert_eq!(fence.base_path(), None);

    // A language that merely starts with `base` is not a base fence.
    let lookalike = parse_note("A.md", "```base-renderedish\nrow\n```\n");
    assert!(
        base_regions(&lookalike).is_empty(),
        "`base-renderedish` is not a region"
    );
    assert_eq!(
        serialise(&lookalike.segments),
        "```base-renderedish\nrow\n```\n"
    );

    assert_eq!(
        fence_attrs(&format!(
            "{} path=\"T.base\" view=\"All\"",
            RENDER_FENCE_LANG
        )),
        [
            ("path".to_string(), "T.base".to_string()),
            ("view".to_string(), "All".to_string())
        ]
        .into_iter()
        .collect()
    );
}

#[test]
fn an_ordinary_code_fence_is_still_prose() {
    let text = "---\n---\n\n```ts\nconst x = 1;\n```\n";
    let note = parse_note_with_embeds("Host.md", text);

    assert!(
        base_regions(&note).is_empty(),
        "a `ts` fence is not a Base region"
    );
    assert!(
        !note
            .segments
            .iter()
            .any(|s| s.kind() == SegmentKind::BaseFence)
    );
    assert_eq!(serialise(&note.segments), text);
}

#[test]
fn a_host_note_carries_one_embed_region() {
    let note = parse_note_with_embeds("Host.md", HOST);
    let regions = base_regions(&note);
    assert_eq!(regions.len(), 1);

    let embed = regions[0].base_embed().expect("an embed, not a fence");
    assert_eq!(embed.base_path, "Tickets.base");
    assert_eq!(embed.view_name, None);
    assert_eq!(regions[0].raw(), "![[Tickets.base]]");
    // The embed is its own region, so the prose around it is untouched.
    assert!(!serialise(&note.segments).contains("Tickets.base#"));

    // An embed is a link, so `file.embeds` finds it whichever way the note was
    // parsed.
    for parsed in [&note, &parse_note("Host.md", HOST)] {
        assert_eq!(parsed.embeds.len(), 1);
        assert_eq!(parsed.embeds[0].target, "Tickets.base");
        assert!(parsed.embeds[0].embedded);
    }
}

#[test]
fn an_embed_pins_a_view_and_a_display() {
    let note = parse_note_with_embeds("Host.md", "  ![[Tickets.base#All|the tickets]]\n");
    let embed = base_regions(&note)
        .pop()
        .expect("an embed")
        .base_embed()
        .expect("an embed")
        .clone();

    assert_eq!(embed.base_path, "Tickets.base");
    assert_eq!(embed.view_name.as_deref(), Some("All"));
    assert_eq!(embed.base_path.as_str(), "Tickets.base");
}

#[test]
fn an_embed_in_the_middle_of_a_sentence_is_prose() {
    let note = parse_note_with_embeds("Host.md", "see ![[Tickets.base]] here\n");
    assert_eq!(
        kinds(&note),
        [SegmentKind::Prose],
        "only a line of its own is a region"
    );
}

#[test]
fn frontmatter_becomes_properties_the_evaluator_can_read() {
    let note = parse_note(
        "A.md",
        "---\ntags: [a, b]\nproject:\n  owner: me\ndone: false\n---\n\nbody\n",
    );

    assert!(!note.malformed_frontmatter);
    // `tags` is a TAG LIST in Obsidian, not a list of plain strings, and each
    // tag carries its `#`. The class is load-bearing: `tags == "a"` is false
    // in Obsidian because a tag list is never loose-equal to a bare string.
    // Measured against Obsidian 1.14.4.
    assert_eq!(
        note.frontmatter.get("tags"),
        Some(&BasesValue::List(vec![
            BasesValue::Tag("#a".into()),
            BasesValue::Tag("#b".into())
        ]))
    );
    assert_eq!(note.frontmatter.get("done"), Some(&BasesValue::Bool(false)));
    assert_eq!(
        note.frontmatter.get("project"),
        Some(&BasesValue::Namespace(std::sync::Arc::new(
            [("owner".to_string(), BasesValue::String("me".into()))]
                .into_iter()
                .collect()
        )))
    );
    // The frontmatter segment shares one map with the note rather than copying it.
    let segment = note.segments.first().expect("a frontmatter segment");
    let shared = &segment.frontmatter().expect("frontmatter").data;
    assert!(std::sync::Arc::ptr_eq(shared, &note.frontmatter));
    assert_eq!(
        serialise(&note.segments),
        "---\ntags: [a, b]\nproject:\n  owner: me\ndone: false\n---\n\nbody\n"
    );
}

#[test]
fn malformed_frontmatter_degrades_to_no_properties_rather_than_failing_the_note() {
    let note = parse_note("A.md", "---\ntags: [unclosed\n---\n\n# Scratch\n");

    assert!(note.malformed_frontmatter);
    assert!(note.frontmatter.is_empty());
    assert_eq!(kinds(&note), [SegmentKind::Frontmatter, SegmentKind::Prose]);
    assert_eq!(
        serialise(&note.segments),
        "---\ntags: [unclosed\n---\n\n# Scratch\n"
    );
}

#[test]
fn frontmatter_must_be_the_first_thing_in_the_file() {
    // A `---` further down is a thematic break, not a property block.
    let note = parse_note("A.md", "intro\n\n---\na: 1\n---\n");
    assert_eq!(kinds(&note), [SegmentKind::Prose]);
    assert!(!note.malformed_frontmatter);
}

#[test]
fn an_unclosed_fence_runs_to_end_of_file_as_obsidian_does() {
    let note = parse_note("A.md", "---\na: 1\n---\n\n```base\nviews: []\n");
    let fence = note.segments.last().expect("a segment");
    assert_eq!(
        fence.end(),
        note.segments
            .iter()
            .map(Segment::end)
            .max()
            .expect("an end")
    );
    assert_eq!(fence.yaml(), Some("views: []\n"));
    assert_eq!(
        serialise(&note.segments),
        "---\na: 1\n---\n\n```base\nviews: []\n"
    );
}

#[test]
fn a_fence_that_is_not_at_a_line_start_is_prose() {
    let text = "text ```ts\nx\n```\n";
    let note = parse_note("A.md", text);

    assert!(
        base_regions(&note).is_empty(),
        "a fence only opens at a line start"
    );
    assert_eq!(serialise(&note.segments), text);
}

#[test]
fn a_closing_fence_is_at_least_as_long_as_its_opener() {
    let closing = |text: &str| parse_note("A.md", text).segments[0].end();
    // A quoted line does not close a fence that is not in a quote.
    assert_eq!(
        closing("```ts\n> ```\nafter\n"),
        "```ts\n> ```\nafter\n".len()
    );
    assert_eq!(
        closing("```ts\nx\n```   \nafter\n"),
        "```ts\nx\n```   ".len()
    );
    assert_eq!(closing("```ts\nx\n````\nafter\n"), "```ts\nx\n````".len());
    assert_eq!(
        closing("````ts\nx\n```\nafter\n"),
        "````ts\nx\n```\nafter\n".len()
    );
}

/// A line that LOOKS like a fence opening but cannot be one.
///
/// The TypeScript scanned for ` ``` ` at a line start, then handed the position
/// to a matcher that rejected it -- and re-found the same line forever, hanging
/// the process. Requiring the scan to advance is the fix, and it is why this
/// test exists at all.
#[test]
fn an_indented_fence_is_prose_rather_than_an_infinite_loop() {
    let text = "  ```base\n  views: []\n  ```\n";
    let note = parse_note("A.md", text);
    assert_eq!(serialise(&note.segments), text);
    assert!(base_regions(&note).is_empty());
}

#[test]
fn links_are_extracted_in_document_order_with_byte_offsets() {
    let text = "[[A]] [[B#sub|C]] ![[Tickets.base]] [D](Target.md) [E](https://x.y) [F](#anchor)\n";
    let links = extract_links(text);
    let targets: Vec<(&str, Option<&str>, Option<&str>, bool)> = links
        .iter()
        .map(|l| {
            (
                l.target.as_str(),
                l.subpath.as_deref(),
                l.display.as_deref(),
                l.embedded,
            )
        })
        .collect();

    assert_eq!(
        targets,
        [
            ("A", None, None, false),
            ("B", Some("sub"), Some("C"), false),
            ("Tickets.base", None, None, true),
            ("Target.md", None, Some("D"), false),
            ("", Some("anchor"), Some("F"), false),
        ]
    );
    // A span covers the link syntax, not just the target, and offsets are bytes.
    for link in &links {
        let source = &text[link.start..link.end];
        assert!(
            source.starts_with('[') || source.starts_with('!'),
            "a span starts at the link: {source}"
        );
        assert!(
            source.ends_with("]]") || source.ends_with(')'),
            "a span ends at the link: {source}"
        );
    }
}

#[test]
fn tasks_come_from_the_body_and_not_from_the_properties() {
    let note = parse_note(
        "A.md",
        "---\ntasks: [x]\n---\n\n- [ ] one\n* [x] two\n+ [-] three\n",
    );
    let tasks: Vec<TaskItem> = note.tasks.clone();

    assert_eq!(
        tasks,
        [
            TaskItem {
                checked: false,
                text: "one".into(),
                line: 1
            },
            TaskItem {
                checked: true,
                text: "two".into(),
                line: 2
            },
            TaskItem {
                checked: false,
                text: "three".into(),
                line: 3
            },
        ]
    );
    assert_eq!(extract_tasks("- [x] only\n").len(), 1);
}

#[test]
fn inline_tags_skip_code_and_look_like_tag_fragments() {
    assert_eq!(
        extract_inline_tags("a #real and `#FFF` and #tag/child and ##not and #2024\n"),
        ["real", "tag/child"]
    );
    // Repeated tags are reported once.
    assert_eq!(extract_inline_tags("#a #a #b\n"), ["a", "b"]);
}

#[test]
fn byte_offsets_survive_text_that_is_not_ascii() {
    let text = "---\ndescription: ä\n---\n\n![[Tickets.base]]\n";
    let note = parse_note_with_embeds("A.md", text);
    let embed = base_regions(&note).pop().expect("an embed");

    assert_eq!(embed.raw(), "![[Tickets.base]]");
    assert_eq!(&text[embed.start()..embed.end()], embed.raw());
    assert!(
        embed.start() > "ä".len(),
        "the span is a byte offset, not a character one"
    );
}

// ---------------------------------------------------------------------------
// The round-trip invariant, over the real testing vault
// ---------------------------------------------------------------------------

/// Every `.md` file in the testing vault, read-only.
fn vault_notes() -> Vec<(String, String)> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let mut entries: Vec<PathBuf> = fs::read_dir(dir)
            .expect("the testing vault is readable")
            .map(|entry| entry.expect("a directory entry").path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                walk(&entry, out);
            } else if entry.extension().is_some_and(|ext| ext == "md") {
                out.push(entry);
            }
        }
    }

    let mut files = Vec::new();
    walk(Path::new("test/vault"), &mut files);
    assert!(
        files.len() >= 7,
        "expected the testing vault's notes, found {}",
        files.len()
    );
    files
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("a note is valid UTF-8");
            (path.to_string_lossy().replace('\\', "/"), text)
        })
        .collect()
}

/// The invariant, asserted byte for byte over every note in the testing vault.
#[test]
fn segments_concatenate_back_to_the_note_exactly() {
    for (path, text) in vault_notes() {
        for note in [
            parse_note(&path, &text),
            parse_note_with_embeds(&path, &text),
        ] {
            // The whole note, byte for byte.
            assert_eq!(serialise(&note.segments), text, "{path} did not round-trip");

            // Every segment spans its own text, and the spans tile the note with
            // no gap and no overlap: start at 0, end at the length, each start
            // where the previous one ended.
            let mut cursor = 0;
            for segment in &note.segments {
                assert_eq!(
                    segment.start(),
                    cursor,
                    "{path}: a gap or overlap at {cursor}"
                );
                assert_eq!(
                    &text[segment.start()..segment.end()],
                    segment.raw(),
                    "{path}: span and text disagree"
                );
                cursor = segment.end();
            }
            assert_eq!(cursor, text.len(), "{path}: the last segment stops short");
        }
    }
}

/// The Base regions the testing vault is built around: three `.base` embeds and
/// one inline fence. If this drifts, the parity oracle stops being an oracle.
#[test]
fn the_testing_vault_has_the_base_regions_it_is_a_fixture_for() {
    let mut regions: Vec<(String, String)> = Vec::new();
    for (path, text) in vault_notes() {
        let note = parse_note_with_embeds(&path, &text);
        for region in base_regions(&note) {
            regions.push((path.clone(), region.raw().to_string()));
        }
    }

    let embeds = regions
        .iter()
        .filter(|(_, raw)| raw.contains(".base"))
        .count();
    let fences = regions
        .iter()
        .filter(|(_, raw)| raw.starts_with("```base\n"))
        .count();
    assert_eq!(
        (embeds, fences),
        (3, 1),
        "the vault's regions moved: {regions:?}"
    );
}

/// A note round-trips byte for byte, whichever line ending it was spelled with.
///
/// **LF is the only shape the server ever reads** — `normalise_line_endings` runs
/// on the way in — so the LF column is the one that describes production. The
/// other two are here because `write_note` also parses the text an AGENT sent,
/// which never passed through the backend, and a parser that lost bytes on input
/// it can be handed would corrupt a Host note the moment an editor rewrote a line
/// ending for it.
///
/// **CR is the column that earns them.** `Lines` finds `\n` and nothing else, so a
/// CR-only note is ONE line to this crate. Normalising every `\r` would have made
/// it one line per carriage return, inventing a line count the note never had;
/// leaving a lone `\r` alone is what keeps it round-tripping exactly. Rewriting
/// CR-only text is the obvious wrong version of this rule, and no assertion about
/// `\r\n` would catch it — which is why the third column exists.
///
/// Every shape is built by joining the same lines with the ending, so the three
/// columns differ in nothing but the bytes under test.
#[test]
fn a_note_round_trips_exactly_whatever_its_line_ending() {
    let shapes: [&[&str]; 7] = [
        &["# Host", "", "intro", "", "![[T.base]]", "", "tail", ""],
        &["# Host", "", "intro", "", "![[T.base]]"],
        &["# Host", "", "![[T.base#View]]", ""],
        &["# Host", "", "  ![[T.base]]  ", ""],
        &["# Host", "", "```base", "views: []", "```", ""],
        &["---", "status: active", "---", "", "![[T.base]]", ""],
        &[
            "# Host",
            "",
            "![[T.base]]",
            "",
            "```base",
            "views: []",
            "```",
        ],
    ];
    for ending in ["\n", "\r\n", "\r"] {
        for (index, lines) in shapes.iter().enumerate() {
            let text = lines.join(ending);
            let note = parse_note_with_embeds("Host.md", &text);
            assert_eq!(
                serialise(&note.segments),
                text,
                "{ending:?} shape {index}: lost bytes"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Tags and links, as measured on Obsidian 1.16.2
// ---------------------------------------------------------------------------

#[test]
fn a_tag_is_any_script_and_ends_at_punctuation() {
    assert_eq!(
        extract_inline_tags("#Überblick #日本 #emo🎉 #a.b #c-d #1a #tail/ #x&y #2024 #a’b\n"),
        ["Überblick", "日本", "emo🎉", "a", "c-d", "1a", "tail/", "x"]
    );
}

#[test]
fn what_precedes_a_hash_decides_whether_it_opens_a_tag() {
    assert_eq!(
        extract_inline_tags("(#no) ,#no :#no /#no -#no ü#no text#no a|#no $#no$ x >#no\n"),
        Vec::<String>::new()
    );
    assert_eq!(
        extract_inline_tags(
            "**#bold** _#under_ ~~#strike~~ ==#mark== [#bracket] <b>#html</b> (see #inside)\n\
             >#quoted\n|#cell|\n"
        ),
        [
            "bold", "under", "strike", "mark", "bracket", "html", "inside", "quoted", "cell"
        ]
    );
}

#[test]
fn nothing_in_code_is_a_tag_a_link_or_a_task() {
    let text = concat!(
        "```js\n#a\n#b [[A]]\n- [ ] task\n```\n",
        "~~~\n#c\n~~~\n",
        "> ```\n> #d\n> ```\n",
        "\n    #e [[B]]\n\n",
        "`#f [[C]]` ``#g ` [[D]]`` `h [[E]]\n#i` #kept [[Kept]]\n",
        "<!-- #j -->\n",
    );
    assert_eq!(extract_inline_tags(text), ["kept"]);
    let links: Vec<String> = extract_links(text).into_iter().map(|l| l.target).collect();
    assert_eq!(links, ["Kept"]);
    assert!(extract_tasks(text).is_empty());
}

#[test]
fn an_indented_line_in_a_list_is_not_code() {
    assert_eq!(
        extract_inline_tags("- item\n\n    #kept\n"),
        ["kept"],
        "a continuation paragraph of the item"
    );
    assert_eq!(extract_inline_tags("para\n    #kept\n"), ["kept"]);
}

#[test]
fn a_comment_in_the_frontmatter_is_not_a_tag() {
    assert_eq!(extract_inline_tags("---\na: 1 #no\n---\n#yes\n"), ["yes"]);
}

#[test]
fn an_unpaired_backtick_hides_nothing() {
    assert_eq!(
        extract_inline_tags("a ` b #kept\n\nc ` #too\n"),
        ["kept", "too"]
    );
}

#[test]
fn a_markdown_link_is_a_url_and_an_image_is_an_embed() {
    let text = "[a](My%20Note.md#Some%20Part) [b](<R S.md>) ![c](P.png) [d](50%.md)\n";
    let links: Vec<(String, Option<String>, bool)> = extract_links(text)
        .into_iter()
        .map(|l| {
            assert!(text[l.start..l.end].starts_with(if l.embedded { "![" } else { "[" }));
            (l.target, l.subpath, l.embedded)
        })
        .collect();
    assert_eq!(
        links,
        [
            (
                "My Note.md".to_string(),
                Some("Some Part".to_string()),
                false
            ),
            ("R S.md".to_string(), None, false),
            ("P.png".to_string(), None, true),
        ],
        "`50%.md` is not a URL, and Obsidian makes no link of it"
    );
}

#[test]
fn code_begins_and_ends_where_obsidian_says_it_does() {
    // Measured: which links `file.links` holds for each note.
    for (text, links) in [
        ("```\n[[in]]\n````\n[[out]]\n", "out"),
        ("````\n[[in]]\n```\n[[still]]\n````\n[[out]]\n", "out"),
        ("```\n[[in]]\n> ```\n[[q]]\n```\n[[out]]\n", "out"),
        ("> ```\n> [[in]]\n[[out]]\n", ""),
        ("> ```\n> [[in]]\n> ```\n[[out]]\n", "out"),
        ("   ```\n[[in]]\n```\n[[out]]\n", "out"),
        ("a\n\n    ```\n[[x]]\n\n```\n[[y]]\n", "x"),
        ("a\n    ```\n[[x]]\n\n```\n[[y]]\n", "x"),
        ("```\n[[in]]\n    ```\n[[x]]\n```\n[[out]]\n", "out"),
        ("- ```js\n  [[in]]\n  ```\n[[out]]\n", "out"),
        ("- ```js\n  [[in]]\n[[out]]\n", ""),
        ("- a\n  ```js\n  [[in]]\n  ```\n[[out]]\n", "out"),
        ("- a\n  ```js\n  [[in]]\n[[out]]\n", ""),
        ("- a\n\n    ```js\n    [[in]]\n    ```\n\n[[out]]\n", "out"),
        ("- a\n\n    ```js\n    [[in]]\n```\n[[out]]\n", ""),
        ("- a\n\n```\n[[in]]\n```\n\n    [[code]]\n", ""),
        ("- a\n```\n[[in]]\n```\n\n    [[code]]\n", ""),
        ("```\n[[in]]\n```\n    [[x]]\n", ""),
        ("``` a`b\n[[out]]\n", "out"),
        ("~~~\n[[in]]\n```\n[[in2]]\n~~~\n[[out]]\n", "out"),
        ("1. ```\n   [[in]]\n   ```\n[[out]]\n", "out"),
        ("- a\n\n      [[code]]\n\n[[out]]\n", "out"),
        ("\t```\n[[x]]\n\n```\n[[y]]\n", "x"),
        ("```\n[[in]]\n\n[[in2]]\n", ""),
        ("> ```\n> [[in]]\n```\n[[p]]\n> ```\n[[q]]\n", ""),
        (
            "> ```\n> [[in]]\n\n[[p]]\n\n```\n[[q]]\n```\n[[r]]\n",
            "p r",
        ),
        ("> ```\n> [[in]]\n\n[[p]]\n", "p"),
        ("> ```\n[[p]]\n[[q]]\n> ```\n[[r]]\n", "r"),
        ("- a\n  ```\n  [[in]]\n```\n[[p]]\n  ```\n[[q]]\n", "q"),
        ("- ```\n  [[in]]\n```\n[[p]]\n  ```\n[[q]]\n", "q"),
        (
            "- a\n\n    ```\n    [[in]]\n```\n[[p]]\n    ```\n[[q]]\n",
            "",
        ),
        ("- a\n\n    ```\n    [[in]]\n  ```\n[[p]]\n", "p"),
        ("- a\n  ```\n  [[in]]\n\n[[p]]\n\n[[q]]\n", "p q"),
        ("- a\n  ```\n  [[in]]\n- b [[p]]\n\n[[q]]\n", "p q"),
        ("- a\n  ```\n  [[in]]\n     ```\n[[p]]\n", "p"),
        (
            "- a\n  ```\n  [[in]]\n      ```\n[[p]]\n  ```\n[[q]]\n",
            "q",
        ),
        ("- a\n  - b\n\n  para\n\n      [[code]]\n\n    [[x]]\n", "x"),
        ("- a\n\n     [[x]]\n", "x"),
        ("1. a\n\n      [[x]]\n\n       [[code]]\n", "x code"),
        ("-\n\n    [[x]]\n", "x"),
        ("- a\n[[lazy]]\n\n    [[x]]\n", "lazy x"),
        ("- a\n\n[[p]]\n\n    [[code]]\n", "p"),
        (">     ```\n[[x]]\n\n```\n[[y]]\n", "x"),
        (">    ```\n> [[in]]\n> ```\n[[out]]\n", "out"),
        ("- > ```\n  > [[in]]\n  > ```\n[[out]]\n", "out"),
        ("-\ta\n\n\t```\n\t[[in]]\n\t```\n[[out]]\n", "out"),
        ("# h\n    [[code]]\n", ""),
        ("text\n   # h\n    [[code]]\n", ""),
        ("text\n    # h\n    [[x]]\n", "x"),
        ("- a\n     # h\n      [[code]]\n", ""),
        ("- a\n      # h\n      [[x]]\n", "x"),
        ("> ```\n> [[in]]\n    # h\n[[p]]\n", "p"),
    ] {
        let found: Vec<String> = extract_links(text)
            .into_iter()
            .map(|link| link.target)
            .collect();
        assert_eq!(found.join(" "), links, "{text}");
    }
}

#[test]
fn an_embed_inside_code_is_not_a_base_region() {
    for text in [
        "```md\n![[T.base]]\n```\n",
        "````md\n![[T.base]]\n````\n",
        "~~~\n![[T.base]]\n~~~\n",
        "- ```\n  ![[T.base]]\n  ```\n",
        "para\n\n    ![[T.base]]\n",
        "~~~\n```base\nviews: []\n```\n~~~\n",
    ] {
        assert!(
            base_regions(&parse_note_with_embeds("A.md", text)).is_empty(),
            "{text}"
        );
    }
    let after_a_fence = "  ```\ncode\n```\n![[T.base]]\n";
    assert_eq!(
        base_regions(&parse_note_with_embeds("A.md", after_a_fence)).len(),
        1
    );
}
