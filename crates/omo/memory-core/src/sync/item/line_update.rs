use super::{ItemError, crdt};
use loro::{LoroText, UpdateOptions};

const MAX_EDITS: usize = 2_000;

struct Hunk<'a> {
    from: usize,
    to: usize,
    lines: Vec<&'a str>,
}

#[derive(Clone, Copy)]
enum Step {
    Keep,
    Insert,
    Delete,
}

pub(super) fn update_body_text(text: &LoroText, target: &str) -> Result<(), ItemError> {
    let current = text.to_string();
    if current == target {
        return Ok(());
    }
    if !line_terminated(&current) || !line_terminated(target) {
        return text.update(target, UpdateOptions::default()).map_err(crdt);
    }

    let before: Vec<_> = if current.is_empty() {
        Vec::new()
    } else {
        current.split_inclusive('\n').collect()
    };
    let after: Vec<_> = if target.is_empty() {
        Vec::new()
    } else {
        target.split_inclusive('\n').collect()
    };
    let Some(hunks) = line_hunks(&before, &after) else {
        return text.update(target, UpdateOptions::default()).map_err(crdt);
    };
    let mut offsets = Vec::with_capacity(before.len() + 1);
    offsets.push(0);
    let mut offset = 0;
    for line in &before {
        offset += line.chars().count();
        offsets.push(offset);
    }
    for hunk in hunks.into_iter().rev() {
        let start = offsets[hunk.from];
        let end = offsets[hunk.to];
        if !hunk.lines.is_empty() {
            text.insert(end, &hunk.lines.concat()).map_err(crdt)?;
        }
        if end > start {
            text.delete(start, end - start).map_err(crdt)?;
        }
    }
    Ok(())
}

fn line_terminated(value: &str) -> bool {
    value.is_empty() || value.ends_with('\n')
}

fn line_hunks<'a>(before: &[&str], after: &[&'a str]) -> Option<Vec<Hunk<'a>>> {
    let mut head = 0;
    while head < before.len() && head < after.len() && before[head] == after[head] {
        head += 1;
    }
    let mut tail = 0;
    while tail < before.len() - head
        && tail < after.len() - head
        && before[before.len() - 1 - tail] == after[after.len() - 1 - tail]
    {
        tail += 1;
    }
    let n = before.len() - head - tail;
    let m = after.len() - head - tail;
    if n == 0 && m == 0 {
        return Some(Vec::new());
    }
    // #16138: fast path for pure insert/delete avoids O(M^2) Myers allocation while keeping the #12526 MAX_EDITS bound.
    if n == 0 {
        if m > MAX_EDITS {
            return None;
        }
        return Some(vec![Hunk {
            from: head,
            to: head,
            lines: after[head..head + m].to_vec(),
        }]);
    }
    if m == 0 {
        if n > MAX_EDITS {
            return None;
        }
        return Some(vec![Hunk {
            from: head,
            to: head + n,
            lines: Vec::new(),
        }]);
    }
    let script = myers_script(&before[head..head + n], &after[head..head + m])?;
    let mut hunks = Vec::new();
    let mut open: Option<Hunk<'a>> = None;
    let (mut x, mut y) = (0, 0);
    for step in script {
        match step {
            Step::Keep => {
                if let Some(hunk) = open.take() {
                    hunks.push(hunk);
                }
                x += 1;
                y += 1;
            }
            Step::Insert => {
                let hunk = open.get_or_insert_with(|| Hunk {
                    from: head + x,
                    to: head + x,
                    lines: Vec::new(),
                });
                hunk.lines.push(after[head + y]);
                y += 1;
            }
            Step::Delete => {
                let hunk = open.get_or_insert_with(|| Hunk {
                    from: head + x,
                    to: head + x,
                    lines: Vec::new(),
                });
                x += 1;
                hunk.to = head + x;
            }
        }
    }
    if let Some(hunk) = open {
        hunks.push(hunk);
    }
    Some(hunks)
}

fn myers_script(before: &[&str], after: &[&str]) -> Option<Vec<Step>> {
    let n = i32::try_from(before.len()).ok()?;
    let m = i32::try_from(after.len()).ok()?;
    let limit = before.len().saturating_add(after.len()).min(MAX_EDITS);
    let offset = i32::try_from(limit + 1).ok()?;
    let mut trace = Vec::new();
    let mut v = vec![0_i32; 2 * limit + 3];
    for distance in 0..=limit {
        let d = i32::try_from(distance).ok()?;
        let mut next = v.clone();
        for k in (-d..=d).step_by(2) {
            let index = usize::try_from(offset + k).ok()?;
            let down = k == -d || (k != d && v[index - 1] < v[index + 1]);
            let mut x = if down {
                v[index + 1]
            } else {
                v[index - 1].checked_add(1)?
            };
            let mut y = x.checked_sub(k)?;
            while x < n
                && y < m
                && before[usize::try_from(x).ok()?] == after[usize::try_from(y).ok()?]
            {
                x = x.checked_add(1)?;
                y = y.checked_add(1)?;
            }
            next[index] = x;
            if x >= n && y >= m {
                trace.push(next);
                return backtrack(&trace, offset, n, m);
            }
        }
        trace.push(next.clone());
        v = next;
    }
    None
}

fn backtrack(trace: &[Vec<i32>], offset: i32, mut x: i32, mut y: i32) -> Option<Vec<Step>> {
    let mut steps = Vec::new();
    for distance in (1..trace.len()).rev() {
        let d = i32::try_from(distance).ok()?;
        let v = &trace[distance - 1];
        let k = x.checked_sub(y)?;
        let index = usize::try_from(offset + k).ok()?;
        let down = k == -d || (k != d && v[index - 1] < v[index + 1]);
        let previous_k = if down { k + 1 } else { k - 1 };
        let previous_x = v[usize::try_from(offset + previous_k).ok()?];
        let previous_y = previous_x.checked_sub(previous_k)?;
        while x > previous_x && y > previous_y {
            steps.push(Step::Keep);
            x -= 1;
            y -= 1;
        }
        steps.push(if down { Step::Insert } else { Step::Delete });
        x = previous_x;
        y = previous_y;
    }
    while x > 0 && y > 0 {
        steps.push(Step::Keep);
        x -= 1;
        y -= 1;
    }
    steps.reverse();
    Some(steps)
}

#[cfg(test)]
#[path = "line_update_tests.rs"]
mod tests;
