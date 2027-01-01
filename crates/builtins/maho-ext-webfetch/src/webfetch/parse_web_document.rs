use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer, TokenizerOpts,
    states::RawKind,
};
use html5ever::{QualName, ns};
use std::cell::{Cell, RefCell};
use url::Url;
struct InertParser {
    document: dom_query::Document,
    stack: RefCell<Vec<dom_query::NodeId>>,
    pending: RefCell<String>,
}
fn source_attributes(tag: &str) -> Vec<html5ever::Attribute> {
    let bytes = tag.as_bytes();
    let mut position = 1;
    let mut attributes = Vec::new();
    let whitespace = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 12);
    while position < bytes.len()
        && !whitespace(bytes[position])
        && !matches!(bytes[position], b'/' | b'>')
    {
        position += 1;
    }
    while position < bytes.len() {
        while position < bytes.len() && (whitespace(bytes[position]) || bytes[position] == b'/') {
            position += 1;
        }
        if position == bytes.len() || bytes[position] == b'>' {
            break;
        }
        let start = position;
        while position < bytes.len()
            && !whitespace(bytes[position])
            && !matches!(bytes[position], b'=' | b'/' | b'>')
        {
            position += 1;
        }
        let name = &tag[start..position];
        while position < bytes.len() && whitespace(bytes[position]) {
            position += 1;
        }
        let mut value = "";
        if position < bytes.len() && bytes[position] == b'=' {
            position += 1;
            while position < bytes.len() && whitespace(bytes[position]) {
                position += 1;
            }
            let quote = bytes
                .get(position)
                .copied()
                .filter(|byte| matches!(byte, b'\'' | b'"'));
            if quote.is_some() {
                position += 1;
            }
            let start = position;
            while position < bytes.len()
                && quote.map_or_else(
                    || !whitespace(bytes[position]) && bytes[position] != b'>',
                    |quote| bytes[position] != quote,
                )
            {
                position += 1;
            }
            value = &tag[start..position];
            if quote.is_some() && position < bytes.len() {
                position += 1;
            }
        }
        if !attributes
            .iter()
            .any(|attribute: &html5ever::Attribute| attribute.name.local.as_ref() == name)
        {
            let decoded = dom_query::Document::fragment(
                format!("<i value=\"{}\"></i>", value.replace('"', "&quot;")).as_str(),
            )
            .select("i")
            .attr("value")
            .expect("attribute decoder");
            attributes.push(html5ever::Attribute {
                name: QualName::new(None, ns!(), name.into()),
                value: decoded,
            });
        }
    }
    attributes
}
fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "basefont"
            | "br"
            | "col"
            | "command"
            | "embed"
            | "frame"
            | "hr"
            | "img"
            | "input"
            | "isindex"
            | "keygen"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
