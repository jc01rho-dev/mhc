//! Ports senpi `packages/tui/test/box-row-reuse.test.ts` and
//! `packages/tui/test/text-incremental-wrap.test.ts` (senpi 2ff65ed2b7): a reused `Text` or
//! `Box` must render exactly like a fresh one through every edit.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use maho_tui::components::box_::{BackgroundFn, Box};
use maho_tui::components::text::Text;
use maho_tui::tui::Component;

/// senpi's mulberry32 `seededRandom`.
fn seeded_random(seed: u32) -> impl FnMut() -> f64 {
    let mut state = seed;
    move || {
        state = state.wrapping_add(0x6d2b_79f5);
        let mut t = (state ^ (state >> 15)).wrapping_mul(1 | state);
        t = (t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t))) ^ t;
        f64::from(t ^ (t >> 14)) / 4_294_967_296.0
    }
}

fn index(random: &mut impl FnMut() -> f64, len: usize) -> usize {
    ((random() * len as f64) as usize).min(len.saturating_sub(1))
}

fn red() -> BackgroundFn {
    Rc::new(|text: &str| format!("\x1b[41m{text}\x1b[49m"))
}

fn blue() -> BackgroundFn {
    Rc::new(|text: &str| format!("\x1b[44m{text}\x1b[49m"))
}

const BOX_PIECES: [&str; 7] = [
    "alpha",
    "beta gamma",
    "漢字かな",
    "데이터 흐름",
    "\x1b[31mred\x1b[39m",
    "\x1b[1mbold\x1b[22m",
    "widewidewidewidewidewidewidewidewide",
];

