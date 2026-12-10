// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// Geometry, validation, and routing for explicit, directional cursor portals.
// Reference: TwinDesk/shared/cursor-portals.js and TwinDesk/mac/mesh/kvm.js.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const LOCAL_PEER: &str = "self";
#[allow(dead_code)]
pub const PORTAL_VERSION: u32 = 3;
pub const PORTAL_MODIFIERS: [&str; 4] = ["Command", "Control", "Alt", "Shift"];
pub const SIDES: [&str; 4] = ["left", "right", "top", "bottom"];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Display {
    pub id: String,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub name: String,
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalEndpoint {
    pub display: String,
    pub side: String,
    pub from: f64,
    pub to: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalRule {
    pub id: String,
    pub source: PortalEndpoint,
    pub target: PortalEndpoint,
    #[serde(default)]
    pub modifiers: Vec<String>,
    #[serde(default)]
    pub key: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalExit {
    pub id: String,
    pub target: PortalEndpoint,
    #[serde(default)]
    pub modifiers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalPeerView {
    pub id: String,
    pub name: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local: Option<bool>,
    pub displays: Vec<Display>,
    pub rules: Vec<PortalRule>,
    #[serde(rename = "reservedSources", skip_serializing_if = "Option::is_none")]
    pub reserved_sources: Option<Vec<PortalEndpoint>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalTakePayload {
    pub target: PortalEndpoint,
    pub offset: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returns: Vec<PortalExit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PortalHomePayload {
    pub id: String,
    pub offset: f64,
}

pub fn is_valid_side(side: &str) -> bool {
    SIDES.contains(&side)
}

pub fn is_valid_modifier(m: &str) -> bool {
    PORTAL_MODIFIERS.contains(&m)
}

pub fn is_valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_key(key: &str) -> bool {
    if key.is_empty() {
        return true;
    }
    if let Some(rest) = key.strip_prefix("Key") {
        return rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_uppercase());
    }
    if let Some(rest) = key.strip_prefix("Digit") {
        return rest.len() == 1 && rest.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(rest) = key.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            return (1..=20).contains(&n) && !rest.starts_with('0');
        }
        return false;
    }
    matches!(
        key,
        "Space"
            | "Tab"
            | "Escape"
            | "Enter"
            | "Backspace"
            | "Delete"
            | "Insert"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
            | "Backquote"
            | "Minus"
            | "Equal"
            | "BracketLeft"
            | "BracketRight"
            | "Backslash"
            | "Semicolon"
            | "Quote"
            | "Comma"
            | "Period"
            | "Slash"
            | "ArrowUp"
            | "ArrowDown"
            | "ArrowLeft"
            | "ArrowRight"
    )
}

pub fn valid_endpoint(e: &PortalEndpoint) -> bool {
    !e.display.is_empty()
        && e.display.len() <= 200
        && is_valid_side(&e.side)
        && e.from.is_finite()
        && e.to.is_finite()
        && e.from >= 0.0
        && e.to <= 1.0
        && e.from < e.to
}

pub fn overlaps(a: &PortalEndpoint, b: &PortalEndpoint) -> bool {
    a.display == b.display && a.side == b.side && a.from.max(b.from) < a.to.min(b.to)
}

pub fn normalize_rules(value: &[PortalRule], local: bool) -> Option<Vec<PortalRule>> {
    if value.len() > 32 {
        return None;
    }
    let mut seen_ids = HashSet::new();
    let mut rules = Vec::with_capacity(value.len());
    for rule in value {
        if !is_valid_id(&rule.id) || !seen_ids.insert(rule.id.clone()) {
            return None;
        }
        if !valid_endpoint(&rule.source) || !valid_endpoint(&rule.target) {
            return None;
        }
        if local && rule.source.display == rule.target.display {
            return None;
        }
        if !is_valid_key(&rule.key) {
            return None;
        }
        let mut seen_mods = HashSet::new();
        for m in &rule.modifiers {
            if !is_valid_modifier(m) || !seen_mods.insert(m.as_str()) {
                return None;
            }
        }
        let mut mods = rule.modifiers.clone();
        mods.sort();
        rules.push(PortalRule {
            id: rule.id.clone(),
            source: rule.source.clone(),
            target: rule.target.clone(),
            modifiers: mods,
            key: rule.key.clone(),
        });
    }
    for i in 0..rules.len() {
        for j in (i + 1)..rules.len() {
            if overlaps(&rules[i].source, &rules[j].source) {
                return None;
            }
        }
    }
    Some(rules)
}

pub fn map_offset(source: &PortalEndpoint, target: &PortalEndpoint, offset: f64) -> Option<f64> {
    if !offset.is_finite() || source.to <= source.from {
        return None;
    }
    let t = ((offset - source.from) / (source.to - source.from)).clamp(0.0, 1.0);
    Some(target.from + t * (target.to - target.from))
}

pub fn desktop_offset(displays: &[Display], ep: &PortalEndpoint, offset: f64) -> Option<f64> {
    if displays.is_empty() || !offset.is_finite() {
        return None;
    }
    let display = displays.iter().find(|d| d.id == ep.display)?;
    let vertical = ep.side == "left" || ep.side == "right";
    let start = |d: &Display| if vertical { d.y } else { d.x };
    let length = |d: &Display| if vertical { d.h } else { d.w };
    if displays
        .iter()
        .any(|d| !start(d).is_finite() || !length(d).is_finite() || length(d) <= 0.0)
    {
        return None;
    }
    let lo = displays.iter().map(start).fold(f64::INFINITY, f64::min);
    let hi = displays
        .iter()
        .map(|d| start(d) + length(d))
        .fold(f64::NEG_INFINITY, f64::max);
    if hi <= lo {
        return None;
    }
    Some((start(display) + offset.clamp(0.0, 1.0) * length(display) - lo) / (hi - lo))
}

pub fn entry_point(displays: &[Display], target: &PortalEndpoint, offset: f64) -> Option<(f64, f64)> {
    if !is_valid_side(&target.side) || !offset.is_finite() {
        return None;
    }
    let d = displays.iter().find(|item| item.id == target.display)?;
    if ![d.x, d.y, d.w, d.h].iter().all(|v| v.is_finite()) || d.w < 4.0 || d.h < 4.0 {
        return None;
    }
    let t = offset.clamp(0.0, 1.0);
    let x = (d.x + t * d.w).clamp(d.x + 2.0, d.x + d.w - 2.0);
    let y = (d.y + t * d.h).clamp(d.y + 2.0, d.y + d.h - 2.0);
    match target.side.as_str() {
        "top" => Some((x, d.y + 2.0)),
        "bottom" => Some((x, d.y + d.h - 2.0)),
        "left" => Some((d.x + 2.0, y)),
        _ => Some((d.x + d.w - 2.0, y)),
    }
}

pub fn exposed(displays: &[Display], e: &PortalEndpoint) -> bool {
    if !valid_endpoint(e) {
        return false;
    }
    let Some(d) = displays.iter().find(|item| item.id == e.display) else {
        return false;
    };
    if ![d.x, d.y, d.w, d.h].iter().all(|v| v.is_finite()) || d.w < 4.0 || d.h < 4.0 {
        return false;
    }
    let vertical = e.side == "left" || e.side == "right";
    let start = if vertical { d.y } else { d.x };
    let len = if vertical { d.h } else { d.w };
    let lo = start + e.from * len;
    let hi = start + e.to * len;

    !displays.iter().any(|other| {
        if other.id == d.id || ![other.x, other.y, other.w, other.h].iter().all(|v| v.is_finite())
        {
            return false;
        }
        let same_edge = match e.side.as_str() {
            "left" => (other.x + other.w - d.x).abs() < 1.0,
            "right" => (other.x - (d.x + d.w)).abs() < 1.0,
            "top" => (other.y + other.h - d.y).abs() < 1.0,
            _ => (other.y - (d.y + d.h)).abs() < 1.0,
        };
        let a = if vertical { other.y } else { other.x };
        let b = a + if vertical { other.h } else { other.w };
        same_edge && lo.max(a) < hi.min(b)
    })
}

pub fn usable_source(displays: &[Display], rule: &PortalRule) -> bool {
    if !valid_endpoint(&rule.source)
        || entry_point(displays, &rule.source, rule.source.from).is_none()
    {
        return false;
    }
    exposed(displays, &rule.source) || !rule.modifiers.is_empty() || !rule.key.is_empty()
}

pub fn usable_target(displays: &[Display], target: &PortalEndpoint) -> bool {
    valid_endpoint(target) && entry_point(displays, target, target.from).is_some()
}

pub fn usable_local(displays: &[Display], rule: &PortalRule) -> bool {
    if rule.source.display == rule.target.display {
        return false;
    }
    usable_source(displays, rule) && usable_target(displays, &rule.target)
}

/// Apply `portal_keys` policy to a remote rule: when `portal_keys == "back"`, going there needs
/// no held shortcut unless the source edge touches another local display (`!usable_source` without keys).
pub fn effective_portal_rule(
    rule: &PortalRule,
    portal_keys: &str,
    local: bool,
    mine: &[Display],
) -> PortalRule {
    if !local && portal_keys == "back" {
        let free = PortalRule {
            id: rule.id.clone(),
            source: rule.source.clone(),
            target: rule.target.clone(),
            modifiers: Vec::new(),
            key: String::new(),
        };
        if usable_source(mine, &free) {
            return free;
        }
    }
    rule.clone()
}

/// Validate rules saved by `set_portals` against local and peer displays and reserved sources.
/// Previously saved rules whose displays are temporarily absent are preserved so they can be kept or removed.
pub fn validate_set_portals(
    value: &[PortalRule],
    local: bool,
    mine: &[Display],
    theirs: &[Display],
    previous: &[PortalRule],
    reserved: &[PortalEndpoint],
) -> Option<Vec<PortalRule>> {
    let rules = normalize_rules(value, local)?;
    for rule in &rules {
        if previous.iter().any(|p| p == rule) {
            continue;
        }
        let ok = if local {
            usable_local(mine, rule)
        } else {
            usable_source(mine, rule) && usable_target(theirs, &rule.target)
        };
        if !ok {
            return None;
        }
        if reserved.iter().any(|src| overlaps(src, &rule.source)) {
            return None;
        }
    }
    Some(rules)
}

/// Find every `(display_id, side, normalized_offset)` whose edge the pointer `(x, y)` touches.
pub fn pointer_edges(
    displays: &[Display],
    x: f64,
    y: f64,
    tolerance: f64,
) -> Vec<(String, String, f64)> {
    let mut hits = Vec::new();
    for d in displays {
        if d.w < 4.0 || d.h < 4.0 {
            continue;
        }
        let in_y = y >= d.y - tolerance && y <= d.y + d.h + tolerance;
        let in_x = x >= d.x - tolerance && x <= d.x + d.w + tolerance;
        if in_y {
            let off_y = ((y - d.y) / d.h).clamp(0.0, 1.0);
            if (x - d.x).abs() <= tolerance {
                hits.push((d.id.clone(), "left".to_string(), off_y));
            }
            if (x - (d.x + d.w)).abs() <= tolerance {
                hits.push((d.id.clone(), "right".to_string(), off_y));
            }
        }
        if in_x {
            let off_x = ((x - d.x) / d.w).clamp(0.0, 1.0);
            if (y - d.y).abs() <= tolerance {
                hits.push((d.id.clone(), "top".to_string(), off_x));
            }
            if (y - (d.y + d.h)).abs() <= tolerance {
                hits.push((d.id.clone(), "bottom".to_string(), off_x));
            }
        }
    }
    hits
}

pub fn route_portal<'a>(
    rules: &'a [PortalRule],
    display_id: &str,
    side: &str,
    offset: f64,
    held_modifiers: &[&str],
    held_keys: &[&str],
) -> Option<(&'a PortalRule, f64)> {
    if !is_valid_side(side) || !offset.is_finite() {
        return None;
    }
    for r in rules {
        if r.source.display != display_id || r.source.side != side {
            continue;
        }
        let in_range = offset >= r.source.from
            && (offset < r.source.to || (r.source.to == 1.0 && (offset - 1.0).abs() < 1e-9));
        if !in_range {
            continue;
        }
        if !r
            .modifiers
            .iter()
            .all(|m| held_modifiers.iter().any(|h| h == m))
        {
            continue;
        }
        if !r.key.is_empty() && !held_keys.iter().any(|k| *k == r.key) {
            continue;
        }
        if let Some(mapped) = map_offset(&r.source, &r.target, offset) {
            return Some((r, mapped));
        }
    }
    None
}

/// Match a driven return edge against armed return portals.
#[allow(dead_code)] // used by the unit tests; the driven side records its incoming portal instead
pub fn match_return_portal(
    exits: &[PortalExit],
    display_id: &str,
    side: &str,
    offset: f64,
    held_modifiers: &[&str],
) -> Option<(usize, String, f64)> {
    if !is_valid_side(side) || !offset.is_finite() {
        return None;
    }
    for (idx, ex) in exits.iter().enumerate() {
        if ex.target.display != display_id || ex.target.side != side {
            continue;
        }
        let in_range = offset >= ex.target.from
            && (offset < ex.target.to || (ex.target.to == 1.0 && (offset - 1.0).abs() < 1e-9));
        if !in_range {
            continue;
        }
        if !ex
            .modifiers
            .iter()
            .all(|m| held_modifiers.iter().any(|h| h == m))
        {
            continue;
        }
        return Some((idx, ex.id.clone(), offset));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disp(id: &str, x: f64, y: f64, w: f64, h: f64) -> Display {
        Display {
            id: id.to_string(),
            x,
            y,
            w,
            h,
            scale: 1.0,
            primary: id == "1",
            name: id.to_string(),
        }
    }

    fn rule(
        id: &str,
        sd: &str,
        ss: &str,
        sf: f64,
        st: f64,
        td: &str,
        ts: &str,
        tf: f64,
        tt: f64,
        mods: &[&str],
    ) -> PortalRule {
        PortalRule {
            id: id.to_string(),
            source: PortalEndpoint {
                display: sd.to_string(),
                side: ss.to_string(),
                from: sf,
                to: st,
            },
            target: PortalEndpoint {
                display: td.to_string(),
                side: ts.to_string(),
                from: tf,
                to: tt,
            },
            modifiers: mods.iter().map(|s| s.to_string()).collect(),
            key: String::new(),
        }
    }

    #[test]
    fn normalize_rejects_same_display_only_for_local_portals() {
        let same = vec![rule("p1", "1", "left", 0.0, 1.0, "1", "right", 0.0, 1.0, &["Command"])];
        assert!(normalize_rules(&same, false).is_some());
        assert!(normalize_rules(&same, true).is_none());
    }

    #[test]
    fn normalize_rejects_overlapping_sources_and_duplicates() {
        let overlap = vec![
            rule("a", "1", "right", 0.0, 0.6, "2", "left", 0.0, 1.0, &[]),
            rule("b", "1", "right", 0.5, 1.0, "2", "left", 0.0, 1.0, &["Command"]),
        ];
        assert!(normalize_rules(&overlap, false).is_none());
    }

    #[test]
    fn local_wrap_route_and_entry_point_match_upstream_spec() {
        let desk = vec![
            disp("ext-l", -1920.0, 0.0, 1920.0, 1080.0),
            disp("mbp", 0.0, 0.0, 1512.0, 982.0),
            disp("ext-r", 1512.0, 0.0, 1920.0, 1080.0),
        ];
        let wrap = rule(
            "wrap-lr",
            "ext-l",
            "left",
            0.0,
            1.0,
            "ext-r",
            "right",
            0.0,
            1.0,
            &["Command"],
        );
        assert!(usable_local(&desk, &wrap));

        let rules = vec![wrap.clone()];
        assert!(route_portal(&rules, "ext-l", "left", 0.25, &[], &[]).is_none());
        let (matched, off) = route_portal(&rules, "ext-l", "left", 0.25, &["Command"], &[])
            .expect("wrap rule should match with Command held");
        assert_eq!(matched.id, "wrap-lr");
        assert!((off - 0.25).abs() < 1e-9);

        let pt = entry_point(&desk, &matched.target, off).unwrap();
        assert!((pt.0 - (1512.0 + 1920.0 - 2.0)).abs() < 1e-6);
        assert!((pt.1 - 270.0).abs() < 1e-6);
    }

    #[test]
    fn occupied_edge_requires_held_shortcut_and_portal_keys_respects_it() {
        let desk = vec![
            disp("left", 0.0, 0.0, 1920.0, 1080.0),
            disp("right", 1920.0, 0.0, 1920.0, 1080.0),
        ];
        let bare = rule("r1", "left", "right", 0.0, 1.0, "remote", "left", 0.0, 1.0, &[]);
        assert!(!usable_source(&desk, &bare));

        let with_mod = rule(
            "r1",
            "left",
            "right",
            0.0,
            1.0,
            "remote",
            "left",
            0.0,
            1.0,
            &["Command"],
        );
        assert!(usable_source(&desk, &with_mod));
        // Even with portalKeys="back", an internal edge keeps its modifier because stripping it would make it unusable.
        let eff = effective_portal_rule(&with_mod, "back", false, &desk);
        assert_eq!(eff.modifiers, vec!["Command".to_string()]);

        // An exposed outer edge strips its modifier when portalKeys="back" on a remote portal.
        let outer = rule(
            "r2",
            "left",
            "left",
            0.0,
            1.0,
            "remote",
            "right",
            0.0,
            1.0,
            &["Command"],
        );
        let eff_outer = effective_portal_rule(&outer, "back", false, &desk);
        assert!(eff_outer.modifiers.is_empty());
    }

    #[test]
    fn reserved_sources_prevent_local_and_remote_conflict() {
        let desk = vec![
            disp("1", 0.0, 0.0, 1920.0, 1080.0),
            disp("2", 1920.0, 0.0, 1920.0, 1080.0),
        ];
        let local_rule = rule("l1", "1", "left", 0.0, 0.5, "2", "right", 0.0, 0.5, &[]);
        let remote_ep = PortalEndpoint {
            display: "1".to_string(),
            side: "left".to_string(),
            from: 0.25,
            to: 0.75,
        };
        assert!(validate_set_portals(&[local_rule], true, &desk, &desk, &[], &[remote_ep]).is_none());
    }

    #[test]
    fn return_portal_matches_target_and_modifiers() {
        let exits = vec![PortalExit {
            id: "p1".to_string(),
            target: PortalEndpoint {
                display: "w1".to_string(),
                side: "right".to_string(),
                from: 0.1,
                to: 0.9,
            },
            modifiers: vec!["Command".to_string()],
        }];
        assert!(match_return_portal(&exits, "w1", "right", 0.5, &[]).is_none());
        let hit = match_return_portal(&exits, "w1", "right", 0.5, &["Command"]).unwrap();
        assert_eq!(hit.0, 0);
        assert_eq!(hit.1, "p1");
        assert!((hit.2 - 0.5).abs() < 1e-9);
    }
}
