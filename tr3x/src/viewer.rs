//! The viewer's memory. One Leaf pane shows beside a thread; the last few it showed keep running
//! out of sight, detached from the window (`session.detach_block`), so going back to one is
//! instant and finds it as it was: the page, the place in the document, the simulator.
//!
//! `viewer.json` in the state directory lists them: which block shows what, for which window
//! and thread, and when it was last shown. A block Rex no longer has is dropped; one whose
//! window closed is closed with it.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// How many hidden panes a window keeps.
pub const KEEP: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Kept {
    pub block: String,
    pub session: String,
    pub window: String,
    /// The thread the window shows, `env/thread`.
    pub thread: Option<String>,
    /// The picker id of what it shows.
    pub id: String,
    pub title: String,
    /// Seconds since the epoch it was last shown.
    pub used: u64,
}

fn path() -> PathBuf {
    crate::state::dir().join("viewer.json")
}

pub fn load() -> Vec<Kept> {
    std::fs::read(path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save(kept: &[Kept]) {
    if let Ok(text) = serde_json::to_vec_pretty(kept) {
        let tmp = path().with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(tmp, path());
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Splits `session`'s part of `kept` into what stays and the blocks to close; other sessions'
/// entries stay as they are. Entries for blocks Rex no longer has go, entries for windows that closed are closed, and each window keeps its [`KEEP`] most
/// recent hidden panes besides the one showing.
pub fn prune(
    session: &str,
    kept: Vec<Kept>,
    alive: &HashSet<String>,
    windows: &HashSet<String>,
    showing: &HashSet<String>,
) -> (Vec<Kept>, Vec<String>) {
    let mut close = Vec::new();
    let mut stay: Vec<Kept> = Vec::new();
    let mut others = Vec::new();
    for k in kept {
        if k.session != session {
            others.push(k);
            continue;
        }
        if !alive.contains(&k.block) {
            continue;
        }
        if !windows.contains(&k.window) {
            close.push(k.block);
            continue;
        }
        stay.push(k);
    }
    stay.sort_by_key(|k| std::cmp::Reverse(k.used));
    let mut hidden: std::collections::HashMap<String, usize> = Default::default();
    let mut out = Vec::new();
    for k in stay {
        if showing.contains(&k.block) {
            out.push(k);
            continue;
        }
        let n = hidden.entry(k.window.clone()).or_default();
        *n += 1;
        if *n > KEEP {
            close.push(k.block);
        } else {
            out.push(k);
        }
    }
    out.extend(others);
    (out, close)
}

/// Updates kept viewer entries for `window` after `session.transfer_window` moves it to
/// `to_session`. Detached panes left in `from_session` are pruned once `from_session` closes.
pub fn rehome(from_session: &str, window: &str, to_session: &str) {
    let mut kept = load();
    if rehome_entries(&mut kept, from_session, window, to_session) {
        save(&kept);
    }
}

fn rehome_entries(kept: &mut [Kept], from_session: &str, window: &str, to_session: &str) -> bool {
    let mut changed = false;
    for entry in kept {
        if entry.session == from_session && entry.window == window {
            entry.session = to_session.to_string();
            changed = true;
        }
    }
    changed
}

/// The thread's kept panes, most recently shown first.
pub fn for_thread(thread: &str) -> Vec<Kept> {
    let mut kept: Vec<Kept> = load()
        .into_iter()
        .filter(|k| k.thread.as_deref() == Some(thread))
        .collect();
    kept.sort_by_key(|k| std::cmp::Reverse(k.used));
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(block: &str, window: &str, used: u64) -> Kept {
        Kept {
            block: block.into(),
            session: "s".into(),
            window: window.into(),
            thread: None,
            id: block.into(),
            title: block.into(),
            used,
        }
    }

    #[test]
    fn keeps_the_most_recent_and_closes_the_rest() {
        let kept: Vec<Kept> = (0..7).map(|i| k(&format!("b{i}"), "w", i)).collect();
        let alive: HashSet<String> = (0..7).map(|i| format!("b{i}")).collect();
        let windows = HashSet::from(["w".to_string()]);
        let showing = HashSet::from(["b6".to_string()]);
        let (stay, close) = prune("s", kept, &alive, &windows, &showing);
        let stay: Vec<&str> = stay.iter().map(|k| k.block.as_str()).collect();
        assert_eq!(stay, ["b6", "b5", "b4", "b3", "b2"]);
        assert_eq!(close, ["b1", "b0"]);
    }

    #[test]
    fn forgets_gone_blocks_and_closes_orphans() {
        let kept = vec![k("gone", "w", 1), k("orphan", "closed", 2), k("ok", "w", 3)];
        let alive = HashSet::from(["orphan".to_string(), "ok".to_string()]);
        let windows = HashSet::from(["w".to_string()]);
        let (stay, close) = prune("s", kept, &alive, &windows, &HashSet::new());
        assert_eq!(stay.len(), 1);
        assert_eq!(close, ["orphan"]);
    }

    #[test]
    fn rehome_updates_only_matching_session_and_window() {
        let mut kept = vec![k("b1", "w1", 1), k("b2", "w2", 2)];
        kept[1].session = "s2".into();
        assert!(rehome_entries(&mut kept, "s", "w1", "s-new"));
        assert!(!rehome_entries(&mut kept, "s", "w1", "s-new"));
        assert_eq!(kept[0].session, "s-new");
        assert_eq!(kept[1].session, "s2");
    }
}
