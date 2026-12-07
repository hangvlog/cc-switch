//! The desktop's own sidebar layout (sections, group assignments, pins), read
//! from `claude_desktop_config.json` so the phone lists sessions the same way.
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

#[derive(Default)]
pub struct Sidebar {
    pub sections: Vec<Value>,
    pub assignments: HashMap<String, String>,
    pub pinned: HashSet<String>,
}

/// Prefs are keyed by `<account>/<org>`; the phone sees one desktop, so the
/// scope that actually holds Code sessions wins.
fn scope<'a>(prefs: &'a Value, key: &str) -> Option<&'a Value> {
    let scopes = prefs[key].as_object()?;
    scopes.values().max_by_key(|v| v["assignments"].as_object().map_or(0, |a| a.len()) + v["sections"].as_array().map_or(0, |s| s.len()))
}

pub fn read(app_data: Option<&Path>) -> Sidebar {
    let Some(prefs) = app_data
        .and_then(|dir| fs::read(dir.join("claude_desktop_config.json")).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|config| config["preferences"]["epitaxyPrefs"].clone())
    else {
        return Sidebar::default();
    };
    let assignments = scope(&prefs, "dframe-group-scopes")
        .and_then(|s| s["assignments"].as_object())
        .map(|a| a.iter().filter_map(|(k, v)| Some((k.strip_prefix("code:")?.to_string(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let mut sections: Vec<&Value> = scope(&prefs, "dframe-code-sections")
        .and_then(|s| s["sections"].as_array())
        .map(|list| list.iter().collect())
        .unwrap_or_default();
    sections.sort_by_key(|s| s["order"].as_i64().unwrap_or(i64::MAX));
    let sections = sections
        .into_iter()
        .filter(|s| matches!(s["kind"].as_str(), Some("pinned" | "manual" | "sessions")) && s["shown"] != false && s["show"] != false)
        .filter_map(|s| Some(json!({"id":s["id"].as_str()?,"kind":s["kind"],"name":s["name"].as_str().unwrap_or(""),"collapsed":s["collapsed"] == true})))
        .collect();
    let pinned = prefs["starred-local-code-sessions"]
        .as_array()
        .map(|ids| ids.iter().filter_map(|v| v.as_str().map(|id| id.trim_start_matches("code:").to_string())).collect())
        .unwrap_or_default();
    Sidebar { sections, assignments, pinned }
}

/// Internal scratch workspaces and temporary git worktrees should not pollute
/// the user-facing project list or override a manual section's default folder.
pub fn is_ephemeral_cwd(cwd: &str) -> bool {
    let norm = cwd.replace('\\', "/");
    norm.contains("/scratch-workspaces/") || norm.contains("/.claude/worktrees/")
}

pub fn project_cwds(sessions: &[super::index::Session]) -> Vec<String> {
    let (mut primary, mut fallback, mut seen) = (Vec::new(), Vec::new(), HashSet::new());
    for s in sessions {
        if s.cwd.is_empty() || !Path::new(&s.cwd).is_dir() || !seen.insert(s.cwd.clone()) {
            continue;
        }
        if is_ephemeral_cwd(&s.cwd) { fallback.push(s.cwd.clone()); } else { primary.push(s.cwd.clone()); }
    }
    if primary.is_empty() { fallback } else { primary }
}

impl Sidebar {
    pub fn manual_section_name(&self, group_id: &str) -> Option<&str> {
        self.sections.iter().find_map(|s| {
            (s["id"].as_str() == Some(group_id) && s["kind"].as_str() == Some("manual"))
                .then(|| s["name"].as_str())
                .flatten()
                .filter(|name| !name.is_empty())
        })
    }

    pub fn resolved_group(&self, id: &str, parents: &HashMap<&str, &str>) -> Option<String> {
        let mut node = id;
        for _ in 0..16 {
            if let Some(group) = self.assignments.get(node) {
                return Some(group.clone());
            }
            node = parents.get(node)?;
        }
        None
    }

    /// Resolve unique, existing, non-ephemeral folders for a manual section
    /// ordered by most recent session activity (non-archived preferred).
    pub fn section_cwds(&self, group_id: &str, sessions: &[super::index::Session]) -> Vec<String> {
        let known: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let parents: HashMap<&str, &str> = sessions
            .iter()
            .filter_map(|s| {
                Some((
                    s.id.as_str(),
                    s.started_by
                        .as_deref()
                        .filter(|p| *p != s.id && known.contains(p))?,
                ))
            })
            .collect();
        let mut primary = Vec::new();
        let mut fallback = Vec::new();
        let mut seen = HashSet::new();
        for pass_archived in [false, true] {
            for s in sessions {
                if s.archived != pass_archived || s.cwd.is_empty() || !Path::new(&s.cwd).is_dir() {
                    continue;
                }
                if self.resolved_group(&s.id, &parents).as_deref().or(s.group_id.as_deref()) != Some(group_id) {
                    continue;
                }
                if !seen.insert(s.cwd.clone()) {
                    continue;
                }
                if is_ephemeral_cwd(&s.cwd) {
                    fallback.push(s.cwd.clone());
                } else {
                    primary.push(s.cwd.clone());
                }
            }
        }
        if primary.is_empty() { fallback } else { primary }
    }

    /// Attach resolved `cwd` and `cwds` to each manual section so the phone can
    /// start a new session directly inside a section even if its sessions fall
    /// outside the list page limit.
    pub fn enrich_sections(&mut self, sessions: &[super::index::Session]) {
        let cwds_by_id: Vec<(String, Vec<String>)> = self
            .sections
            .iter()
            .filter(|s| s["kind"].as_str() == Some("manual"))
            .filter_map(|s| {
                let id = s["id"].as_str()?.to_string();
                let cwds = self.section_cwds(&id, sessions);
                Some((id, cwds))
            })
            .collect();
        for section in &mut self.sections {
            let Some(id) = section["id"].as_str() else { continue };
            if let Some((_, cwds)) = cwds_by_id.iter().find(|(k, _)| k == id) {
                section["cwd"] = json!(cwds.first());
                section["cwds"] = json!(cwds);
            }
        }
    }
}
