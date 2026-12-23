//! Port of senpi `packages/tui/test/markdown-block-cache.test.ts` and
//! `packages/tui/test/markdown-setext-prefilter.test.ts`: the per-block render cache and the
//! growing last block's finished rows must never change a rendered line, and the setext-heading
//! prefilter must lex every source exactly as the unfiltered lexer does.

use std::sync::{Arc, Mutex, MutexGuard};

static CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());
fn cache_test_guard() -> MutexGuard<'static, ()> {
    CACHE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

use maho_tui::components::markdown::{
    DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme, ThemeFn, clear_render_cache,
    lex_markdown_tokens_for_test,
};
use maho_tui::terminal_image::{TerminalCapabilities, with_capabilities};

fn wrap(open: &'static str, close: &'static str) -> ThemeFn {
    Arc::new(move |text: &str| format!("\u{1b}[{open}m{text}\u{1b}[{close}m"))
}

/// senpi `defaultMarkdownTheme`, colored like the chalk theme the upstream test uses.
fn default_theme() -> MarkdownTheme {
    MarkdownTheme {
        id: 9_100,
        heading: wrap("1;36", "0"),
        link: wrap("34", "39"),
        link_url: wrap("2", "22"),
        code: wrap("33", "39"),
        code_block: wrap("32", "39"),
        code_block_border: wrap("2", "22"),
        quote: wrap("3", "23"),
        quote_border: wrap("2", "22"),
        hr: wrap("2", "22"),
        list_bullet: wrap("36", "39"),
        bold: wrap("1", "22"),
        italic: wrap("3", "23"),
        strikethrough: wrap("9", "29"),
        underline: wrap("4", "24"),
        strong: None,
        emphasis: None,
        deleted: None,
        highlight_code: None,
        code_block_indent: None,
    }
}

fn highlighted_theme() -> MarkdownTheme {
    MarkdownTheme {
        id: 9_101,
        highlight_code: Some(Arc::new(|code: &str, lang: Option<&str>| {
            code.split('\n')
                .map(|line| format!("\u{1b}[35m{}: {line}\u{1b}[39m", lang.unwrap_or("-")))
                .collect()
        })),
        ..default_theme()
    }
}

/// Ends inside an unterminated fence, so the last prefixes stream a code block that is never closed.
const MIXED_BLOCKS: &str = "Setext title
============