fn implies_close(open: &str, current: &str) -> bool {
    match open {
        "tr" => matches!(current, "tr" | "th" | "td"),
        "th" => current == "th",
        "td" => matches!(current, "thead" | "th" | "td"),
        "body" => matches!(current, "head" | "link" | "script"),
        "li" => current == "li",
        "select" | "input" | "output" | "button" | "datalist" | "textarea" => matches!(
            current,
            "input" | "option" | "optgroup" | "select" | "button" | "datalist" | "textarea"
        ),
        "option" => current == "option",
        "optgroup" => matches!(current, "optgroup" | "option"),
        "dd" | "dt" => matches!(current, "dd" | "dt"),
        "rt" | "rp" => matches!(current, "rt" | "rp"),
        "tbody" | "tfoot" => matches!(current, "thead" | "tbody"),
        "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "address" | "article" | "aside"
        | "blockquote" | "details" | "div" | "dl" | "fieldset" | "figcaption" | "figure"
        | "footer" | "form" | "header" | "hr" | "main" | "nav" | "ol" | "pre" | "section"
        | "table" | "ul" => current == "p",
        _ => false,
    }
}
impl TokenSink for InertParser {
    type Handle = ();
    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        let tree = &self.document.tree;
        let mut stack = self.stack.borrow_mut();
        let parent = |stack: &[dom_query::NodeId]| {
            stack
                .last()
                .map_or_else(|| self.document.root(), |id| tree.get_unchecked(id))
        };
        match token {
            Token::TagToken(tag) if tag.kind == TagKind::StartTag => {
                let attributes =
                    source_attributes(&std::mem::take(&mut *self.pending.borrow_mut()));
                let name = tag.name.as_ref();
                while stack.last().is_some_and(|id| {
                    tree.get_unchecked(id)
                        .node_name()
                        .is_some_and(|current| implies_close(name, &current))
                }) {
                    stack.pop();
                }
                let foreign = stack
                    .iter()
                    .any(|id| tree.get_unchecked(id).node_name().as_deref() == Some("svg"));
                let namespace = if foreign || name == "svg" {
                    ns!(svg)
                } else {
                    ns!(html)
                };
                let node = tree.create_node(dom_query::NodeData::Element(dom_query::Element::new(
                    QualName::new(None, namespace, tag.name.clone()),
                    attributes,
                    None,
                    false,
                )));
                parent(&stack).append_child(&node);
                if !(is_void(name) || foreign && tag.self_closing) {
                    stack.push(node);
                }
                return match name {
                    "script" | "style" | "xmp" | "textarea" => {
                        TokenSinkResult::RawData(RawKind::Rawtext)
                    }
                    "title" => TokenSinkResult::RawData(RawKind::Rcdata),
                    _ => TokenSinkResult::Continue,
                };
            }
            Token::TagToken(tag) => {
                self.pending.borrow_mut().clear();
                if let Some(index) = stack.iter().rposition(|id| {
                    tree.get_unchecked(id).node_name().as_deref() == Some(tag.name.as_ref())
                }) {
                    stack.truncate(index);
                } else if matches!(tag.name.as_ref(), "p" | "br") {
                    let node =
                        tree.create_node(dom_query::NodeData::Element(dom_query::Element::new(
                            QualName::new(None, ns!(html), tag.name),
                            vec![],
                            None,
                            false,
                        )));
                    parent(&stack).append_child(&node);
                }
            }
            Token::CharacterTokens(contents) => {
                let mut pending = self.pending.borrow_mut();
                let mut end = 0;
                let mut matched = true;
                let entity_end = if pending.starts_with('&') {
                    pending.find(';').map(|index| index + 1).filter(|end| {
                        dom_query::Document::fragment(
                            format!("<i>{}</i>", &pending[..*end]).as_str(),
                        )
                        .select("i")
                        .text()
                            == contents
                    })
                } else {
                    None
                };
                for expected in contents.chars() {
                    let Some(actual) = pending[end..].chars().next() else {
                        matched = false;
                        break;
                    };
                    end += actual.len_utf8();
                    if actual == '\r' {
                        if pending[end..].starts_with('\n') {
                            end += 1;
                        }
                        if expected != '\n' {
                            matched = false;
                            break;
                        }
                    } else if actual != expected {
                        matched = false;
                        break;
                    }
                }
                let contents = if let Some(entity_end) = entity_end {
                    pending.drain(..entity_end);
                    contents
                } else if matched {
                    pending.drain(..end).collect::<String>().into()
                } else {
                    pending.clear();
                    contents
                };
                drop(pending);
                let parent = parent(&stack);
                let previous = parent
                    .children()
                    .last()
                    .copied()
                    .filter(|node| node.is_text());
                if matches!(
                    parent.node_name().as_deref(),
                    Some("script" | "style" | "xmp" | "textarea")
                ) && let Some(previous) = previous
                {
                    previous.set_text(format!("{}{contents}", previous.text()));
                } else {
                    let node = tree.create_node(dom_query::NodeData::Text { contents });
                    parent.append_child(&node);
                }
            }
            Token::CommentToken(contents) => {
                self.pending.borrow_mut().clear();
                let node = tree.create_node(dom_query::NodeData::Comment { contents });
                parent(&stack).append_child(&node);
            }
            Token::NullCharacterToken => {
                self.pending.borrow_mut().clear();
                let node = tree.create_node(dom_query::NodeData::Text {
                    contents: "\0".into(),
                });
                parent(&stack).append_child(&node);
            }
            Token::DoctypeToken(_) => self.pending.borrow_mut().clear(),
            _ => {}
        }
        TokenSinkResult::Continue
    }
}
fn parse_inert(html: &str) -> dom_query::Document {
    let input = BufferQueue::default();
    let tokenizer = Tokenizer::new(
        InertParser {
            document: dom_query::Document::default(),
            stack: RefCell::new(vec![]),
            pending: RefCell::new(String::new()),
        },
        TokenizerOpts::default(),
    );
    let mut position = 0;
    while position < html.len() {
        let remaining = &html[position..];
        let length = if tokenizer.sink.pending.borrow().is_empty() && !remaining.starts_with('<') {
            remaining.find('<').unwrap_or(remaining.len())
        } else {
            remaining
                .chars()
                .next()
                .expect("remaining character")
                .len_utf8()
        };
        let chunk = &remaining[..length];
        tokenizer.sink.pending.borrow_mut().push_str(chunk);
        input.push_back(chunk.into());
        let _ = tokenizer.feed(&input);
        position += length;
    }
    tokenizer.end();
    tokenizer.sink.document
}
#[derive(Clone)]
pub struct WebDocument {
    pub document: dom_query::Document,
    pub url: String,
    pub document_uri: String,
    pub base_uri: String,
}
pub fn parse_web_document(html: &str, url: &str) -> WebDocument {
    let parsed = parse_inert(html);
    let document = if parsed
        .root()
        .first_element_child()
        .is_some_and(|node| node.node_name().as_deref() == Some("html"))
    {
        parsed
    } else {
        parse_inert(&format!("<html><head></head><body>{html}</body></html>"))
    };
    let html = document
        .root()
        .first_element_child()
        .expect("HTML container");
    let head = if let Some(head) = html
        .first_element_child()
        .filter(|node| node.node_name().as_deref() == Some("head"))
    {
        head
    } else {
        let id = document
            .tree
            .create_node(dom_query::NodeData::Element(dom_query::Element::new(
                QualName::new(None, ns!(html), "head".into()),
                vec![],
                None,
                false,
            )));
        html.prepend_child(&id);
        document.tree.get_unchecked(&id)
    };
    let body = if let Some(body) = head
        .next_element_sibling()
        .filter(|node| node.node_name().as_deref() == Some("body"))
    {
        body
    } else {
        let id = document
            .tree
            .create_node(dom_query::NodeData::Element(dom_query::Element::new(
                QualName::new(None, ns!(html), "body".into()),
                vec![],
                None,
                false,
            )));
        let body = document.tree.get_unchecked(&id);
        head.insert_after(&body);
        body
    };
    for node in html.children() {
        if node.id != head.id && node.id != body.id {
            body.append_child(&node);
        }
    }
    for element in body.element_children() {
        if !matches!(
            element.node_name().as_deref(),
            Some("base" | "link" | "meta" | "title" | "style" | "script" | "noscript" | "template")
        ) {
            break;
        }
        head.append_child(&element);
    }
    apply_web_document_url(document, url)
}
pub fn apply_web_document_url(document: dom_query::Document, url: &str) -> WebDocument {
    let href = document.select("base[href]").attr("href");
    let base_uri = document_base_uri(href.as_deref(), url);
    WebDocument {
        document,
        url: url.into(),
        document_uri: url.into(),
        base_uri,
    }
}
pub fn normalize_web_urls(root: &dom_query::Selection<'_>, document: &WebDocument) {
    for node in root.select("a[href], img[src]").nodes() {
        let is_anchor = node.node_name().as_deref() == Some("a");
        let attribute = if is_anchor { "href" } else { "src" };
        match normalize_web_url(
            is_anchor,
            &node.attr(attribute).unwrap_or_default(),
            &document.base_uri,
            &document.url,
        ) {
            NormalizedWebUrl::Preserve => {}
            NormalizedWebUrl::Set(value) => node.set_attr(attribute, &value),
            NormalizedWebUrl::UnwrapAnchor => {
                for child in node.children() {
                    node.insert_before(&child);
                }
                node.remove_from_parent();
            }
        }
    }
}
pub fn resolve_web_url(value: &str, base: &str) -> Option<Url> {
    Url::parse(value)
        .ok()
        .or_else(|| Url::parse(base).ok()?.join(value).ok())
}
pub fn document_base_uri(href: Option<&str>, document_url: &str) -> String {
    href.and_then(|href| resolve_web_url(href, document_url))
        .map_or_else(|| document_url.into(), |url| url.into())
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NormalizedWebUrl {
    Preserve,
    Set(String),
    UnwrapAnchor,
}
pub fn normalize_web_url(
    is_anchor: bool,
    value: &str,
    base_uri: &str,
    document_url: &str,
) -> NormalizedWebUrl {
    let destination = resolve_web_url(value, base_uri);
    if is_anchor
        && destination
            .as_ref()
            .is_some_and(|url| url.scheme() == "javascript")
    {
        return NormalizedWebUrl::UnwrapAnchor;
    }
    if value.starts_with('#') && base_uri == document_url {
        return NormalizedWebUrl::Preserve;
    }
    destination.map_or(NormalizedWebUrl::Preserve, |url| {
        NormalizedWebUrl::Set(url.into())
    })
}
/// Browsers nest no deeper; ordinary pages stay under 40 levels (`MAX_PAGE_DEPTH`).
pub const MAX_PAGE_DEPTH: usize = 512;

/// The document scaffolding every page carries does not nest content; the websearch DOM check
/// ignores the same elements so both crates measure one depth for one page. `tbody`, `tr`, and
/// `colgroup` are included because the parser inserts them implicitly around table rows and columns.
fn counts_toward_depth(name: &str) -> bool {
    !matches!(name, "html" | "head" | "body" | "tbody" | "tr" | "colgroup")
}

const DEFAULT_SCOPE: &[&str] = &[
    "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template",
];
const LIST_ITEM_SCOPE: &[&str] = &[
    "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template", "ol", "ul",
];
const BUTTON_SCOPE: &[&str] = &[
    "applet", "caption", "html", "table", "td", "th", "marquee", "object", "template", "button",
];
const TABLE_SCOPE: &[&str] = &["html", "table", "template"];
const TABLE_BODY_CONTEXT: &[&str] = &["tbody", "tfoot", "thead", "template", "html", "table"];

#[derive(Clone)]
struct OpenElement {
    name: String,
    foreign: bool,
}

impl OpenElement {
    /// Foreign elements nest even when their local name is table scaffolding or a document root.
    fn counts_toward_depth(&self) -> bool {
        self.foreign || counts_toward_depth(&self.name)
    }
}

struct DepthState {
    stack: Vec<OpenElement>,
    depth: usize,
}

impl DepthState {
    /// Pops the element at `len` and everything opened inside it.
    fn pop_to(&mut self, len: usize) {
        while self.stack.len() > len {
            let Some(element) = self.stack.pop() else {
                break;
            };
            if element.counts_toward_depth() {
                self.depth -= 1;
            }
        }
    }

    fn pop_one(&mut self) {
        let len = self.stack.len().saturating_sub(1);
        self.pop_to(len);
    }

    /// Closes the nearest target open in scope, as the HTML tree builder does for `<li><span>...<li>`.
    fn close_in_scope(&mut self, targets: &[&str], boundaries: &[&str]) {
        for index in (0..self.stack.len()).rev() {
            let name = self.stack[index].name.as_str();
            if targets.contains(&name) {
                self.pop_to(index);
                return;
            }
            if boundaries.contains(&name) {
                return;
            }
        }
    }

    /// Pops open elements until the top is one of the `boundaries` (or the stack is empty).
    fn clear_to(&mut self, boundaries: &[&str]) {
        while self
            .stack
            .last()
            .is_some_and(|element| !boundaries.contains(&element.name.as_str()))
        {
            self.pop_one();
        }
    }

    /// Whether a `table` is open in table scope, which the tree builder requires before it
    /// handles table-only tags; elsewhere those tags are ignored.
    fn has_table_in_scope(&self) -> bool {
        self.stack
            .iter()
            .rev()
            .find(|element| matches!(element.name.as_str(), "table" | "html" | "template"))
            .is_some_and(|element| element.name == "table")
    }
}

fn closes_p(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "center"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "listing"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "plaintext"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "ul"
            | "xmp"
    )
}

