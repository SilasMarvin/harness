// Pi's display formatting and jsdiff's Myers tie-breaking; see LICENSE.pi/LICENSE.jsdiff.
use std::collections::HashMap;
use std::sync::Arc;

use serde_json::Value;
use serde_json::json;

#[derive(Clone)]
struct Node {
    kind: char,
    count: usize,
    previous: Option<Arc<Node>>,
}
#[derive(Clone)]
struct Path {
    old: isize,
    node: Option<Arc<Node>>,
}
fn push(path: &mut Path, kind: char, count: usize) {
    if count == 0 {
        return;
    }
    path.node = Some(Arc::new(match &path.node {
        Some(n) if n.kind == kind => {
            Node { kind, count: count + n.count, previous: n.previous.clone() }
        }
        _ => Node { kind, count, previous: path.node.clone() },
    }));
}
fn common(path: &mut Path, diagonal: isize, old: &[&str], new: &[&str]) -> isize {
    let mut next = path.old - diagonal;
    let mut count = 0;
    while path.old + 1 < old.len() as isize
        && next + 1 < new.len() as isize
        && old[(path.old + 1) as usize] == new[(next + 1) as usize]
    {
        path.old += 1;
        next += 1;
        count += 1;
    }
    push(path, ' ', count);
    next
}
fn parts(old: &str, new: &str) -> Vec<(char, Vec<String>)> {
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let mut initial = Path { old: -1, node: None };
    let pos = common(&mut initial, 0, &a, &b);
    let mut final_path = None;
    if initial.old + 1 >= a.len() as isize && pos + 1 >= b.len() as isize {
        final_path = Some(initial.clone());
    }
    let mut best = HashMap::from([(0isize, initial)]);
    let mut min = isize::MIN;
    let mut max = isize::MAX;
    'search: for depth in 1..=(a.len() + b.len()) as isize {
        if final_path.is_some() {
            break;
        }
        for diagonal in (min.max(-depth)..=max.min(depth)).step_by(2) {
            let remove = best.remove(&(diagonal - 1));
            let add = best.get(&(diagonal + 1)).cloned();
            let can_add = add
                .as_ref()
                .is_some_and(|p| p.old - diagonal >= 0 && p.old - diagonal < b.len() as isize);
            let can_remove = remove.as_ref().is_some_and(|p| p.old + 1 < a.len() as isize);
            let mut path = if !can_remove && !can_add {
                best.remove(&diagonal);
                continue;
            } else if !can_remove
                || (can_add
                    && remove.as_ref().map(|p| p.old).unwrap_or(-1)
                        < add.as_ref().map(|p| p.old).unwrap_or(-1))
            {
                let mut p = add.expect("available addition");
                push(&mut p, '+', 1);
                p
            } else {
                let mut p = remove.expect("available removal");
                p.old += 1;
                push(&mut p, '-', 1);
                p
            };
            let next = common(&mut path, diagonal, &a, &b);
            if path.old + 1 >= a.len() as isize && next + 1 >= b.len() as isize {
                final_path = Some(path);
                break 'search;
            }
            if path.old + 1 >= a.len() as isize {
                max = max.min(diagonal - 1);
            }
            if next + 1 >= b.len() as isize {
                min = min.max(diagonal + 1);
            }
            best.insert(diagonal, path);
        }
    }
    let mut node = final_path.and_then(|p| p.node);
    let mut nodes = Vec::new();
    while let Some(n) = node {
        nodes.push((n.kind, n.count));
        node = n.previous.clone();
    }
    nodes.reverse();
    let (mut x, mut y) = (0, 0);
    let mut out = Vec::new();
    for (kind, count) in nodes {
        let lines = if kind == '-' {
            let s = a[x..x + count].iter().map(|s| s.to_string()).collect();
            x += count;
            s
        } else {
            let s = b[y..y + count].iter().map(|s| s.to_string()).collect();
            y += count;
            if kind == ' ' {
                x += count;
            }
            s
        };
        out.push((kind, lines));
    }
    out
}

pub fn details(path: &str, old: &str, new: &str) -> Value {
    let parts = parts(old, new);
    let width = old.split('\n').count().max(new.split('\n').count()).to_string().len();
    let (mut old_line, mut new_line) = (1usize, 1usize);
    let mut first = None;
    let mut display = Vec::new();
    let mut flat = Vec::new();
    for (index, (kind, lines)) in parts.iter().enumerate() {
        let leading = index > 0 && parts[index - 1].0 != ' ';
        let trailing = index + 1 < parts.len() && parts[index + 1].0 != ' ';
        let mut skipped = false;
        for (i, line) in lines.iter().enumerate() {
            flat.push((*kind, line.clone(), old_line, new_line));
            if *kind != ' ' {
                first.get_or_insert(new_line);
            }
            let show = *kind != ' ' || (leading && i < 4) || (trailing && i + 4 >= lines.len());
            if show {
                let n = if *kind == '+' { new_line } else { old_line };
                display
                    .push(format!("{kind}{n:width$} {}", line.strip_suffix('\n').unwrap_or(line)));
                skipped = false;
            } else if (leading || trailing) && !skipped {
                display.push(format!(" {:width$} ...", ""));
                skipped = true;
            }
            if *kind != '+' {
                old_line += 1;
            }
            if *kind != '-' {
                new_line += 1;
            }
        }
    }
    let changes: Vec<_> =
        flat.iter().enumerate().filter(|(_, x)| x.0 != ' ').map(|(i, _)| i).collect();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for index in changes {
        let mut start = index;
        let mut count = 0;
        while start > 0 && count < 4 {
            start -= 1;
            if flat[start].0 == ' ' {
                count += 1;
            }
        }
        let mut end = index + 1;
        count = 0;
        while end < flat.len() && count < 4 {
            if flat[end].0 == ' ' {
                count += 1;
            }
            end += 1;
        }
        if let Some(last) = ranges.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        ranges.push((start, end));
    }
    let mut patch = format!("--- {path}\n+++ {path}\n");
    for (start, end) in ranges {
        let old_count = flat[start..end].iter().filter(|x| x.0 != '+').count();
        let new_count = flat[start..end].iter().filter(|x| x.0 != '-').count();
        let old_start = flat[start].2 - usize::from(old_count == 0);
        let new_start = flat[start].3 - usize::from(new_count == 0);
        patch.push_str(&format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@\n"));
        for (kind, line, _, _) in &flat[start..end] {
            patch.push(*kind);
            patch.push_str(line);
            if !line.ends_with('\n') {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    json!({"diff":display.join("\n"),"patch":patch,"firstChangedLine":first})
}