# ATX heading with `code`, **bold** and 漢字
A [link](https://example.com), <https://auto.example>, www.bare.example, e\u{301}, 👨‍👩‍👧 and ＡＢＣ.
Then $x^2$, ~~struck~~, *em* and a hard break  
after it.

Sub heading
---
- item one
  1. nested ordered
     - deeper 한국어
- [x] task item

- loose a

- loose b

> quoted line
lazy continuation
> - quoted item
> ```js
> const q = 1;
> ```

| col | 中文 |
|:----|----:|
| 1   | 🎉  |

<div>html block</div>

Inline <b>tag</b> and <span>span</span>.

***

~~~
tilde block
~~~

```ts
const unterminated = true;";

/// The definition arrives after the blocks that use it, and resolves in all of them.
const REFERENCE_BLOCKS: &str = "See [the docs][docs] and [docs] in a paragraph.

- a list naming [docs]

[docs]: https://docs.example/path \"Title\"

After the definition, [docs] again.";

/// Tags in code spans leave Marked's lexer state alone. The unclosed `<a ` keeps its link state on
/// for the next paragraph, whose bare URLs then stay text.
const INLINE_TAG_BLOCKS: &str = "Code spans such as `<a href=\"x\">` and `<code>` change nothing, nor does https://first.example.

Opens <a href=\"x\">a link without closing it

Bare https://bare.example/url and www.example.com here.

Raw <code>tag</code> then https://after.example.";

/// Fences a stream grows at the top level, in list items and blockquotes (a list in one too),
/// after fences it closed.
const CODE_BLOCKS: &str = "Intro with 한국어 and a [link](https://example.com).

```ts
const done = 1; // 漢字
```

- step one
- step two:

  ```js
  const nested = 2;
  ```

> ```py
> quoted = 3
> ```

> - quoted step
>
>   ```sh
>   ls -la
>   ```

| col | 中文 |
|-----|------|
| a   | b    |

```bash
echo unterminated";

/// One paragraph of soft-broken lines that a stream grows: bold, emphasis, strikethrough and a
/// link run across line breaks, so each line wraps after the codes still active before it; a long
/// word breaks and a hard break ends it.
fn long_paragraph() -> String {
    let mut lines = vec![
        "stream line 0 lorem ipsum lorem ipsum 한글 漢字 日本語 **bold that".to_string(),
        "runs on** and *emphasis across".to_string(),
        "two lines* with `code` and ~~struck".to_string(),
        "text~~ then a [link that".to_string(),
        "wraps](https://example.com/a/very/long/path/that/breaks) and 👨‍👩‍👧 ＡＢＣ.".to_string(),
        format!("{} and more.", "unbroken".repeat(16)),
    ];
    for n in 0..6 {
        lines.push(format!(
            "stream line {} {}한글 漢字 日本語",
            n + 1,
            "lorem ipsum ".repeat(4)
        ));
    }
    lines.push("hard break here  ".to_string());
    lines.push("after the break.".to_string());
    lines.join("\n")
}

const BLOCK_KINDS: &[&str] = &[
    "Same paragraph text.",
    "# Heading",
    "Setext\n===",
    "- item",
    "1. one",
    "```\ncode\n```",
    "| a | b |\n|---|---|\n| 1 | 2 |",
    "> quote",
    "***",
    "<div>x</div>",
    "$$\nx\n$$",
    "    indented",
];

#[derive(Clone)]
struct Setup {
    padding_x: usize,
    theme: MarkdownTheme,
    style: Option<DefaultTextStyle>,
    options: MarkdownOptions,
}

fn plain() -> Setup {
    Setup {
        padding_x: 1,
        theme: default_theme(),
        style: None,
        options: MarkdownOptions::default(),
    }
}

fn highlighted() -> Setup {
    Setup {
        theme: highlighted_theme(),
        ..plain()
    }
}

/// Every line gets the background when it is finished, highlighted code included.
fn on_background() -> Setup {
    Setup {
        padding_x: 2,
        theme: highlighted_theme(),
        style: Some(DefaultTextStyle {
            color: Some(wrap("37", "39")),
            bg_color: Some(wrap("44", "49")),
            ..Default::default()
        }),
        options: MarkdownOptions::default(),
    }
}

fn create(text: &str, setup: &Setup) -> Markdown {
    Markdown::new(
        text,
        setup.padding_x,
        0,
        setup.theme.clone(),
        setup.style.clone(),
        setup.options.clone(),
    )
}

fn fresh_lines(text: &str, width: usize, setup: &Setup) -> Vec<String> {
    clear_render_cache();
    create(text, setup).render(width)
}

/// The UTF-8 byte offsets of every code-point prefix end of `text`, from the first character.
fn code_point_ends(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(index, character)| index + character.len_utf8())
        .collect()
}

/// Sets every code-point prefix of `corpus` on one warm component, as stream states when
/// `streaming` holds, then renders the whole corpus as the settled message in that component and
/// in a new one. Each render must equal a fresh one with every cache cleared.
fn assert_stream_renders_fresh(corpus: &str, width: usize, setup: &Setup, streaming: bool) {
    let ends = code_point_ends(corpus);
    let expected: Vec<Vec<String>> = ends
        .iter()
        .map(|end| fresh_lines(&corpus[..*end], width, setup))
        .collect();
    clear_render_cache();
    let mut streamed = create("", setup);
    for (index, end) in ends.iter().enumerate() {
        streamed.set_streaming(streaming);
        streamed.set_text(&corpus[..*end]);
        let actual = streamed.render(width);
        assert_eq!(
            actual,
            expected[index],
            "width {width}: {:?}",
            &corpus[..*end]
        );
    }
    streamed.set_streaming(false);
    streamed.set_text(corpus);
    assert_eq!(
        streamed.render(width),
        *expected.last().expect("prefixes"),
        "settled in the streamed component at width {width}"
    );
    assert_eq!(
        create(corpus, setup).render(width),
        *expected.last().expect("prefixes"),
        "settled at width {width}"
    );
}

/// Documents rendered in order through one warm cache, so later ones meet blocks cached for
/// earlier ones.
fn assert_documents_render_fresh(documents: &[String], width: usize) {
    let expected: Vec<Vec<String>> = documents
        .iter()
        .map(|document| fresh_lines(document, width, &plain()))
        .collect();
    clear_render_cache();
    for (index, document) in documents.iter().enumerate() {
        assert_eq!(
            create(document, &plain()).render(width),
            expected[index],
            "{document:?}"
        );
    }
}

fn with_hyperlinks<R>(f: impl FnOnce() -> R) -> R {
    with_capabilities(
        TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks: true,
            ..Default::default()
        },
        f,
    )
}

#[test]
fn streams_every_prefix_of_mixed_blocks_exactly_as_fresh_renders() {
    let _guard = cache_test_guard();
    for width in [20, 80, 120] {
        assert_stream_renders_fresh(MIXED_BLOCKS, width, &plain(), false);
    }
}

#[test]
fn streams_link_references_and_state_setting_inline_tags_exactly_as_fresh_renders() {
    let _guard = cache_test_guard();
    for width in [20, 80, 120] {
        assert_stream_renders_fresh(REFERENCE_BLOCKS, width, &plain(), false);
        assert_stream_renders_fresh(INLINE_TAG_BLOCKS, width, &plain(), false);
    }
}

#[test]
fn renders_highlighted_stream_states_and_their_settled_message_exactly_as_fresh_renders() {
    let _guard = cache_test_guard();
    for width in [20, 80, 120] {
        // The definition turns the block cache off, so closed fences are reused through the
        // highlight cache alone.
        let uncached_blocks =
            format!("[docs]: https://docs.example\n\nSee [docs].\n\n{CODE_BLOCKS}");
        for corpus in [
            MIXED_BLOCKS,
            REFERENCE_BLOCKS,
            INLINE_TAG_BLOCKS,
            CODE_BLOCKS,
            uncached_blocks.as_str(),
        ] {
            assert_stream_renders_fresh(corpus, width, &highlighted(), true);
        }
    }
}

#[test]
fn streams_a_growing_paragraph_list_and_fence_on_a_background_and_with_hyperlinks_exactly_as_fresh_renders()
 {
    let _guard = cache_test_guard();
    let long = long_paragraph();
    for width in [20, 80, 120] {
        assert_stream_renders_fresh(&long, width, &plain(), true);
        for corpus in [long.as_str(), MIXED_BLOCKS, CODE_BLOCKS] {
            assert_stream_renders_fresh(corpus, width, &on_background(), true);
        }
        with_hyperlinks(|| assert_stream_renders_fresh(&long, width, &plain(), true));
    }
}

#[test]
fn reuses_the_growing_blocks_finished_lines_only_under_the_width_background_and_theme_they_were_finished_with()
 {
    let _guard = cache_test_guard();
    let long = long_paragraph();
    let mut fence_lines = vec!["```ts".to_string()];
    for n in 0..12 {
        fence_lines.push(format!(
            "const v{n} = \"漢字 {n}\"; // {}",
            "note ".repeat(n)
        ));
    }
    let fence = fence_lines.join("\n");
    let backgrounds = ["44", "41", "42"];
    for corpus in [long.as_str(), fence.as_str()] {
        let color = Arc::new(std::sync::Mutex::new("44"));
        let style = DefaultTextStyle {
            bg_color: Some({
                let color = Arc::clone(&color);
                Arc::new(move |text: &str| {
                    let color = *color
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    format!("\u{1b}[{color}m{text}\u{1b}[49m")
                })
            }),
            ..Default::default()
        };
        let setup = Setup {
            padding_x: 1,
            theme: highlighted_theme(),
            style: Some(style),
            options: MarkdownOptions::default(),
        };
        let mut streamed = create("", &setup);
        for (index, end) in code_point_ends(corpus).into_iter().enumerate() {
            // Five stream states per width, so most renders follow one at the same width.
            let width = [20, 80, 120][(index / 5) % 3];
            if index % 7 == 3 {
                let background = backgrounds[(index / 7) % backgrounds.len()];
                *color
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = background;
                // The Rust style is owned; captured theme changes require invalidation.
                streamed.invalidate();
            }
            if index % 11 == 5 {
                // A theme switch keeps the background function and changes what it draws.
                let background = if index % 2 == 1 { "43" } else { "44" };
                *color
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = background;
                streamed.invalidate();
            }
            let text = &corpus[..end];
            streamed.set_streaming(true);
            streamed.set_text(text);
            let actual = streamed.render(width);
            let expected = fresh_lines(text, width, &setup);
            assert_eq!(actual, expected, "width {width}: {text:?}");
        }
        streamed.set_streaming(false);
        streamed.set_text(corpus);
        assert_eq!(
            streamed.render(80),
            fresh_lines(corpus, 80, &setup),
            "settled"
        );
    }
}