fn words(random: &mut impl FnMut() -> f64) -> String {
    let count = 1 + index(random, 5);
    (0..count)
        .map(|_| BOX_PIECES[index(random, BOX_PIECES.len())])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Mostly grows the last line, as a stream does; sometimes adds, rewrites, inserts or drops a line.
fn edit(lines: &[String], random: &mut impl FnMut() -> f64) -> Vec<String> {
    let mut next = lines.to_vec();
    let roll = random();
    let at = index(random, next.len());
    if roll < 0.45 {
        let last = next.pop().unwrap_or_default();
        next.push(format!("{last} {}", words(random)));
    } else if roll < 0.65 {
        next.push(words(random));
    } else if roll < 0.8 {
        next[at] = words(random);
    } else if roll < 0.9 {
        next.insert(at, words(random));
    } else if next.len() > 1 {
        next.remove(at);
    }
    next
}

fn fresh_box(texts: &[String], bg: &BackgroundFn, width: usize) -> Vec<String> {
    let mut fresh = Box::with_padding(1, 1);
    fresh.set_bg_fn(Some(Rc::clone(bg)));
    for text in texts {
        fresh.add_child(Rc::new(RefCell::new(Text::with_padding(
            text.clone(),
            0,
            0,
        ))));
    }
    fresh.render(width)
}

#[test]
fn box_renders_like_a_fresh_box_through_edits_background_changes_and_resizes() {
    for seed in 1..=30 {
        let mut random = seeded_random(seed);
        let mut lines = vec!["first line".to_owned(), words(&mut random)];
        let body = Rc::new(RefCell::new(Text::with_padding(lines.join("\n"), 0, 0)));
        let (red, blue) = (red(), blue());
        let mut bg_is_red = true;
        let mut width = 40;
        let mut reused = Box::with_padding(1, 1);
        reused.set_bg_fn(Some(Rc::clone(&red)));
        reused.add_child(Rc::new(RefCell::new(Text::with_padding("title", 0, 0))));
        reused.add_child(body.clone());
        for step in 0..40 {
            let roll = random();
            if roll < 0.1 {
                bg_is_red = !bg_is_red;
                reused.set_bg_fn(Some(Rc::clone(if bg_is_red { &red } else { &blue })));
            } else if roll < 0.2 {
                width = 12 + index(&mut random, 60);
            } else {
                lines = edit(&lines, &mut random);
                body.borrow_mut().set_text(lines.join("\n"));
            }
            let bg = if bg_is_red { &red } else { &blue };
            assert_eq!(
                reused.render(width),
                fresh_box(&["title".to_owned(), lines.join("\n")], bg, width),
                "seed {seed} step {step}"
            );
        }
    }
}

#[test]
fn box_pads_again_only_the_rows_whose_line_changed() {
    let padded = Rc::new(Cell::new(0));
    let count = Rc::clone(&padded);
    let bg: BackgroundFn = Rc::new(move |text: &str| {
        count.set(count.get() + 1);
        format!("\x1b[41m{text}\x1b[49m")
    });
    let lines: Vec<String> = (0..30).map(|index| format!("line {index}")).collect();
    let body = Rc::new(RefCell::new(Text::with_padding(lines.join("\n"), 0, 0)));
    let mut reused = Box::with_padding(1, 1);
    reused.set_bg_fn(Some(bg));
    reused.add_child(body.clone());
    reused.render(40);
    let mut grown = lines[..lines.len() - 1].to_vec();
    grown.push("line 29 grew".to_owned());
    body.borrow_mut().set_text(grown.join("\n"));
    padded.set(0);
    reused.render(40);
    // The background sample, then the one changed row.
    assert_eq!(padded.get(), 2);
}

#[test]
fn box_pads_content_that_arrives_after_an_empty_render() {
    let body = Rc::new(RefCell::new(Text::with_padding("", 0, 0)));
    let mut reused = Box::with_padding(1, 1);
    reused.add_child(body.clone());
    assert!(reused.render(20).is_empty());
    body.borrow_mut().set_text("content");
    let mut fresh = Box::with_padding(1, 1);
    fresh.add_child(Rc::new(RefCell::new(Text::with_padding("content", 0, 0))));
    assert_eq!(reused.render(20), fresh.render(20));
    body.borrow_mut().set_text("");
    assert!(reused.render(20).is_empty());
    body.borrow_mut().set_text("content");
    assert_eq!(reused.render(20), fresh.render(20));
}

const TEXT_PIECES: [&str; 25] = [
    "alpha",
    "beta gamma",
    "漢字かな",
    "데이터 흐름",
    "👨\u{200d}👩\u{200d}👧",
    "unbrokenunbrokenunbrokenunbrokenunbroken",
    "\ttabbed",
    "  ",
    "end.",
    "\x1b[31m",
    "\x1b[1m",
    "\x1b[22m",
    "\x1b[39m",
    "\x1b[0m",
    "\x1b[38;5;208m",
    "\x1b[48;5;24m",
    "\x1b[4m",
    "\x1b[24m",
    "\x1b]8;;https://example.com\x1b\\",
    "\x1b]8;;\x1b\\",
    "\n",
    "\n",
    "\n",
    "\r\n",
    "\r",
];

fn chunk(random: &mut impl FnMut() -> f64) -> String {
    let mut text = String::new();
    let count = 1 + index(random, 8);
    for _ in 0..count {
        text.push_str(TEXT_PIECES[index(random, TEXT_PIECES.len())]);
        if random() < 0.5 {
            text.push(' ');
        }
    }
    text
}

/// Mostly appends, as a stream does; sometimes rewrites the last line, edits earlier text,
/// truncates or blanks. Positions are counted in chars so every cut is a char boundary.
fn mutate(text: &str, random: &mut impl FnMut() -> f64) -> String {
    let chars: Vec<char> = text.chars().collect();
    let roll = random();
    if roll < 0.6 {
        return format!("{text}{}", chunk(random));
    }
    if roll < 0.75 {
        let keep = text.rfind('\n').map_or(0, |at| at + 1);
        return format!("{}{}", &text[..keep], chunk(random));
    }
    if roll < 0.85 && !chars.is_empty() {
        let at = index(random, chars.len());
        let before: String = chars[..at].iter().collect();
        let after: String = chars[at + 1..].iter().collect();
        return format!("{before}{}{after}", chunk(random));
    }
    if roll < 0.95 {
        let at = index(random, chars.len() + 1).min(chars.len());
        return chars[..at].iter().collect();
    }
    if random() < 0.5 {
        String::new()
    } else {
        "  \n ".to_owned()
    }
}

fn text_with(text: &str, padding_x: usize, padding_y: usize, bg: Option<&BackgroundFn>) -> Text {
    let mut component = Text::with_padding(text, padding_x, padding_y);
    if let Some(bg) = bg {
        component.set_custom_bg_fn(Some(Rc::clone(bg)));
    }
    component
}

#[test]
fn text_renders_every_grown_or_edited_text_exactly_like_a_fresh_text() {
    let background: BackgroundFn = Rc::new(|line: &str| format!("\x1b[44m{line}\x1b[49m"));
    let layouts: [(usize, usize, Option<&BackgroundFn>); 3] =
        [(0, 0, None), (1, 1, None), (2, 0, Some(&background))];
    for seed in 1..=40u32 {
        for (padding_x, padding_y, bg) in layouts {
            let mut random = seeded_random(seed * 31 + padding_x as u32);
            let mut reused = text_with("", padding_x, padding_y, bg);
            let mut text = String::new();
            for step in 0..40 {
                text = mutate(&text, &mut random);
                reused.set_text(text.clone());
                let widths: &[usize] = if step % 7 == 6 { &[23, 40] } else { &[40] };
                for &width in widths {
                    let fresh = text_with(&text, padding_x, padding_y, bg).render(width);
                    assert_eq!(
                        reused.render(width),
                        fresh,
                        "seed {seed} step {step} width {width} text {text:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn text_keeps_the_wrapped_lines_when_set_to_the_same_text() {
    let calls = Rc::new(Cell::new(0));
    let count = Rc::clone(&calls);
    let bg: BackgroundFn = Rc::new(move |line: &str| {
        count.set(count.get() + 1);
        line.to_owned()
    });
    let mut text = text_with("alpha beta gamma\ndelta", 0, 0, Some(&bg));
    let lines = text.render(10);
    calls.set(0);
    text.set_text("alpha beta gamma\ndelta");
    assert_eq!(text.render(10), lines);
    assert_eq!(calls.get(), 0, "the same text keeps the cached render");
}
