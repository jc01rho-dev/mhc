//! Port of senpi `packages/tui/test/markdown-stream-lex.test.ts`: lexing only the end of a
//! Markdown reply that grows must give the same tokens as lexing the whole text.

use std::sync::Arc;

use maho_tui::components::markdown::{
    LexedMarkdown, Markdown, MarkdownOptions, MarkdownTheme, ThemeFn, lex_grown_markdown,
    lex_markdown_tokens_for_test,
};

const PIECES: [&str; 39] = [
    "plain words here",
    "한국어 문장입니다. **굵게** 그리고 `code`",
    "\n\n",
    "\n\n",
    "\n\n",
    "\n",
    "# heading",
    "- item",
    "  continued",
    "1. first",
    "2. second",
    "> quote",
    "> [ref]: https://example.com/quoted",
    "```ts\nconst a = 1;\n",
    "```",
    "    indented",
    "| a | b |\n| - | - |\n| 1 | 2 |",
    "---",
    "===",
    "<div>",
    "</div>",
    "<!-- open",
    "-->",
    "<a href='x'>",
    "</a>",
    "<pre>",
    "[ref]",
    "[ref]: https://example.com",
    "https://example.com/a",
    "$$x^2",
    "$$",
    "\\[y",
    "\\]",
    "~~gone~~",
    "\tTab",
    "\r\n",
    "*",
    "_",
    " ",
];

fn sequence(seed: u64) -> impl FnMut(usize) -> usize {
    let mut state = seed;
    move |limit| {
        state = (state * 48271) % 2147483647;
        state as usize % limit
    }
}

fn boundaries(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect()
}

#[test]
fn gives_the_tokens_of_lexing_the_whole_text_whatever_arrives_next() {
    for seed in 1..=400u64 {
        let mut next = sequence(seed);
        let mut source = String::new();
        for _ in 0..24 {
            source.push_str(PIECES[next(PIECES.len())]);
        }
        let mut last: Option<LexedMarkdown> = None;
        let ends = boundaries(&source);
        let mut at = 1;
        while at < ends.len() {
            let text = &source[..ends[at]];
            let tokens = lex_grown_markdown(text, last.take());
            let whole = lex_markdown_tokens_for_test(text, true);
            assert_eq!(tokens, whole, "{text:?}");
            last = Some(LexedMarkdown {
                text: text.to_owned(),
                tokens: Arc::new(tokens),
            });
            at += 1 + next(7);
        }
    }
}

#[test]
fn gives_them_for_blocks_that_later_text_joins_or_closes() {
    for source in [
        "1. a\n\n2. b\n\ntext\n\n3. c",
        "- a\n\n- b\n\n  more\n\ntext",
        "intro\n\n$$x\n\ny\n$$\n\ntext",
        "intro\n\n\\[x\n\ny\n\\]\n\ntext",
        "a\tb\n\nc\r\n\r\nd\n\ntext",
        "<div>\n\ntext\n\n</div>\n\n<!-- a\n\nb -->\n\ntext",
        "    code\n\n    more\n\ntext",
        "> a\n\n> b\n\ntext",
        "hello\n#tag",
        "hello\n#######",
        "hello\n***bold***",
        "hello\n___bold___",
        "hello\n- - -a",
    ] {
        let mut last: Option<LexedMarkdown> = None;
        for end in boundaries(source).into_iter().skip(1) {
            let text = &source[..end];
            let tokens = lex_grown_markdown(text, last.take());
            assert_eq!(tokens, lex_markdown_tokens_for_test(text, true), "{text:?}");
            last = Some(LexedMarkdown {
                text: text.to_owned(),
                tokens: Arc::new(tokens),
            });
        }
    }
}

#[test]
fn lexes_the_settled_blocks_again_when_the_text_defines_a_link() {
    let text = "# Title\n\nfirst\n\n- a\n- b\n\nsecond [ref]\n\nthird";
    let last_tokens = lex_markdown_tokens_for_test(text, true);
    let last = LexedMarkdown {
        text: text.to_owned(),
        tokens: Arc::new(last_tokens.clone()),
    };
    let grown_text = format!("{text} grows");
    let grown = lex_grown_markdown(&grown_text, Some(last));
    assert_eq!(grown, lex_markdown_tokens_for_test(&grown_text, true));

    let defined_text = format!("{text}\n\n[ref]: https://example.com");
    let defined = lex_grown_markdown(
        &defined_text,
        Some(LexedMarkdown {
            text: text.to_owned(),
            tokens: Arc::new(last_tokens.clone()),
        }),
    );
    assert_eq!(defined, lex_markdown_tokens_for_test(&defined_text, true));
    let changed = defined
        .iter()
        .zip(last_tokens.iter())
        .position(|(after, before)| after != before)
        .expect("the definition resolves the reference in the settled paragraph");
    assert!(
        defined[changed].raw().contains("second [ref]"),
        "changed token: {:?}",
        defined[changed]
    );
}

fn plain_theme() -> MarkdownTheme {
    let style: ThemeFn = Arc::new(|text: &str| text.to_string());
    MarkdownTheme {
        id: 9_202,
        heading: Arc::clone(&style),
        link: Arc::clone(&style),
        link_url: Arc::clone(&style),
        code: Arc::clone(&style),
        code_block: Arc::clone(&style),
        code_block_border: Arc::clone(&style),
        quote: Arc::clone(&style),
        quote_border: Arc::clone(&style),
        hr: Arc::clone(&style),
        list_bullet: Arc::clone(&style),
        bold: Arc::clone(&style),
        italic: Arc::clone(&style),
        strikethrough: Arc::clone(&style),
        underline: Arc::clone(&style),
        strong: None,
        emphasis: None,
        deleted: None,
        highlight_code: None,
        code_block_indent: None,
    }
}

#[test]
fn streaming_markdown_renders_each_step_like_a_fresh_render() {
    let chunks = [
        "# Title\n\nfirst paragraph",
        "\n\n```ts\nconst a = 1;\n```\n",
        "\n- one\n- two\n\nsecond [ref]\n",
        "\n[ref]: https://example.com\n\nlast paragraph",
    ];
    let mut streamed = Markdown::new("", 0, 0, plain_theme(), None, MarkdownOptions::default());
    streamed.set_streaming(true);
    let mut text = String::new();
    for chunk in chunks {
        text.push_str(chunk);
        streamed.set_text(&text);
        let got = streamed.render(60);
        let mut fresh = Markdown::new(&text, 0, 0, plain_theme(), None, MarkdownOptions::default());
        assert_eq!(got, fresh.render(60), "{text:?}");
    }
}
