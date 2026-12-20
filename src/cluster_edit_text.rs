//! Retain untouched YAML mapping entries byte-for-byte on structured edits.
//! Reparse before accepting any splice. Unrecognized syntax (e.g. inline maps)
//! falls back to serializing just the changed subtree.
use anyhow::Result;
use serde_yaml_ng::{Mapping, Value};

pub(crate) fn edited_text(base: &str, next: &Value) -> Result<String> {
    let previous = serde_yaml_ng::from_str::<Value>(base)?;
    if previous == *next {
        return Ok(base.to_owned());
    }
    let text = previous.as_mapping().zip(next.as_mapping())
        .and_then(|(old, new)| edit_map(base, old, new, 0))
        .filter(|s| serde_yaml_ng::from_str::<Value>(s).is_ok_and(|v| v == *next));
    match text {
        Some(s) => Ok(s),
        None => Ok(serde_yaml_ng::to_string(next)?),
    }
}

fn edit_map(text: &str, old: &Mapping, new: &Mapping, indent: usize) -> Option<String> {
    let lines: Vec<_> = text.split_inclusive('\n').collect();
    let mut entries = vec![];
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if line.len() - trimmed.len() != indent || trimmed.starts_with(['#', '-']) {
            continue;
        }
        let Some((key, _)) = trimmed.split_once(':') else { continue };
        let key = Value::from(key.trim());
        if !old.contains_key(&key) {
            return None;
        }
        entries.push((i, key));
    }
    if entries.len() != old.len() || entries.is_empty() {
        return None;
    }
    let mut result = lines[..entries[0].0].concat();
    for (idx, (start, key)) in entries.iter().enumerate() {
        let limit = entries.get(idx + 1).map_or(lines.len(), |e| e.0);
        let mut end = limit;
        while end > start + 1 && (lines[end - 1].trim().is_empty()
            || lines[end - 1].trim_start().starts_with('#')) {
            end -= 1;
        }
        if let Some(next) = new.get(key) {
            let before = old.get(key)?;
            if before == next {
                result.push_str(&lines[*start..end].concat());
            } else if let Some(nested) = before.as_mapping().zip(next.as_mapping())
                .and_then(|(a, b)| {
                    let children = &lines[start + 1..end];
                    let child = children.iter().find(|l| !l.trim().is_empty()
                        && !l.trim_start().starts_with('#'))?;
                    let depth = child.len() - child.trim_start().len();
                    if depth <= indent || b.is_empty() { return None; }
                    edit_map(&children.concat(), a, b, depth)
                })
            {
                result.push_str(lines[*start]);
                result.push_str(&nested);
            } else {
                append(&mut result, key, next, indent)?;
            }
        }
        result.push_str(&lines[end..limit].concat());
    }
    for (key, value) in new {
        if !old.contains_key(key) {
            append(&mut result, key, value, indent)?;
        }
    }
    Some(result)
}

fn append(s: &mut String, key: &Value, value: &Value, indent: usize) -> Option<()> {
    let mut entry = Mapping::new();
    entry.insert(key.clone(), value.clone());
    if !s.is_empty() && !s.ends_with('\n') { s.push('\n'); }
    for line in serde_yaml_ng::to_string(&entry).ok()?.lines() {
        s.push_str(&" ".repeat(indent));
        s.push_str(line);
        s.push('\n');
    }
    Some(())
}
