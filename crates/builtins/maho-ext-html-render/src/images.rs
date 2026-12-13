//! Local-image preparation, mirroring the desktop's apps/server/src/htmlRender/HtmlRender.ts
//! (upstream t3code #15968): absolute-path images are inlined as data URIs only after a magic-byte/SVG-root
//! check, so a renamed secret is refused, and the page stays within the size caps.
use crate::image_references::{IMAGE_MIME_TYPES, find_local_images};
use base64::Engine;
use std::collections::HashMap;

const MIB: u64 = 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 10 * MIB;
const MAX_PAGE_BYTES: u64 = 25 * MIB;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HtmlRenderImagesError {
    NotFound(Vec<String>),
    ImageTooLarge { path: String, size_bytes: u64 },
    PageTooLarge { size_bytes: u64 },
}

impl std::fmt::Display for HtmlRenderImagesError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(paths) => write!(
                formatter,
                "These local images could not be read: {}. Use absolute paths to existing image files, or remove them.",
                paths.join(", ")
            ),
            Self::ImageTooLarge { path, size_bytes } => {
                write!(
                    formatter,
                    "{path} is {:.1} MiB; each local image must be at most 10 MiB.",
                    *size_bytes as f64 / MIB as f64
                )
            }
            Self::PageTooLarge { size_bytes } => write!(
                formatter,
                "With its images inlined the page is {:.1} MiB; the limit is 25 MiB. Use smaller images.",
                *size_bytes as f64 / MIB as f64
            ),
        }
    }
}

impl std::error::Error for HtmlRenderImagesError {}

fn file_path_for(reference: &str) -> String {
    let mut bytes = reference.bytes();
    let drive =
        bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic()) && bytes.next() == Some(b':');
    if drive {
        reference.replace("\\\\", "\\")
    } else {
        reference.to_owned()
    }
}

fn data_uri_prefix(path: &str) -> String {
    let extension = path
        .rsplit_once('.')
        .map_or(path, |(_, extension)| extension)
        .to_lowercase();
    let mime = IMAGE_MIME_TYPES
        .iter()
        .find(|(key, _)| *key == extension)
        .map_or("application/octet-stream", |(_, mime)| *mime);
    format!("data:{mime};base64,")
}

fn latin1(bytes: &[u8], start: usize, end: usize) -> String {
    bytes
        .get(start..end.min(bytes.len()))
        .unwrap_or(&[])
        .iter()
        .map(|byte| char::from(*byte))
        .collect()
}

fn after(text: &[char], token: &str, from: usize) -> Option<usize> {
    let token = token.chars().collect::<Vec<_>>();
    (from..text.len())
        .find(|at| text[*at..].starts_with(&token))
        .map(|at| at + token.len())
}

fn starts_with_at(text: &[char], at: usize, token: &str) -> bool {
    text.get(at..).is_some_and(|rest| {
        token.chars().zip(rest).all(|(left, right)| left == *right)
            && rest.len() >= token.chars().count()
    })
}

fn after_doctype(text: &[char], from: usize) -> Option<usize> {
    let mut in_subset = false;
    let mut at = Some(from);
    while let Some(index) = at.filter(|index| *index < text.len()) {
        let char = text[index];
        if char == '"' || char == '\'' {
            at = after(text, &char.to_string(), index + 1);
        } else if in_subset && starts_with_at(text, index, "<!--") {
            at = after(text, "-->", index + 4);
        } else if in_subset && starts_with_at(text, index, "<?") {
            at = after(text, "?>", index + 2);
        } else if char == '>' && !in_subset {
            return Some(index + 1);
        } else {
            if char == '[' {
                in_subset = true;
            } else if char == ']' {
                in_subset = false;
            }
            at = Some(index + 1);
        }
    }
    None
}

