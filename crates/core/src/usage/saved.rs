//! What a service says about an account, saved by a script just as it came.
use super::{moment, num, Money, Plan, Window};
use crate::date::DAY;
use serde_json::Value;

/// Canonical id for an Antigravity quota group so CLI and local snapshot readings merge cleanly.
pub fn antigravity_id(name: &str) -> String {
    let mut slug = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(c.to_ascii_lowercase());
            dash = false;
        } else {
            dash = true;
        }
    }
    if slug.is_empty() {
        "antigravity".into()
    } else {
        format!("antigravity:{slug}")
    }
}

/// Nothing if it is none of those that are known.
pub(super) fn plans(v: &Value, from: &str, seen: i64) -> Vec<Plan> {
    let account = |maker: &str, balance: Option<Money>| {
        let balance = balance?;
        Some(Plan { id: format!("{from}#{maker} {}", balance.unit), name: maker.into(), maker: maker.into(), balance: Some(balance), seen, ..Default::default() })
    };
    // Deepseek has a purse for each currency. What was given for free is part of the total.
    if let Some(purses) = v.get("balance_infos").and_then(Value::as_array) {
        let purse = |b: &Value| account("DeepSeek", Money::new(num(b, &["total_balance"])?, b.get("currency")?.as_str()?));
        return purses.iter().filter_map(purse).collect();
    }
    if let Some(groups) = v.pointer("/command/data/groups").and_then(Value::as_array) {
        return groups.iter().filter_map(|g| antigravity(g, Some(from), seen)).collect();
    }
    if let Some(snap) = snapshot_entry(v) {
        let at = snap.get("observedAt").and_then(moment).filter(|t| *t > 0).unwrap_or(seen);
        if let Some(groups) = snap.get("groups").and_then(Value::as_array) {
            return groups.iter().filter_map(|g| antigravity(g, Some(from), at)).collect();
        }
    }
    let router = |d: &Value| account("OpenRouter", Money::new(num(d, &["total_credits"])? - num(d, &["total_usage"])?, "USD"));
    v.get("data").and_then(router).into_iter().collect()
}

/// Parse Antigravity quota groups from `agy usage --json` output with canonical ids.
pub(super) fn antigravity_plans(v: &Value, seen: i64) -> Vec<Plan> {
    if let Some(groups) = v.pointer("/command/data/groups").and_then(Value::as_array) {
        return groups.iter().filter_map(|g| antigravity(g, None, seen)).collect();
    }
    if let Some(snap) = snapshot_entry(v) {
        let at = snap.get("observedAt").and_then(moment).filter(|t| *t > 0).unwrap_or(seen);
        if let Some(groups) = snap.get("groups").and_then(Value::as_array) {
            return groups.iter().filter_map(|g| antigravity(g, None, at)).collect();
        }
    }
    vec![]
}

/// Parse a local Antigravity snapshot file (`quota-snapshots.json` from Agy Powertools or a saved `agy usage --json`).
pub fn antigravity_snapshot(json: &str, seen: i64) -> Vec<Plan> {
    let Ok(v) = serde_json::from_str::<Value>(json) else { return vec![] };
    antigravity_plans(&v, seen)
}

/// Locate the newest snapshot object inside an Agy Powertools `quota-snapshots.json` or a single-snapshot object.
fn snapshot_entry(v: &Value) -> Option<&Value> {
    if v.get("groups").and_then(Value::as_array).is_some() {
        return Some(v);
    }
    let obj = v.as_object()?;
    obj.values().filter(|entry| entry.get("groups").and_then(Value::as_array).is_some()).max_by_key(|entry| entry.get("observedAt").and_then(moment).unwrap_or(0))
}

/// One of the groups of models Antigravity has limits for, as `agy usage --json` or Agy Powertools prints them.
fn antigravity(group: &Value, from: Option<&str>, seen: i64) -> Option<Plan> {
    let name = group.get("name").or_else(|| group.get("displayName"))?.as_str().filter(|n| !n.is_empty())?;
    let window = |b: &Value| {
        let length = match b.get("window").and_then(Value::as_str).map(|s| s.to_ascii_lowercase()).as_deref() {
            Some("5h" | "5hr" | "session") => 5 * 3600,
            Some("weekly" | "week" | "7d") => 7 * DAY,
            _ => 0,
        };
        let remaining = num(b, &["remaining_fraction", "remainingFraction"])?;
        let used = (100.0 - remaining * 100.0).clamp(0.0, 100.0) as f32;
        let resets_at = b.get("reset_time").or_else(|| b.get("resetTimeMs")).and_then(moment).filter(|t| *t > 0).unwrap_or(0);
        Some(Window { used, resets_at, length, ..Default::default() })
    };
    let mut windows: Vec<_> = group.get("buckets")?.as_array()?.iter().filter_map(window).collect();
    windows.sort_by_key(|w| w.length);
    let id = match from {
        Some(f) => format!("{f}#{name}"),
        None => antigravity_id(name),
    };
    (!windows.is_empty()).then(|| Plan { id, name: name.into(), maker: "Antigravity".into(), windows, seen, ..Default::default() })
}
