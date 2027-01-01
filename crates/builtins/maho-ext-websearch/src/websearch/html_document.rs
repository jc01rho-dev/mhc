//! Port of senpi `websearch/websearch/html-document.ts` and `html-document.lazy.ts` (pin 903b8336).
//!
//! Upstream parses with linkedom behind a lazy import so CLI startup does not load the parser. The
//! native build links dom_query statically and parses only when a keyless engine returns a page, so
//! the lazy boundary has no separate module here.
pub use dom_query::Document;

/// Browsers nest no deeper; result pages stay well under 40 levels (`MAX_PAGE_DEPTH`).
pub const MAX_PAGE_DEPTH: usize = 512;

/// `parseHtmlDocument`.
pub fn parse_html_document(html: &str) -> Document {
    Document::from(html)
}

/// `checkPageDepth`: refuses a page nested deeper than the limit before a document is read for results.
/// The walk is iterative and counts every content element below the document scaffolding
/// (`html`/`head`/`body` and the table wrappers `tbody`/`tr`/`colgroup` the parser inserts
/// implicitly), the same open-element stack the webfetch tokenizer check measures, so one page
/// has one depth in both crates. Foreign elements (`svg`/`math` content) nest even when their
/// local name matches scaffolding, so they always count toward the depth.
pub fn check_document_depth(document: &Document) -> Result<(), String> {
    let mut stack = vec![(document.root(), 0usize, false)];
    while let Some((node, depth, foreign_context)) = stack.pop() {
        for child in node.element_children() {
            let name = child.node_name();
            let name = name.as_deref().unwrap_or_default();
            let foreign = foreign_context || matches!(name, "svg" | "math");
            let counted =
                foreign || !matches!(name, "html" | "head" | "body" | "tbody" | "tr" | "colgroup");
            let child_depth = depth + usize::from(counted);
            if child_depth > MAX_PAGE_DEPTH {
                return Err(format!(
                    "Page is nested deeper than {MAX_PAGE_DEPTH} levels"
                ));
            }
            let children_foreign = foreign && !is_integration_point(name);
            stack.push((child, child_depth, children_foreign));
        }
    }
    Ok(())
}

/// SVG/MathML integration points whose children are parsed as HTML again.
fn is_integration_point(name: &str) -> bool {
    matches!(
        name,
        "foreignobject" | "desc" | "title" | "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
    )
}

/// `checkPageDepth` over raw HTML; the webfetch tokenizer check refuses an over-deep page before
/// any document is built from it.
pub fn check_page_depth(html: &str) -> Result<(), String> {
    maho_ext_webfetch::webfetch::parse_web_document::check_page_depth(html)
}

/// `element.closest(selector)`: the node itself or its nearest matching ancestor.
pub fn closest<'a>(
    node: &dom_query::NodeRef<'a>,
    selector: &str,
) -> Option<dom_query::NodeRef<'a>> {
    if node.is(selector) {
        return Some(*node);
    }
    node.ancestors_it(None)
        .find(|ancestor| ancestor.is(selector))
}

/// `element.querySelector(selector)`: the first matching descendant.
pub fn query_selector<'a>(
    node: &dom_query::NodeRef<'a>,
    selector: &str,
) -> Option<dom_query::NodeRef<'a>> {
    dom_query::Selection::from(*node)
        .select(selector)
        .nodes()
        .first()
        .copied()
}

/// `element.textContent` as a string.
pub fn text_content(node: Option<&dom_query::NodeRef<'_>>) -> Option<String> {
    node.map(|node| node.text().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_results_page_for_selector_queries() {
        let document = parse_html_document(
            r#"<html><body><ul class="r"><li><a class="t" href="https://a.example/">A</a></li></ul></body></html>"#,
        );
        let link = document.select("ul.r > li a.t");
        assert_eq!(link.length(), 1);
        assert_eq!(link.attr("href").as_deref(), Some("https://a.example/"));
        assert_eq!(&*link.text(), "A");
    }

    #[test]
    fn closest_and_query_selector_walk_the_tree() {
        let document = parse_html_document(
            r#"<div class="c"><a href="/x"><h3>T</h3></a><p class="s">S</p></div>"#,
        );
        let heading = document.select("a h3").nodes()[0];
        let anchor = closest(&heading, "a").unwrap();
        assert_eq!(anchor.attr("href").as_deref(), Some("/x"));
        let container = closest(&heading, ".c").unwrap();
        assert_eq!(
            text_content(query_selector(&container, "p.s").as_ref()).as_deref(),
            Some("S")
        );
        assert!(closest(&heading, "section").is_none());
    }

    #[test]
    fn refuses_a_page_nested_deeper_than_the_limit() {
        let stacked =
            |levels: usize| format!("{}{}", "<div>".repeat(levels), "</div>".repeat(levels));
        let nested = |levels: usize| {
            format!(
                "{}<p>Article</p>{}",
                "<div>".repeat(levels),
                "</div>".repeat(levels)
            )
        };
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
        assert!(check_page_depth("<ul><li>a<li>b<li>c</ul><br><img src=x>").is_ok());
    }

    #[test]
    fn foreign_table_names_nest_for_both_depth_checks() {
        let nested = |levels: usize| format!("<svg>{}</svg>", "<tr>".repeat(levels));
        assert!(check_page_depth(&nested(MAX_PAGE_DEPTH - 1)).is_ok());
        assert_eq!(
            check_page_depth(&nested(MAX_PAGE_DEPTH)),
            Err("Page is nested deeper than 512 levels".into())
        );
        let document = parse_html_document(&nested(MAX_PAGE_DEPTH));
        assert_eq!(
            check_document_depth(&document),
            Err("Page is nested deeper than 512 levels".into())
        );
        let document = parse_html_document(&nested(MAX_PAGE_DEPTH - 1));
        assert!(check_document_depth(&document).is_ok());
    }
}