/// Table-only start tags the tree builder ignores unless a `table` is open in table scope.
fn is_table_context_tag(name: &str) -> bool {
    matches!(
        name,
        "caption" | "col" | "colgroup" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr"
    )
}

/// Applies the tree builder's implied end tags before opening `name`.
fn auto_close_for_start(name: &str, state: &mut DepthState) {
    if closes_p(name) {
        state.close_in_scope(&["p"], BUTTON_SCOPE);
    }
    match name {
        "li" => state.close_in_scope(&["li"], LIST_ITEM_SCOPE),
        "dd" | "dt" => state.close_in_scope(&["dd", "dt"], DEFAULT_SCOPE),
        "td" | "th" => state.close_in_scope(&["td", "th"], TABLE_SCOPE),
        "tr" => state.clear_to(TABLE_BODY_CONTEXT),
        "thead" | "tbody" | "tfoot" | "caption" | "colgroup" => {
            state.clear_to(&["table", "template", "html"])
        }
        "option"
            if state
                .stack
                .last()
                .is_some_and(|element| element.name == "option") =>
        {
            state.pop_one();
        }
        "optgroup" => {
            if state
                .stack
                .last()
                .is_some_and(|element| element.name == "option")
            {
                state.pop_one();
            }
            if state
                .stack
                .last()
                .is_some_and(|element| element.name == "optgroup")
            {
                state.pop_one();
            }
        }
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
            if state.stack.last().is_some_and(|element| {
                matches!(
                    element.name.as_str(),
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                )
            }) =>
        {
            state.pop_one();
        }
        _ => {}
    }
    while state
        .stack
        .last()
        .is_some_and(|element| implies_close(name, &element.name))
    {
        state.pop_one();
    }
}

