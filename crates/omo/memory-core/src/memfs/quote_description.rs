//! Quote a plain one-line `description` strict YAML would misread (pin `quote-description.ts`).

use super::frontmatter_scalar::{is_plain_safe_scalar, split_frontmatter};

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// `content` with an unsafe plain `description` put in double quotes, or `None` when there is
/// nothing to repair or the value's meaning is not known (it opens with a quote or block marker).
pub fn quote_unsafe_description(content: &str) -> Option<String> {
    let (header, _) = split_frontmatter(content)?;
    let opening = if content.starts_with("---\r\n") {
        5
    } else if content.starts_with("---\n") {
        4
    } else {
        return None;
    };
    let mut matches: Vec<(usize, usize, String, String)> = Vec::new();
    let mut offset = 0usize;
    for line in header.split_inclusive('\n') {
        let without_newline = line.strip_suffix('\n').unwrap_or(line);
        let without_cr = without_newline
            .strip_suffix('\r')
            .unwrap_or(without_newline);
        if let Some(rest) = without_cr.strip_prefix("description:") {
            let whitespace = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            if whitespace > 0 {
                let value = rest[whitespace..].trim_end_matches([' ', '\t']);
                if !value.is_empty() && !value.chars().next().is_some_and(char::is_whitespace) {
                    let key = format!("description:{}", &rest[..whitespace]);
                    matches.push((offset, without_cr.len(), key, value.to_string()));
                }
            }
        }
        offset += line.len();
    }
    let [(line_start, line_len, key, value)] = matches.as_slice() else {
        return None;
    };
    if value.starts_with(['"', '\'', '>', '|']) || is_plain_safe_scalar(value) {
        return None;
    }
    let start = opening + *line_start;
    let mut quoted = String::with_capacity(content.len() + 2);
    quoted.push_str(&content[..start]);
    quoted.push_str(key);
    quoted.push_str(&json_string(value));
    quoted.push_str(&content[start + *line_len..]);
    Some(quoted)
}

#[cfg(test)]
#[path = "quote_description_tests.rs"]
mod tests;