#[test]
fn keeps_stream_states_out_of_the_whole_message_and_growing_fence_caches_and_stores_the_settled_message()
 {
    let _guard = cache_test_guard();
    let entries = || -> Vec<usize> {
        let rows = maho_tui::bounded_cache::bounded_cache_totals();
        [
            "markdown.render",
            "markdown.parse",
            "markdown.content-key",
            "markdown.highlight",
        ]
        .iter()
        .map(|name| {
            rows.iter()
                .find(|row| row.name == *name)
                .map(|row| row.entries)
                .unwrap_or(usize::MAX)
        })
        .collect()
    };
    clear_render_cache();
    let setup = highlighted();
    let mut streamed = create("", &setup);
    for end in code_point_ends(CODE_BLOCKS) {
        // Trimmed as the assistant message trims its text, so a stream state never ends in blank
        // space.
        streamed.set_streaming(true);
        streamed.set_text(CODE_BLOCKS[..end].trim());
        streamed.render(80);
    }
    // Each fence the stream closed is highlighted once; the unterminated one it still grows is
    // never stored.
    assert_eq!(entries(), vec![0, 0, 0, 4]);
    let block_row = maho_tui::bounded_cache::bounded_cache_totals()
        .into_iter()
        .find(|row| row.name == "markdown.block");
    assert!(
        block_row.map(|row| row.entries).unwrap_or(0) > 0,
        "finished blocks of stream states still use the block cache"
    );

    create(CODE_BLOCKS, &setup).render(80);
    assert_eq!(entries(), vec![1, 1, 1, 5]);
}

