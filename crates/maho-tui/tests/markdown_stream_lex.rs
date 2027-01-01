//! Port of senpi `packages/tui/test/markdown-stream-lex.test.ts`: lexing only the end of a
//! Markdown reply that grows must give the same tokens as lexing the whole text.

use maho_tui::components::markdown::{
    LexedMarkdown, lex_grown_markdown, lex_markdown_tokens_for_test,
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
            let tokens = lex_grown_markdown(text, last.as_ref());
            let whole = lex_markdown_tokens_for_test(text, true);
            assert_eq!(tokens, whole, "{text:?}");
            last = Some(LexedMarkdown {
                text: text.to_owned(),
                tokens,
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
    ] {
        let mut last: Option<LexedMarkdown> = None;
        for end in boundaries(source).into_iter().skip(1) {
            let text = &source[..end];
            let tokens = lex_grown_markdown(text, last.as_ref());
            assert_eq!(tokens, lex_markdown_tokens_for_test(text, true), "{text:?}");
            last = Some(LexedMarkdown {
                text: text.to_owned(),
                tokens,
            });
        }
    }
}

#[test]
fn keeps_the_blocks_before_the_last_one_and_lexes_them_again_when_the_text_defines_a_link() {
    let text = "# Title\n\nfirst\n\n- a\n- b\n\nsecond [ref]\n\nthird";
    let last = LexedMarkdown {
        text: text.to_owned(),
        tokens: lex_markdown_tokens_for_test(text, true),
    };
    let grown = lex_grown_markdown(&format!("{text} grows"), Some(&last));
    assert!(grown.len() > 4);
    for index in 0..grown.len() - 1 {
        assert_eq!(grown[index], last.tokens[index]);
    }

    let defined = lex_grown_markdown(
        &format!("{text}\n\n[ref]: https://example.com"),
        Some(&last),
    );
    assert_ne!(defined[0], last.tokens[0]);
}