fn has_svg_root(text: &[char]) -> bool {
    let mut at = Some(0);
    while let Some(mut index) = at {
        while text.get(index).is_some_and(|char| char.is_whitespace()) {
            index += 1;
        }
        if starts_with_at(text, index, "<?") {
            at = after(text, "?>", index + 2);
        } else if starts_with_at(text, index, "<!--") {
            at = after(text, "-->", index + 4);
        } else if text
            .get(index..index + 9)
            .is_some_and(|head| head.iter().collect::<String>().to_lowercase() == "<!doctype")
        {
            at = after_doctype(text, index + 9);
        } else {
            let head = text.get(index..(index + 5).min(text.len())).unwrap_or(&[]);
            return head.len() == 5
                && head[..4] == ['<', 's', 'v', 'g']
                && matches!(head[4], ' ' | '\t' | '\r' | '\n' | '/' | '>');
        }
    }
    false
}

/// Whether file bytes are an image, whatever the file is named.
fn is_image_bytes(bytes: &[u8]) -> bool {
    let head = latin1(bytes, 0, 12);
    let tail = |start: usize, end: usize| {
        head.chars()
            .skip(start)
            .take(end - start)
            .collect::<String>()
    };
    if head.starts_with("\u{89}PNG")
        || head.starts_with("\u{ff}\u{d8}\u{ff}")
        || head.starts_with("GIF8")
        || head.starts_with("\0\0\u{1}\0")
        || (head.starts_with("BM") && tail(6, 10) == "\0\0\0\0")
        || (head.starts_with("RIFF") && tail(8, 12) == "WEBP")
        || ["ftypavif", "ftypavis", "ftypmif1"].contains(&tail(4, 12).as_str())
    {
        return true;
    }
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)])
        .chars()
        .collect::<Vec<_>>();
    has_svg_root(&text)
}

/// Replaces every local image reference with a data URI. Returns the page and the paths that were left as
/// written (unreadable, not a file, or not an image); oversized images fail.
pub async fn inline_local_images(
    html: &str,
) -> Result<(String, Vec<String>), HtmlRenderImagesError> {
    inline_local_images_with(html, MAX_IMAGE_BYTES).await
}

/// Reads at most `max_bytes + 1` bytes from `file`, the size check and the read sharing one open file: an image
/// that grows after the size check cannot make the read unbounded (senpi#2840).
async fn read_through_file(file: &mut tokio::fs::File, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).await?;
    Ok(bytes)
}