#[test]
fn renders_a_block_cached_before_another_block_type_definition_or_inline_tag_exactly_as_fresh_renders()
 {
    let _guard = cache_test_guard();
    let mut documents: Vec<String> = Vec::new();
    for first in BLOCK_KINDS {
        for second in BLOCK_KINDS {
            documents.push(format!("{first}\n{second}\n\ntail"));
            documents.push(format!("{first}\n\n{second}\n\ntail"));
        }
    }
    for document in [
        "Bare https://bare.example/url here.\n\ntail",
        "Code `<a href=\"x\">` only.\n\nBare https://bare.example/url here.\n\ntail",
        "Opens <a href=\"x\">\n\nBare https://bare.example/url here.\n\ntail",
        "See [docs] here.\n\ntail",
        "See [docs] here.\n\n[docs]: https://docs.example\n\ntail",
        "> [docs]: https://a.example\n> quoted\n\ntail",
        "[docs]: https://a.example\n\n> [docs]: https://a.example\n> quoted\n\ntail",
    ] {
        documents.push(document.to_string());
    }
    assert_documents_render_fresh(&documents, 80);
}

#[test]
fn keys_cached_blocks_by_every_parameter_their_lines_depend_on() {
    let _guard = cache_test_guard();
    let document = [
        "# Heading with a [link](https://example.com)",
        "3) ordered from three, \\*escaped\\* and $x^2$",
        "",
        "```ts",
        "const code = 1;",
        "```",
        "",
        "tail",
    ]
    .join("\n");
    // The code block indent is mutated on the theme below: it must be keyed apart from the
    // theme's identity.
    let base = default_theme();
    let render = |setup: &Setup, width: usize, hyperlinks: bool, fresh: bool| -> Vec<String> {
        let render_with = || {
            if fresh {
                clear_render_cache();
            }
            create(&document, setup).render(width)
        };
        let caps = TerminalCapabilities {
            images: None,
            true_color: true,
            hyperlinks,
            ..Default::default()
        };
        with_capabilities(caps, render_with)
    };
    let steps: Vec<(&str, usize, Setup, bool)> = vec![
        ("base", 80, plain(), false),
        ("width", 60, plain(), false),
        (
            "paddingX",
            80,
            Setup {
                padding_x: 2,
                ..plain()
            },
            false,
        ),
        (
            "theme",
            80,
            Setup {
                theme: MarkdownTheme {
                    id: 9_102,
                    heading: wrap("31", "39"),
                    ..base.clone()
                },
                ..plain()
            },
            false,
        ),
        (
            "code block indent",
            80,
            Setup {
                theme: MarkdownTheme {
                    code_block_indent: Some("    ".into()),
                    ..base.clone()
                },
                ..plain()
            },
            false,
        ),
        (
            "default text style",
            80,
            Setup {
                style: Some(DefaultTextStyle {
                    color: Some(wrap("90", "39")),
                    italic: true,
                    ..Default::default()
                }),
                ..plain()
            },
            false,
        ),
        (
            "background",
            80,
            Setup {
                style: Some(DefaultTextStyle {
                    bg_color: Some(wrap("44", "49")),
                    ..Default::default()
                }),
                ..plain()
            },
            false,
        ),
        (
            "ordered markers",
            80,
            Setup {
                options: MarkdownOptions {
                    preserve_ordered_list_markers: true,
                    ..Default::default()
                },
                ..plain()
            },
            false,
        ),
        (
            "backslash escapes",
            80,
            Setup {
                options: MarkdownOptions {
                    preserve_backslash_escapes: true,
                    ..Default::default()
                },
                ..plain()
            },
            false,
        ),
        (
            "LaTeX off",
            80,
            Setup {
                options: MarkdownOptions {
                    render_latex: Some(false),
                    ..Default::default()
                },
                ..plain()
            },
            false,
        ),
        ("hyperlinks", 80, plain(), true),
    ];
    let expected: Vec<Vec<String>> = steps
        .iter()
        .map(|(_, width, setup, hyperlinks)| render(setup, *width, *hyperlinks, true))
        .collect();
    for (index, (name, _, _, _)) in steps.iter().enumerate().skip(1) {
        assert_ne!(expected[index], expected[0], "{name} must change the lines");
    }
    clear_render_cache();
    for (index, (name, width, setup, hyperlinks)) in steps.iter().enumerate() {
        assert_eq!(
            render(setup, *width, *hyperlinks, false),
            expected[index],
            "{name}"
        );
    }
}