/// SVG/MathML integration points whose children are parsed as HTML again.
fn is_integration_point(element: &OpenElement) -> bool {
    element.foreign
        && matches!(
            element.name.as_str(),
            "foreignobject"
                | "desc"
                | "title"
                | "mi"
                | "mo"
                | "mn"
                | "ms"
                | "mtext"
                | "annotation-xml"
        )
}

fn starts_foreign_content(stack: &[OpenElement], name: &str) -> bool {
    let parent_foreign = stack
        .last()
        .is_some_and(|parent| parent.foreign && !is_integration_point(parent));
    parent_foreign || matches!(name, "svg" | "math")
}

/// Counts open elements the way the inert parser stacks them, without building a document.
struct DepthSink {
    stack: RefCell<DepthState>,
    too_deep: Cell<bool>,
}
impl TokenSink for DepthSink {
    type Handle = ();
    fn process_token(&self, token: Token, _line: u64) -> TokenSinkResult<()> {
        if self.too_deep.get() {
            // The verdict is already settled; scanning the rest of a multi-megabyte run would
            // only spend CPU proportional to the remaining tokens times the open stack.
            return TokenSinkResult::Continue;
        }
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        let name = tag.name.as_ref();
        let mut state = self.stack.borrow_mut();
        if tag.kind == TagKind::StartTag {
            let foreign = starts_foreign_content(&state.stack, name);
            if !foreign {
                if is_table_context_tag(name) && !state.has_table_in_scope() {
                    drop(state);
                    return TokenSinkResult::Continue;
                }
                // The tree builder ignores repeated html/head/body start tags; letting them
                // stack would let one uncounted element repeat without bound.
                if matches!(name, "html" | "head" | "body")
                    && state
                        .stack
                        .iter()
                        .any(|open| !open.foreign && open.name == name)
                {
                    drop(state);
                    return TokenSinkResult::Continue;
                }
                auto_close_for_start(name, &mut state);
            }
            let void = is_void(name) && !foreign;
            let self_closed = foreign && tag.self_closing;
            let counted = foreign || counts_toward_depth(name);
            if (void || self_closed) && counted && state.depth + 1 > MAX_PAGE_DEPTH {
                // A leaf still sits one level below its parent in the document tree.
                self.too_deep.set(true);
            }
            if !void && !self_closed {
                state.stack.push(OpenElement {
                    name: name.to_owned(),
                    foreign,
                });
                if counted {
                    state.depth += 1;
                    if state.depth > MAX_PAGE_DEPTH {
                        self.too_deep.set(true);
                    }
                }
            }
            drop(state);
            if foreign {
                // Foreign elements keep the tokenizer in the data state; only HTML elements
                // switch it to raw text.
                return TokenSinkResult::Continue;
            }
            return match name {
                "script" => TokenSinkResult::RawData(RawKind::ScriptData),
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => {
                    TokenSinkResult::RawData(RawKind::Rawtext)
                }
                "textarea" | "title" => TokenSinkResult::RawData(RawKind::Rcdata),
                "plaintext" => TokenSinkResult::Plaintext,
                _ => TokenSinkResult::Continue,
            };
        }
        if let Some(index) = state
            .stack
            .iter()
            .rposition(|open| open.name.as_str() == name)
        {
            state.pop_to(index);
        }
        TokenSinkResult::Continue
    }
}