/// [`inline_local_images`] with the cap handed in, so a test can serve an image through a counting
/// descriptor and see where the read stops (senpi#2840).
async fn inline_local_images_with(
    html: &str,
    max_image_bytes: u64,
) -> Result<(String, Vec<String>), HtmlRenderImagesError> {
    let references = find_local_images(html);
    let mut unique = Vec::<String>::new();
    for reference in &references {
        if !unique.contains(&reference.path) {
            unique.push(reference.path.clone());
        }
    }
    let mut images = HashMap::<String, Vec<u8>>::new();
    let mut read_bytes = 0u64;
    for path in &unique {
        let resolved = file_path_for(path);
        // A path that is a FIFO, socket or device would block `open` until a writer appears, forever for a page
        // render nobody cancels: the type is judged before the descriptor exists (senpi#2840 review).
        if !tokio::fs::metadata(&resolved)
            .await
            .is_ok_and(|info| info.is_file())
        {
            continue;
        }
        let Ok(mut file) = tokio::fs::File::open(&resolved).await else {
            continue;
        };
        // The path may have been replaced between the check and the open, so the descriptor itself must still be a
        // regular file before anything is read through it.
        if !file.metadata().await.is_ok_and(|info| info.is_file()) {
            continue;
        }
        let Ok(bytes) = read_through_file(&mut file, max_image_bytes).await else {
            continue;
        };
        if bytes.len() as u64 > max_image_bytes {
            return Err(HtmlRenderImagesError::ImageTooLarge {
                path: path.clone(),
                size_bytes: bytes.len() as u64,
            });
        }
        if !is_image_bytes(&bytes) {
            continue;
        }
        read_bytes += (bytes.len() as u64).div_ceil(3) * 4;
        if read_bytes > MAX_PAGE_BYTES {
            return Err(HtmlRenderImagesError::PageTooLarge {
                size_bytes: read_bytes,
            });
        }
        images.insert(path.clone(), bytes);
    }
    let mut inlined = String::with_capacity(html.len());
    let mut cursor = 0;
    for reference in &references {
        let Some(bytes) = images.get(&reference.path) else {
            continue;
        };
        inlined.push_str(&html[cursor..reference.start]);
        inlined.push_str(&data_uri_prefix(&reference.path));
        inlined.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
        cursor = reference.end;
    }
    inlined.push_str(&html[cursor..]);
    if inlined.len() as u64 > MAX_PAGE_BYTES {
        return Err(HtmlRenderImagesError::PageTooLarge {
            size_bytes: inlined.len() as u64,
        });
    }
    let missing = unique
        .into_iter()
        .filter(|path| !images.contains_key(path))
        .collect();
    Ok((inlined, missing))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    // senpi#2840: the size check and the image read are one step on one open file, so an image that is already
    // past the cap when it is opened is refused after at most cap + 1 bytes, never read whole first.
    #[tokio::test]
    async fn an_image_past_the_cap_is_refused_after_cap_plus_one_byte() {
        let dir = tempfile::tempdir().expect("tempdir");
        let grew = dir.path().join("grew.png");
        let cap = 1024u64;
        let mut bytes = PNG.to_vec();
        bytes.extend(std::iter::repeat_n(1u8, cap as usize));
        std::fs::write(&grew, &bytes).expect("grew");

        let error = inline_local_images_with(&format!(r#"<img src="{}">"#, grew.display()), cap)
            .await
            .expect_err("over the cap");

        assert_eq!(
            error,
            HtmlRenderImagesError::ImageTooLarge {
                path: grew.display().to_string(),
                size_bytes: cap + 1,
            }
        );
    }

    /// senpi#2840 review: `open` on a FIFO blocks until a writer appears. The type check must run first, so a page
    /// naming a pipe is answered at once instead of parking the render. Bounded, so a regression fails here rather
    /// than hanging the suite.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_pipe_is_skipped_without_opening_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pipe = dir.path().join("slow.png");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .expect("mkfifo");
        assert!(
            made.success(),
            "mkfifo must succeed for this test to mean anything"
        );
        let html = format!(r#"<img src="{}">"#, pipe.display());

        let (out, missing) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            inline_local_images(&html),
        )
        .await
        .expect("a pipe is judged by its type, never opened")
        .expect("inlined");

        assert_eq!(out, html, "the pipe keeps its path");
        assert_eq!(missing, vec![pipe.display().to_string()]);
    }

    #[tokio::test]
    async fn absolute_png_is_inlined_and_a_renamed_secret_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let png = dir.path().join("shot.png");
        let secret = dir.path().join("secret.png");
        std::fs::write(&png, PNG).expect("png");
        std::fs::write(&secret, b"password=hunter2").expect("secret");
        let html = format!(
            r#"<img src="{}"><img src="{}"><img src="/no/such.png">"#,
            png.display(),
            secret.display()
        );
        let (out, missing) = inline_local_images(&html).await.expect("inlined");
        assert!(out.contains("src=\"data:image/png;base64,"));
        assert!(
            out.contains(&secret.display().to_string()),
            "a non-image keeps its path"
        );
        assert_eq!(
            missing,
            vec![secret.display().to_string(), "/no/such.png".to_owned()]
        );
    }

    #[test]
    fn svg_roots_are_found_after_prolog_comments_and_doctype() {
        assert!(is_image_bytes(b"<?xml version=\"1.0\"?><!-- c --><!DOCTYPE svg [<!ENTITY a \">\">]><svg xmlns=\"x\"/>"));
        assert!(!is_image_bytes(b"<html><svg></svg></html>"));
    }

    #[test]
    fn local_image_references_cover_quotes_and_url_functions() {
        let found = find_local_images(
            r#"<img src="/a/b.PNG"><style>body{background:url( /c/d.svg )}</style> "//cdn/x.png""#,
        );
        assert_eq!(
            found
                .iter()
                .map(|reference| reference.path.as_str())
                .collect::<Vec<_>>(),
            vec!["/a/b.PNG", "/c/d.svg"]
        );
    }

    #[tokio::test]
    async fn only_a_loading_context_loads_a_local_image_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let chart = dir.path().join("chart.png");
        let other = dir.path().join("other.png");
        let missing = dir.path().join("missing.png");
        std::fs::write(&chart, PNG).expect("chart");
        std::fs::write(&other, PNG).expect("other");
        let chart_s = chart.display().to_string();
        let other_s = other.display().to_string();
        let missing_s = missing.display().to_string();
        let data_uri = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG)
        );

        let shown = inline_local_images(&format!(r#"<!--><img src="{chart_s}">"#))
            .await
            .expect("empty comment");
        assert_eq!(
            shown,
            (
                format!(r#"<!--><img src="{data_uri}">"#),
                Vec::<String>::new()
            )
        );
        let broken = inline_local_images(&format!(r#"<!---><img src="{missing_s}">"#))
            .await
            .expect("dash empty comment");
        assert_eq!(broken.1, vec![missing_s.clone()]);

        let apostrophe =
            format!(r#"<p title=don't>Saved to "{missing_s}".</p><img alt=it's src="{chart_s}">"#);
        let (inlined, unread) = inline_local_images(&apostrophe).await.expect("apostrophe");
        assert!(unread.is_empty());
        assert_eq!(inlined, apostrophe.replacen(&chart_s, &data_uri, 1));

        let ignored_missing =
            inline_local_images(&format!(r#"<img src="{chart_s}" SRC="{missing_s}">"#))
                .await
                .expect("dup attr 1");
        assert_eq!(
            ignored_missing,
            (
                format!(r#"<img src="{data_uri}" SRC="{missing_s}">"#),
                Vec::<String>::new()
            )
        );
        let first_missing =
            inline_local_images(&format!(r#"<img src="{missing_s}" src="{chart_s}">"#))
                .await
                .expect("dup attr 2");
        assert_eq!(
            first_missing,
            (
                format!(r#"<img src="{missing_s}" src="{chart_s}">"#),
                vec![missing_s.clone()]
            )
        );

        for non_loading in [
            format!(r#"<img alt="{missing_s}">"#),
            format!(r#"<a title="{missing_s}">chart</a>"#),
            format!(r#"<input value="{missing_s}">"#),
            format!(r#"<div data-shot="{missing_s}"></div>"#),
            format!(r#"<xmp><img src="{missing_s}"></xmp>"#),
            format!(r#"<noscript><img src="{missing_s}"></noscript>"#),
            format!(r#"<![CDATA[<img src="{missing_s}">]]>"#),
            format!(r#"<svg><![CDATA[ a > <image href="{missing_s}"/> ]]></svg>"#),
        ] {
            let html = format!(r#"{non_loading}<img src="{chart_s}">"#);
            let result = inline_local_images(&html).await.expect("non-loading");
            assert_eq!(
                result,
                (html.replacen(&chart_s, &data_uri, 1), Vec::<String>::new())
            );
        }

        for loading in [
            format!(r#"<img src={chart_s}>"#),
            format!(r#"<img srcset="{chart_s} 1x, {other_s} 2x">"#),
            format!(r#"<video poster="{chart_s}"></video>"#),
            format!(r#"<div style="background: url('{chart_s}')"></div>"#),
            format!(
                r#"<style>a{{background:url("{chart_s}")}}b{{background:url({other_s})}}</style>"#
            ),
            format!(r#"<svg><image href="{chart_s}"/><image xlink:href="{other_s}"/></svg>"#),
            format!(r#"<object data="{chart_s}"></object>"#),
            format!(r#"<table background="{chart_s}"></table>"#),
            format!(r#"<img onerror="this.src='{chart_s}'" src="x">"#),
            format!(r#"<![CDATA[ a > <img src="{chart_s}"> ]]>"#),
        ] {
            let (inlined, missing_paths) = inline_local_images(&loading).await.expect("loading");
            assert!(missing_paths.is_empty(), "{loading}");
            assert!(!inlined.contains(&chart_s), "{loading}");
            assert!(inlined.contains(&data_uri), "{loading}");
        }
    }
}