const MIXED_WITHOUT_UNDERLINES: &str = "# ATX heading with a hyphen-ated word
Intro paragraph: a minus - sign, x = y math, and an arrow -> here.
Second line of the same paragraph  

- item one
- item two
  continued line of item two
  1. nested ordered
  2. nested second
- [ ] task item

> quoted line
> second quoted line with = inside it
lazy continuation line
>
> - quoted list item

| col a | col b |
|:------|------:|
| 1     | 2     |
| 漢字  | テスト |

```ts
const a = b - c;
let x = y;
```

~~~
tilde fenced block
~~~

한국어 문단입니다. 中文段落。日本語の段落です。
Tabs\tinside\tthe line and a trailing tab\t

$$
E = mc^2
$$

Inline $x = 1$ and \\(y\\) math, ~~struck~~ and **bold** text.

<div>html block</div>

[ref]: https://example.com/path

    indented code line";

const SETEXT_SECTION: &str = "Setext title
============

Second setext title
---

> Quoted setext
> ===

- Listed setext
  ---

漢字の見出し
======

Closing paragraph.";

/// Each case puts its candidate line first, so no earlier line can switch the prefilter on for it.
const UNDERLINE_FIRST_CASES: &[&str] = &[
    "Title\n=====\nBody text after the heading.",
    "Title\r\n---\r\nBody text after the heading.",
    "Title\r===\rBody text after the heading.",
    "Title\n===\t\nBody text after a tab-trailed underline.",
    "Title\n---   \nBody text after a space-trailed underline.",
    "> Quoted title\n> ===\n> quoted body",
    "- Item title\n  ---\n  item body",
    "1. Ordered title\n   ===\n   ordered body",
    "漢字のタイトル\n======\n本文です。",
    "제목입니다\r\n---\r\n본문입니다.",
    "Two line\nparagraph title\n-\nAfter",
    "a | b\n- | -\n1 | 2",
    "Paragraph\n\n---\n\nAfter a thematic break.",
    "```\nx =\n```\nText after a fence whose code line ends in an equals sign.",
    "Title\n=== trailing words\nnot an underline",
];