/// `checkPageDepth`: refuses a page nested deeper than the limit before a document is built from it.
pub fn check_page_depth(html: &str) -> Result<(), String> {
    let input = BufferQueue::default();
    let tokenizer = Tokenizer::new(
        DepthSink {
            stack: RefCell::new(DepthState {
                stack: Vec::new(),
                depth: 0,
            }),
            too_deep: Cell::new(false),
        },
        TokenizerOpts::default(),
    );
    input.push_back(html.into());
    let _ = tokenizer.feed(&input);
    tokenizer.end();
    if tokenizer.sink.too_deep.get() {
        return Err(format!(
            "Page is nested deeper than {MAX_PAGE_DEPTH} levels"
        ));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_attribute_case_and_duplicates_are_distinct() {
        let web = parse_web_document(
            "<img SRC='a.png' src='b&amp;.png' src='ignored'>",
            "https://example.test/",
        );
        assert_eq!(
            web.document.select("img").attr("SRC").as_deref(),
            Some("a.png")
        );
        assert_eq!(
            web.document.select("img").attr("src").as_deref(),
            Some("b&.png")
        );
    }
    #[test]
    fn source_text_preserves_carriage_returns() {
        let web = parse_web_document("<p>a\r\nb\rc</p>", "https://example.test/");
        assert_eq!(web.document.select("p").text().as_ref(), "a\r\nb\rc");
        let web = parse_web_document("<p>a&amp;\r\nb</p>", "https://example.test/");
        assert_eq!(web.document.select("p").text().as_ref(), "a&\r\nb");
    }
    #[test]
    fn inert_textarea_keeps_literal_entity_text() {
        let web = parse_web_document(
            "<textarea>&amp;<b>raw</b></textarea>",
            "https://example.test/",
        );
        assert_eq!(
            web.document.select("textarea").text().as_ref(),
            "&amp;<b>raw</b>"
        );
    }
    #[test]
    fn inert_stack_parser_does_not_reconstruct_misnested_formatting() {
        let web = parse_web_document("<b>first<i>second</b>third</i>", "https://example.test/");
        assert_eq!(
            web.document.select("body").inner_html().as_ref(),
            "<b>first<i>second</i></b>third"
        );
    }
    #[test]
    fn malformed_table_rows_keep_cell_content_and_close_rows() {
        let web = parse_web_document(
            "<table><tr><td>one<tr><td>two</table>",
            "https://example.test/",
        );
        assert_eq!(web.document.select("table").text().as_ref(), "onetwo");
        assert_eq!(web.document.select("td").nodes().len(), 2);
    }
    #[test]
    fn inert_stack_parser_relocates_only_leading_metadata() {
        let web = parse_web_document(
            "<title>Leading</title><p>body</p><title>Trailing</title>",
            "https://example.test/",
        );
        assert_eq!(web.document.select("head title").text().as_ref(), "Leading");
        assert_eq!(
            web.document.select("body title").text().as_ref(),
            "Trailing"
        );
    }
    #[test]
    fn cloned_document_retains_reapplied_identity_and_first_base() {
        let source = parse_web_document(
            "<base href='../assets/'><base href='https://ignored.test/'><p>Article</p>",
            "https://example.test/posts/final",
        );
        let clone = apply_web_document_url(source.document.clone(), &source.url);
        assert_eq!(clone.url, "https://example.test/posts/final");
        assert_eq!(clone.document_uri, clone.url);
        assert_eq!(clone.base_uri, "https://example.test/assets/");
    }
    #[test]
    fn malformed_first_base_does_not_use_second() {
        let document = parse_web_document(
            "<base href='http://['><base href='https://ignored.test/'><p>Article</p>",
            "https://example.test/posts/final",
        );
        assert_eq!(document.base_uri, document.url);
    }
    #[test]
    fn script_anchor_unwrap_preserves_nested_inline_nodes() {
        let document = parse_web_document(
            "<a href=' JaVaScRiPt:alert(1)'><strong>Nested</strong> text</a>",
            "https://example.test/posts/final",
        );
        normalize_web_urls(&document.document.select("body"), &document);
        assert!(document.document.select("a").nodes().is_empty());
        assert_eq!(document.document.select("strong").text().as_ref(), "Nested");
        assert_eq!(
            document.document.select("body").text().as_ref(),
            "Nested text"
        );
    }
    #[test]
    fn special_and_malformed_destinations_are_preserved() {
        for destination in [
            "mailto:reader@example.test",
            "tel:+12025550123",
            "data:image/png;base64,AA==",
            "http://[",
        ] {
            let document = parse_web_document(
                &format!("<a href='{destination}'>Link</a><img src='{destination}'>"),
                "https://example.test/posts/final",
            );
            normalize_web_urls(&document.document.select("body"), &document);
            assert_eq!(
                document.document.select("a").attr("href").as_deref(),
                Some(destination)
            );
            assert_eq!(
                document.document.select("img").attr("src").as_deref(),
                Some(destination)
            );
        }
    }
    #[test]
    fn consecutive_documents_keep_relative_url_state_isolated() {
        let first = parse_web_document("<a href='child'>link</a>", "https://previous.test/first/");
        let second = parse_web_document(
            "<a href='child'>link</a>",
            "https://example.test/posts/final",
        );
        normalize_web_urls(&first.document.select("body"), &first);
        normalize_web_urls(&second.document.select("body"), &second);
        assert_eq!(
            first.document.select("a").attr("href").as_deref(),
            Some("https://previous.test/first/child")
        );
        assert_eq!(
            second.document.select("a").attr("href").as_deref(),
            Some("https://example.test/posts/child")
        );
    }
    #[test]
    fn base_href_resolves_relative_and_invalid_href_uses_document_url() {
        assert_eq!(
            document_base_uri(Some("../assets/"), "https://example.com/posts/a"),
            "https://example.com/assets/"
        );
        assert_eq!(
            document_base_uri(Some("http://["), "https://example.com/a"),
            "https://example.com/a"
        );
    }
    #[test]
    fn fragments_stay_relative_only_without_base_override() {
        assert_eq!(
            normalize_web_url(
                true,
                "#section",
                "https://example.com/a",
                "https://example.com/a"
            ),
            NormalizedWebUrl::Preserve
        );
        assert_eq!(
            normalize_web_url(
                true,
                "#section",
                "https://example.com/base/",
                "https://example.com/a"
            ),
            NormalizedWebUrl::Set("https://example.com/base/#section".into())
        );
    }
    #[test]
    fn javascript_anchors_are_unwrapped_but_image_sources_are_normalized() {
        assert_eq!(
            normalize_web_url(
                true,
                "javascript:alert(1)",
                "https://example.com/",
                "https://example.com/"
            ),
            NormalizedWebUrl::UnwrapAnchor
        );
        assert_eq!(
            normalize_web_url(
                false,
                "image.png",
                "https://example.com/",
                "https://example.com/"
            ),
            NormalizedWebUrl::Set("https://example.com/image.png".into())
        );
    }
    #[test]
    fn refuses_a_page_nested_deeper_than_the_limit_and_reads_one_at_the_limit() {
        let nested = |levels: usize| {
            format!(
                "{}<p>Article</p>{}",
                "<div>".repeat(levels),
                "</div>".repeat(levels)
            )
        };
        let stacked =
            |levels: usize| format!("{}{}", "<div>".repeat(levels), "</div>".repeat(levels));
        assert!(check_page_depth(&stacked(MAX_PAGE_DEPTH - 1)).is_ok());
        assert!(check_page_depth(&stacked(MAX_PAGE_DEPTH)).is_ok());
        assert_eq!(
            check_page_depth(&stacked(MAX_PAGE_DEPTH + 1)),
            Err("Page is nested deeper than 512 levels".into())
        );
        assert!(check_page_depth(&nested(MAX_PAGE_DEPTH - 1)).is_ok());
        assert_eq!(
            check_page_depth(&nested(MAX_PAGE_DEPTH)),
            Err("Page is nested deeper than 512 levels".into())
        );
        // Void elements, implied closes, raw text, and self-closing foreign elements do not nest.
        assert!(check_page_depth("<ul><li>a<li>b<li>c</ul><br><img src=x>").is_ok());
        assert!(check_page_depth(&"<br>".repeat(MAX_PAGE_DEPTH + 1)).is_ok());
        assert!(
            check_page_depth(&format!(
                "<ul>{}</ul>",
                "<li><span>x".repeat(MAX_PAGE_DEPTH + 1)
            ))
            .is_ok()
        );
        assert!(
            check_page_depth(&format!(
                "<script>{}</script>",
                "<div>".repeat(MAX_PAGE_DEPTH + 1)
            ))
            .is_ok()
        );
        for raw in ["iframe", "noembed", "noframes", "plaintext"] {
            assert!(
                check_page_depth(&format!(
                    "<{raw}>{}</{raw}>",
                    "<div>".repeat(MAX_PAGE_DEPTH + 1)
                ))
                .is_ok(),
                "{raw} content is raw text"
            );
        }
        let svg = format!("<svg>{}</svg>", "<path/>".repeat(MAX_PAGE_DEPTH + 100));
        assert!(check_page_depth(&svg).is_ok());
        assert!(
            check_page_depth(&format!("<svg>{}</svg>", "<g>".repeat(MAX_PAGE_DEPTH + 1))).is_err()
        );
    }
    #[test]
    fn foreign_self_closing_raw_text_elements_do_not_hide_nested_content() {
        let stacked =
            |levels: usize| format!("{}{}", "<div>".repeat(levels), "</div>".repeat(levels));
        for raw in ["title", "style", "script", "textarea"] {
            assert_eq!(
                check_page_depth(&format!(
                    "<svg><{raw}/></svg>{}",
                    stacked(MAX_PAGE_DEPTH + 1)
                )),
                Err("Page is nested deeper than 512 levels".into()),
                "a self-closing foreign <{raw}/> must not swallow the rest of the page"
            );
            assert!(
                check_page_depth(&format!("<svg><{raw}/></svg>{}", stacked(MAX_PAGE_DEPTH)))
                    .is_ok()
            );
        }
    }
    #[test]
    fn table_tags_outside_a_table_do_not_discard_open_ancestors() {
        for (open, close) in [("", ""), ("<html><body>", "</body></html>")] {
            for tag in ["tr", "thead", "tbody", "tfoot", "caption", "colgroup"] {
                let page = format!(
                    "{open}{}<{tag}>{}{}{close}",
                    "<div>".repeat(400),
                    "<div>".repeat(400),
                    "</div>".repeat(800),
                );
                assert_eq!(
                    check_page_depth(&page),
                    Err("Page is nested deeper than 512 levels".into()),
                    "a stray <{tag}> outside a table must not reset the depth"
                );
            }
        }
        assert!(
            check_page_depth(&format!("{}<td><th><col>", "<div>".repeat(MAX_PAGE_DEPTH))).is_ok()
        );
        assert!(
            check_page_depth(&format!(
                "<table><tr><td>{}</td></tr></table>",
                "<div>".repeat(MAX_PAGE_DEPTH - 2)
            ))
            .is_ok()
        );
        assert!(
            check_page_depth(&format!(
                "<table><tr><td>{}</td></tr></table>",
                "<div>".repeat(MAX_PAGE_DEPTH - 1)
            ))
            .is_err()
        );
    }
    #[test]
    fn repeated_scaffolding_and_deep_runs_stay_bounded() {
        assert_eq!(
            check_page_depth(&"<div>".repeat(500_000)),
            Err("Page is nested deeper than 512 levels".into())
        );
        for open in ["<html>", "<head>", "<body>"] {
            let page = format!("{}<div>Article</div>", open.repeat(100_000));
            assert!(
                check_page_depth(&page).is_ok(),
                "repeated {open} does not nest"
            );
        }
        let stray_end = format!("{}{}", "<html>".repeat(100_000), "</x>".repeat(100_000));
        assert!(check_page_depth(&stray_end).is_ok());
    }
    #[test]
    fn foreign_table_names_nest_toward_the_depth_limit() {
        let nested = format!("<svg>{}<tr>", "<g>".repeat(MAX_PAGE_DEPTH - 1));
        assert_eq!(
            check_page_depth(&nested),
            Err("Page is nested deeper than 512 levels".into())
        );
        assert!(
            check_page_depth(&format!("<svg>{}<tr>", "<g>".repeat(MAX_PAGE_DEPTH - 2))).is_ok()
        );
    }
    #[test]
    fn script_plaintext_and_textarea_use_their_html5_tokenizer_states() {
        let escaped_script = format!(
            "<script><!-- <script></script> -->{}</script>",
            "<div>".repeat(MAX_PAGE_DEPTH + 1)
        );
        assert!(check_page_depth(&escaped_script).is_ok());
        let plaintext = format!(
            "<plaintext></plaintext>{}",
            "<div>".repeat(MAX_PAGE_DEPTH + 1)
        );
        assert!(check_page_depth(&plaintext).is_ok());
        let textarea = format!(
            "<textarea><div>{}</div></textarea>",
            "<div>".repeat(MAX_PAGE_DEPTH + 1)
        );
        assert!(check_page_depth(&textarea).is_ok());
    }
}