/// `lex_markdown` skips the setext-heading rule when no line can be an underline; the filtered
/// lex must match the unfiltered one token for token at every prefix.
fn assert_every_prefix_lexes_alike(corpus: &str) {
    for end in 0..=corpus.len() {
        if !corpus.is_char_boundary(end) {
            continue;
        }
        let source = &corpus[..end];
        let prefiltered = lex_markdown_tokens_for_test(source, true);
        let reference = lex_markdown_tokens_for_test(source, false);
        assert_eq!(prefiltered, reference, "prefix {end}: {source:?}");
    }
}

#[test]
fn leaves_no_line_of_the_mixed_block_ending_in_equals_or_minus() {
    for line in MIXED_WITHOUT_UNDERLINES.split('\n') {
        let trimmed = line.trim_end();
        assert!(
            !trimmed.ends_with('=') && !trimmed.ends_with('-'),
            "{line:?}"
        );
    }
}

#[test]
fn lexes_every_lf_corpus_prefix_exactly_as_the_unfiltered_lexer() {
    let corpus = format!("{MIXED_WITHOUT_UNDERLINES}\n\n{SETEXT_SECTION}");
    assert_every_prefix_lexes_alike(&corpus);
}

#[test]
fn lexes_every_crlf_corpus_prefix_exactly_as_the_unfiltered_lexer() {
    let corpus = format!("{MIXED_WITHOUT_UNDERLINES}\n\n{SETEXT_SECTION}").replace('\n', "\r\n");
    assert_every_prefix_lexes_alike(&corpus);
}

#[test]
fn lexes_every_cr_corpus_prefix_exactly_as_the_unfiltered_lexer() {
    let corpus = format!("{MIXED_WITHOUT_UNDERLINES}\n\n{SETEXT_SECTION}").replace('\n', "\r");
    assert_every_prefix_lexes_alike(&corpus);
}

#[test]
fn lexes_every_prefix_of_underline_first_sources_exactly_as_the_unfiltered_lexer() {
    for corpus in UNDERLINE_FIRST_CASES {
        assert_every_prefix_lexes_alike(corpus);
    }
}

/// Clears the shared render/parse/block caches before every render, so the only state carried
/// between renders is the component's own finished-row memo; the lines must still match a fresh
/// component with every cache cleared.
#[test]
fn reuses_the_growing_blocks_finished_lines_across_width_and_background_changes() {
    let _guard = cache_test_guard();
    let long = long_paragraph();
    let mut fence_lines = vec!["```ts".to_string()];
    for n in 0..12 {
        fence_lines.push(format!(
            "const v{n} = \"漢字 {n}\"; // {}",
            "note ".repeat(n)
        ));
    }
    let fence = fence_lines.join("\n");
    let backgrounds = ["44", "41", "42"];
    for corpus in [long.as_str(), fence.as_str()] {
        let color = Arc::new(std::sync::Mutex::new("44"));
        let style = DefaultTextStyle {
            bg_color: Some({
                let color = Arc::clone(&color);
                Arc::new(move |text: &str| {
                    let color = *color
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    format!("\u{1b}[{color}m{text}\u{1b}[49m")
                })
            }),
            ..Default::default()
        };
        let setup = Setup {
            padding_x: 1,
            theme: highlighted_theme(),
            style: Some(style),
            options: MarkdownOptions::default(),
        };
        let mut streamed = create("", &setup);
        for (index, end) in code_point_ends(corpus).into_iter().enumerate() {
            // Five stream states per width, so most renders follow one at the same width.
            let width = [20, 80, 120][(index / 5) % 3];
            if index % 7 == 3 {
                let background = backgrounds[(index / 7) % backgrounds.len()];
                *color
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = background;
                // The Rust style is owned; captured theme changes require invalidation.
                streamed.invalidate();
            }
            if index % 11 == 5 {
                // A theme switch keeps the background function and changes what it draws.
                let background = if index % 2 == 1 { "43" } else { "44" };
                *color
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = background;
                streamed.invalidate();
            }
            let text = &corpus[..end];
            streamed.set_streaming(true);
            streamed.set_text(text);
            clear_render_cache();
            let actual = streamed.render(width);
            let expected = fresh_lines(text, width, &setup);
            assert_eq!(actual, expected, "width {width}: {text:?}");
        }
    }
}
