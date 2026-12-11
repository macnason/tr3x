//! The menu `/` opens in Reply: tr3x's commands, then the thread's provider commands and its
//! skills, as T3's composer lists them. Typing after the `/` filters, ranked the way T3 ranks
//! (exact, then prefix, word boundary, substring, fuzzy). Tab or Enter completes, Esc closes.
//! A `/word` later in the message lists only skills, whose `$name` T3 takes anywhere, and only
//! those the word starts or begins a part of, so a path like `/etc` rarely opens it.
//!
//! As in T3, a `$word` anywhere lists the skills alone (`$5` is money, not a skill), and an
//! `@word` the files and folders under the thread's folder whose path it matches, which T3's
//! server searches for (`projects.searchEntries`).
//!
//! What a pick puts in the input is what T3 puts there, and the message goes out as plain text
//! the same way: a provider command as `/name `, a skill as `$name `, which T3's server turns
//! into the provider's own skill call (ClaudeSkillDispatch.ts for Claude), and a file as a
//! Markdown link to it, which T3 shows as a chip and the agent reads as a path.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use serde_json::{Value, json};
use t3client::env::Env;
use t3client::models;

use crate::compose::Editor;
use crate::icons::{Icon, Painter};
use crate::picker::{Item, Menu};

/// Rows the menu shows at most; more scroll.
const ROWS: usize = 8;

/// T3's composer: how long typing rests before `@` searches, and the most it lists.
const SEARCH_WAIT: std::time::Duration = std::time::Duration::from_millis(120);
const SEARCH_LIMIT: usize = 80;

/// T3's client asks again for a folder's skills and commands after five minutes, or sooner
/// while the provider is still loading them.
const SNAPSHOT_STALE: std::time::Duration = std::time::Duration::from_secs(300);
const SNAPSHOT_PENDING: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// One of tr3x's own commands, run in Reply.
    Rex,
    /// The provider's slash command, sent to the agent.
    Command,
    Skill,
    /// A file or folder `@` found, by its path in the thread's folder.
    File,
    Folder,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub name: String,
    pub description: String,
    /// Shown dim after the cursor once completed, until you type.
    pub hint: Option<String>,
    /// A skill's other fields, which T3 also matches on.
    display: String,
    short: String,
    long: String,
    scope: String,
}

impl Entry {
    fn new(kind: Kind, name: &str, description: &str, hint: Option<&str>) -> Entry {
        Entry {
            kind,
            name: clean(name),
            description: clean(description),
            hint: hint.map(clean),
            display: String::new(),
            short: String::new(),
            long: String::new(),
            scope: String::new(),
        }
    }

    /// A file or folder, with its folder as the description, as T3's menu shows it.
    fn path(path: &str, kind: Kind) -> Entry {
        let folder = path.rfind('/').map_or("", |i| &path[..i]);
        let mut e = Entry::new(kind, "", folder, None);
        e.name = path.to_string();
        e
    }

    /// What the menu shows: a file by its name, a folder with a `/` after it.
    fn label(&self) -> String {
        let base = || clean(self.name.rsplit('/').next().unwrap_or(&self.name));
        match self.kind {
            Kind::File => base(),
            Kind::Folder => format!("{}/", base()),
            _ => self.name.clone(),
        }
    }

    /// What a pick puts in the input.
    fn insert(&self) -> String {
        match self.kind {
            Kind::Skill => format!("${} ", self.name),
            Kind::File | Kind::Folder => format!("{} ", file_link(&self.name)),
            _ => format!("/{} ", self.name),
        }
    }

    fn mark(&self) -> Icon {
        match self.kind {
            Kind::Rex => Icon::Text("›".into(), 4),
            Kind::Command => Icon::Text("/".into(), 8),
            Kind::Skill => Icon::Text("$".into(), 8),
            Kind::File | Kind::Folder => Icon::Text("@".into(), 8),
        }
    }
}

/// A path as T3's composer puts it in a message (serializeComposerFileLink): a Markdown link
/// named for the file, to the path with what Markdown would misread encoded.
fn file_link(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut label = String::new();
    for c in name.chars() {
        match c {
            '[' => label.push_str("&#91;"),
            ']' => label.push_str("&#93;"),
            '\\' | '*' | '_' | '~' | '&' | '`' | '<' => {
                label.push('\\');
                label.push(c);
            }
            c => label.push(c),
        }
    }
    // encodeURI's set, less what T3 encodes after it: ( ) & # ?
    let mut to = String::new();
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => to.push(b as char),
            b';' | b',' | b'/' | b':' | b'@' | b'=' | b'+' | b'$' | b'-' | b'_' | b'.' | b'!'
            | b'~' | b'*' | b'\'' => to.push(b as char),
            _ => to.push_str(&format!("%{b:02X}")),
        }
    }
    let dot = if needs_dot(path) { "./" } else { "" };
    format!("[{label}]({dot}{to})")
}

const EXTENSIONLESS_FILE_NAMES: &[&str] = &[
    "Makefile",
    "makefile",
    "GNUmakefile",
    "Dockerfile",
    "Containerfile",
    "Justfile",
    "justfile",
    "Rakefile",
    "Gemfile",
    "Procfile",
    "Brewfile",
    "Caddyfile",
    "Vagrantfile",
    "Jenkinsfile",
    "Podfile",
    "Fastfile",
    "BUILD",
    "WORKSPACE",
    "LICENSE",
    "LICENCE",
    "COPYING",
    "NOTICE",
    "AUTHORS",
    "CONTRIBUTORS",
    "CHANGELOG",
    "README",
    "CODEOWNERS",
];

fn is_word_or_mark(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(
            c,
            '\u{0300}'..='\u{036F}'
                | '\u{1AB0}'..='\u{1AFF}'
                | '\u{1DC0}'..='\u{1DFF}'
                | '\u{20D0}'..='\u{20FF}'
                | '\u{FE20}'..='\u{FE2F}'
        )
}

fn is_path_char(c: char, allow_at: bool) -> bool {
    is_word_or_mark(c)
        || matches!(c, '.' | '_' | '$' | '+' | '(' | ')' | '[' | ']' | '-')
        || (allow_at && c == '@')
}

fn is_path_segment(s: &str, allow_at: bool) -> bool {
    !s.is_empty()
        && !s.starts_with(' ')
        && !s.ends_with(' ')
        && s.chars().all(|c| c == ' ' || is_path_char(c, allow_at))
}

fn strip_position_suffix(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = bytes.len();
    while i > 0 && bytes[i - 1].is_ascii_digit() {
        i -= 1;
    }
    if i == bytes.len() || i == 0 {
        return s;
    }
    match bytes[i - 1] {
        b':' => {
            let single = &s[..i - 1];
            let mut j = i - 1;
            while j > 0 && bytes[j - 1].is_ascii_digit() {
                j -= 1;
            }
            if j < i - 1 && j > 0 && bytes[j - 1] == b':' {
                &s[..j - 1]
            } else {
                single
            }
        }
        b'-' => {
            let mut j = i - 1;
            while j > 0 && bytes[j - 1].is_ascii_digit() {
                j -= 1;
            }
            if j < i - 1 && j > 0 && bytes[j - 1] == b':' {
                &s[..j - 1]
            } else {
                s
            }
        }
        _ => s,
    }
}

fn is_relative_file_path(authored: &str) -> bool {
    let Some((prefix, last)) = authored.rsplit_once('/') else {
        return false;
    };
    prefix.split('/').all(|seg| is_path_segment(seg, true))
        && (last.is_empty() || is_path_segment(strip_position_suffix(last), true))
}

fn is_relative_file_name(base: &str) -> bool {
    let Some((stem, ext)) = base.rsplit_once('.') else {
        return false;
    };
    is_path_segment(stem, false)
        && !ext.is_empty()
        && ext
            .chars()
            .all(|c| is_word_or_mark(c) || matches!(c, '_' | '-'))
}

fn recognizes_relative(authored: &str) -> bool {
    let base = strip_position_suffix(authored);
    if base
        .split(['/', '\\'])
        .any(|seg| seg == "…" || (seg.len() >= 3 && seg.bytes().all(|b| b == b'.')))
    {
        return false;
    }
    if base.starts_with("~/") || base.starts_with("./") || base.starts_with("../") {
        return true;
    }
    if EXTENSIONLESS_FILE_NAMES.contains(&base) {
        return true;
    }
    is_relative_file_path(authored) || is_relative_file_name(base)
}

fn recognizes_relative_link(path: &str) -> bool {
    recognizes_relative(path)
        || (path.contains('\\') && recognizes_relative(&path.replace('\\', "/")))
}

/// Whether T3 needs `./` before `path` so `parseMarkdownFileLink` parses the encoded link as
/// a workspace file rather than a scheme or plain word (T3's `needsDotSlashPrefix`).
fn needs_dot(path: &str) -> bool {
    let rooted = path.starts_with(['/', '\\'])
        || (path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && matches!(path.as_bytes().get(1..3), Some(b":\\" | b":/")));
    if path.is_empty() || rooted {
        return false;
    }
    let scheme = path.split_once(':').is_some_and(|(s, _)| {
        s.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    });
    if scheme {
        return true;
    }
    !recognizes_relative_link(path)
}

/// `$5`, `$9.99` and `$10k` are money, not skills (T3's isCurrencyAmountQuery).
fn is_amount(word: &str) -> bool {
    let w = word.strip_prefix('.').unwrap_or(word);
    let Some(rest) = w.strip_prefix(|c: char| c.is_ascii_digit()) else {
        return false;
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit() || ",._".contains(c));
    let rest = rest
        .strip_prefix(|c: char| "kKmMbBtT".contains(c))
        .or_else(|| {
            let exp = rest.strip_prefix(['e', 'E'])?;
            let after = exp.trim_start_matches(|c: char| c.is_ascii_digit());
            (after.len() < exp.len()).then_some(after)
        })
        .unwrap_or(rest);
    rest.chars().all(|c| ".,;:!?)".contains(c))
}

type Wake = Arc<dyn Fn() + Send + Sync>;

type SnapshotKey = (String, String);

/// The folder snapshots asked of T3, by provider instance and folder: each with the count it
/// arrived at, and when each folder may be asked again.
#[derive(Default)]
struct Snapshots {
    held: HashMap<SnapshotKey, (Value, u64)>,
    next: HashMap<SnapshotKey, std::time::Instant>,
    count: u64,
}

impl Snapshots {
    fn version(&self, key: &SnapshotKey) -> u64 {
        self.held.get(key).map_or(0, |(_, v)| *v)
    }
}

/// Times a folder is asked again while its provider is still loading or the call fails.
const SNAPSHOT_TRIES: usize = 10;

fn is_pending(snapshot: &Value) -> bool {
    snapshot["slashCommandsPending"] == true || snapshot["modelsPending"] == true
}

/// The folder's snapshot in a `server.refreshProviders` answer.
fn snapshot_in(answer: &Value, (instance, cwd): &SnapshotKey) -> Option<Value> {
    models::providers(answer)
        .iter()
        .find(|p| p["instanceId"].as_str() == Some(instance))?["workspaceSnapshots"]
        .as_array()?
        .iter()
        .find(|s| s["cwd"].as_str() == Some(cwd))
        .cloned()
}

/// Whether the config already lists the provider's skills, as T3 before 0.1.15 sends them, so
/// there's no need to ask for the folder's.
fn config_has_skills(config: &Value, instance: &str, cwd: &str) -> bool {
    let has = |v: &Value| v["skills"].as_array().is_some_and(|s| !s.is_empty());
    models::providers(config)
        .iter()
        .find(|p| p["instanceId"].as_str() == Some(instance))
        .is_some_and(|p| {
            has(p)
                || p["workspaceSnapshots"].as_array().is_some_and(|all| {
                    all.iter()
                        .any(|s| s["cwd"].as_str() == Some(cwd) && has(s) && !is_pending(s))
                })
        })
}

/// What `@` last found: the folder and words it searched for, the paths, and a count that
/// goes up with each answer.
#[derive(Default)]
struct Found {
    key: (String, String),
    paths: Vec<(String, Kind)>,
    count: u64,
}

/// The paths in a `projects.searchEntries` answer, in its order.
fn paths(answer: &Value) -> Vec<(String, Kind)> {
    answer["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let path = e["path"].as_str().filter(|p| !p.is_empty())?;
            let kind = if e["kind"] == "directory" {
                Kind::Folder
            } else {
                Kind::File
            };
            Some((path.to_string(), kind))
        })
        .collect()
}

/// tr3x's commands, as compose runs them: actions.rs's, less those the thread's machine is too
/// old for. Without its capabilities yet, all of them.
fn ours(caps: &Value) -> Vec<Entry> {
    crate::actions::slashes()
        .filter(|(_, needs)| match needs {
            Some(cap) if caps.is_object() => caps[*cap] == true,
            _ => true,
        })
        .map(|(s, _)| Entry::new(Kind::Rex, s.name, s.description, s.hint))
        .collect()
}

/// The folder T3 lists a thread's commands and skills for: its worktree, else its project's
/// root (T3's composer passes the same as `gitCwd`).
fn cwd<'a>(thread: &'a Value, roots: &'a HashMap<String, String>) -> Option<&'a str> {
    thread["worktreePath"]
        .as_str()
        .filter(|p| !p.is_empty())
        .or_else(|| roots.get(thread["projectId"].as_str()?).map(String::as_str))
}

/// Provider-written text as one plain line, without controls that could redraw the pane.
fn clean(text: &str) -> String {
    t3client::transcript::plain(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// Everything `/` can invoke on `thread`, in T3's order: tr3x's commands, the provider's
/// commands, its skills. The workspace snapshot for the thread's folder wins over the
/// provider's own lists. Skills are the enabled, user-invocable ones, once each; a provider
/// command with a skill's name gives way to the skill, as in T3.
pub fn entries(
    config: &Value,
    thread: &Value,
    roots: &HashMap<String, String>,
    caps: &Value,
) -> Vec<Entry> {
    entries_with(config, thread, roots, caps, None)
}

fn instance(thread: &Value) -> &str {
    thread["modelSelection"]["instanceId"]
        .as_str()
        .or(thread["providerInstanceId"].as_str())
        .unwrap_or_default()
}

/// `entries`, with `fetched`, the snapshot asked of T3 for the thread's folder, winning over
/// the config's, which it is newer than: T3 keeps skills in the folder's snapshot and sends it
/// only to a client that asks.
fn entries_with(
    config: &Value,
    thread: &Value,
    roots: &HashMap<String, String>,
    caps: &Value,
    fetched: Option<&Value>,
) -> Vec<Entry> {
    let mut out = ours(caps);
    let instance = instance(thread);
    let Some(provider) = models::providers(config)
        .iter()
        .find(|p| p["instanceId"].as_str() == Some(instance))
    else {
        return out;
    };
    let snapshot = fetched.or_else(|| {
        let cwd = cwd(thread, roots)?;
        provider["workspaceSnapshots"]
            .as_array()?
            .iter()
            .find(|s| s["cwd"].as_str() == Some(cwd))
    });
    let list = |field: &str| -> Vec<Value> {
        snapshot
            .and_then(|s| s[field].as_array())
            .or(provider[field].as_array())
            .cloned()
            .unwrap_or_default()
    };
    let mut seen = std::collections::HashSet::new();
    let skills: Vec<Entry> = list("skills")
        .iter()
        .filter(|s| s["enabled"] == true && s["userInvocable"] != false)
        .filter_map(|s| {
            let name = s["name"].as_str()?;
            seen.insert(key(name)).then(|| {
                let short = s["shortDescription"].as_str().unwrap_or_default();
                let long = s["description"].as_str().unwrap_or_default();
                let scope = s["scope"].as_str().unwrap_or_default();
                let description = if !short.is_empty() {
                    short.to_string()
                } else if !long.is_empty() {
                    long.to_string()
                } else if !scope.is_empty() {
                    format!("{scope} skill")
                } else {
                    String::new()
                };
                let mut e = Entry::new(Kind::Skill, name, &description, None);
                e.display = s["displayName"].as_str().unwrap_or(name).to_lowercase();
                e.short = short.to_lowercase();
                e.long = long.to_lowercase();
                e.scope = scope.to_lowercase();
                e
            })
        })
        .collect();
    let mut commands = std::collections::HashSet::new();
    // T3's `/clear` replaces the provider's, which would end a session T3 still treats as live.
    let ours_clear = out.iter().any(|e| e.kind == Kind::Rex && e.name == "clear");
    let replaced = |name: &str| ours_clear && key(name) == "clear";
    for c in list("slashCommands") {
        let Some(name) = c["name"].as_str() else {
            continue;
        };
        if seen.contains(&key(name)) || replaced(name) || !commands.insert(key(name)) {
            continue;
        }
        let hint = c["input"]["hint"].as_str();
        let description = c["description"].as_str().or(hint).unwrap_or_default();
        out.push(Entry::new(Kind::Command, name, description, hint));
    }
    out.extend(skills);
    out
}

/// T3's `scoreQueryMatch`: lower is better, `None` is no match. Shorter values rank higher among
/// the same kind of match.
#[derive(Default, Clone, Copy)]
struct Bases {
    exact: usize,
    prefix: Option<usize>,
    boundary: Option<usize>,
    includes: Option<usize>,
    fuzzy: Option<usize>,
}

fn score(value: &str, query: &str, b: Bases, markers: &[char]) -> Option<usize> {
    if value.is_empty() || query.is_empty() {
        return None;
    }
    let (v, q): (Vec<char>, Vec<char>) = (value.chars().collect(), query.chars().collect());
    let extra = v.len().saturating_sub(q.len()).min(64);
    if v == q {
        return Some(b.exact);
    }
    if let Some(base) = b.prefix
        && v.starts_with(&q)
    {
        return Some(base + extra);
    }
    let find =
        |from: usize| (from..=v.len().saturating_sub(q.len())).find(|&i| v[i..].starts_with(&q));
    if let Some(base) = b.boundary
        && let Some(at) = (0..v.len())
            .filter(|&i| markers.contains(&v[i]) && v[i + 1..].starts_with(&q))
            .map(|i| i + 1)
            .next()
    {
        return Some(base + at * 2 + extra);
    }
    if let Some(base) = b.includes
        && v.len() >= q.len()
        && let Some(at) = find(0)
    {
        return Some(base + at * 2 + extra);
    }
    let base = b.fuzzy?;
    // In order, not necessarily together: earlier, tighter and shorter is better.
    let (mut n, mut first, mut last, mut gaps) = (0, None, 0, 0);
    for (i, c) in v.iter().enumerate() {
        if *c != q[n] {
            continue;
        }
        if first.is_some() {
            gaps += i - last - 1;
        }
        first.get_or_insert(i);
        last = i;
        n += 1;
        if n == q.len() {
            let first = first.unwrap_or(0);
            let span = i - first + 1 - q.len();
            return Some(base + first * 2 + gaps * 3 + span + extra);
        }
    }
    None
}

const NAME: [char; 3] = ['-', '_', '/'];
const WORDS: [char; 4] = [' ', '-', '_', '/'];

fn name_score(name: &str, query: &str) -> Option<usize> {
    let b = Bases {
        exact: 0,
        prefix: Some(2),
        boundary: Some(4),
        includes: Some(6),
        fuzzy: Some(100),
    };
    score(name, query, b, &NAME)
}

fn text_score(text: &str, query: &str, base: usize) -> Option<usize> {
    let b = Bases {
        exact: base,
        prefix: Some(base + 2),
        boundary: Some(base + 4),
        includes: Some(base + 6),
        fuzzy: None,
    };
    score(text, query, b, &WORDS)
}

/// How well `entry` matches `query` (lowercase, without the `/`), as T3 scores it.
fn rank_of(entry: &Entry, query: &str) -> Option<usize> {
    if entry.kind != Kind::Skill {
        return [
            name_score(&entry.name.to_lowercase(), query),
            text_score(&entry.description.to_lowercase(), query, 20),
        ]
        .into_iter()
        .flatten()
        .min();
    }
    if query == "skill" {
        return Some(0);
    }
    let q = query.strip_prefix("skill:").unwrap_or(query);
    if q.is_empty() {
        return Some(0);
    }
    let display = Bases {
        exact: 1,
        prefix: Some(3),
        boundary: Some(5),
        includes: Some(7),
        fuzzy: Some(110),
    };
    let scope = Bases {
        exact: 40,
        prefix: Some(42),
        includes: Some(44),
        ..Bases::default()
    };
    [
        name_score(&entry.name.to_lowercase(), q),
        score(&entry.display, q, display, &WORDS),
        text_score(&entry.short, q, 20),
        text_score(&entry.long, q, 30),
        score(&entry.scope, q, scope, &WORDS),
    ]
    .into_iter()
    .flatten()
    .min()
    .or_else(|| "skill".starts_with(query).then_some(usize::MAX))
}

/// The entries matching `query`, best first; all of them in order when it's empty. Ties go to
/// tr3x's commands, then provider commands, then skills, then by name.
pub fn rank(entries: &[Entry], query: &str) -> Vec<usize> {
    let query = query.trim().trim_start_matches('/').to_lowercase();
    if query.is_empty() {
        return (0..entries.len()).collect();
    }
    let mut hits: Vec<(usize, u8, String, usize)> = entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let kind = match e.kind {
                Kind::Rex => 0,
                Kind::Command => 1,
                Kind::Skill => 2,
                Kind::File | Kind::Folder => 3,
            };
            Some((rank_of(e, &query)?, kind, e.name.to_lowercase(), i))
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(.., i)| i).collect()
}

/// The skills whose name `query` starts, or starts a part of, for a `/word` mid-message.
pub fn rank_inline(entries: &[Entry], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    let b = Bases {
        exact: 0,
        prefix: Some(2),
        boundary: Some(4),
        ..Bases::default()
    };
    let mut hits: Vec<(usize, String, usize)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.kind == Kind::Skill)
        .filter_map(|(i, e)| {
            let name = e.name.to_lowercase();
            Some((score(&name, &query, b, &NAME)?, name, i))
        })
        .collect();
    hits.sort();
    hits.into_iter().map(|(.., i)| i).collect()
}

/// The `/word`, `$word` or `@word` the cursor is in: where it starts, its first character and
/// the word after that. At the start of the input or after a space; a `/word` with another `/`
/// in it is a path, and a `$word` that's an amount is money.
fn query(editor: &Editor) -> Option<(usize, char, String)> {
    let text = &editor.text;
    let cursor = editor.cursor.min(text.len());
    let start = text[..cursor]
        .iter()
        .rposition(|c| c.is_whitespace())
        .map_or(0, |i| i + 1);
    if cursor == start {
        return None;
    }
    let mark = text[start];
    let end = start + word_end(&text[start..]);
    let word: String = text[start + 1..end].iter().collect();
    let menu = match mark {
        // Mid-message, a lone `/` is just a slash.
        '/' => !word.contains('/') && (start == 0 || !word.is_empty()),
        '$' => !is_amount(&word),
        '@' => true,
        _ => false,
    };
    menu.then_some((start, mark, word))
}

fn word_end(text: &[char]) -> usize {
    text.iter()
        .position(|c| c.is_whitespace())
        .unwrap_or(text.len())
}

/// What a key did with the menu open.
pub enum Key {
    /// Not the menu's: the input takes it.
    Pass,
    Done,
    /// Enter on what's already typed: send it.
    Send,
}

#[derive(Default)]
pub struct Slash {
    entries: Vec<Entry>,
    menu: Menu,
    /// Where the `/word` starts, its first character and the word the menu was ranked for;
    /// `None` while closed.
    open: Option<(usize, char, String)>,
    /// The input Esc closed the menu on. It stays closed until the input changes.
    closed_on: Option<String>,
    /// The input right after a completion, and the hint shown while it's unchanged.
    hint: Option<(String, String)>,
    /// A provider command picked that shares a tr3x command's name: it goes to the agent.
    theirs: Option<String>,
    /// Project roots by id, for threads without a worktree, from the shell the pane reads.
    roots: Arc<Mutex<HashMap<String, String>>>,
    /// Whether tr3x's own commands are listed: not before there's a thread to run them on.
    no_rex: bool,
    /// The machine `@` asks for paths, and what to call when it answers, so the pane draws.
    /// Without one, `@` lists nothing.
    searcher: Option<(Arc<Env>, Wake)>,
    found: Arc<Mutex<Found>>,
    /// The search under way or done for the `@word` open, by folder and words.
    searching: Option<((String, String), tokio::task::AbortHandle)>,
    /// The `found.count` the menu shows.
    shown: u64,
    /// The folder the currently open `@` menu was built for.
    at_cwd: Option<String>,
    /// Incremented when searches stop or the client changes so cancelled tasks don't write.
    search_seq: Arc<AtomicU64>,
    snapshots: Arc<Mutex<Snapshots>>,
    /// The `snapshots.count` the entries were built from.
    loaded: u64,
}

impl Slash {
    pub fn new() -> Slash {
        Slash::default()
    }

    /// Lets `@` search `client` for paths, and calls `wake` with each answer.
    pub fn search_with(&mut self, client: Arc<Env>, wake: impl Fn() + Send + Sync + 'static) {
        self.searcher = Some((client, Arc::new(wake)));
    }

    /// Another machine to search, as before.
    pub fn set_client(&mut self, client: Arc<Env>) {
        if let Some((c, _)) = self.searcher.as_mut() {
            *c = client;
        }
        self.stop_search();
        if let Ok(mut found) = self.found.lock() {
            found.key = (String::new(), String::new());
            found.paths.clear();
            found.count += 1;
        }
        self.snapshots = Arc::default();
        self.loaded = 0;
        self.open = None;
    }

    /// Asks T3 for the skills and commands of the thread's folder, as its own client does:
    /// `server.getConfig` carries none of a folder's skills until a client has asked.
    /// Skipped when the config already lists skills, as T3 before 0.1.15 sends them.
    fn refresh(&mut self, thread: &Value, config: Option<&Value>) {
        let Some((client, wake)) = self.searcher.clone() else {
            return;
        };
        let Some(key) = self.key_for(thread) else {
            return;
        };
        if config.is_some_and(|c| config_has_skills(c, &key.0, &key.1)) {
            return;
        }
        {
            let Ok(mut held) = self.snapshots.lock() else {
                return;
            };
            let now = std::time::Instant::now();
            if held.next.get(&key).is_some_and(|at| now < *at) {
                return;
            }
            // Held off while the call is out; the task sets when to ask next.
            held.next.insert(key.clone(), now + SNAPSHOT_STALE);
        }
        // Dropped with the client: a task for an old one stops writing.
        let snapshots = Arc::downgrade(&self.snapshots);
        tokio::spawn(async move {
            let payload = json!({"instanceId": key.0, "cwd": key.1});
            for _ in 0..SNAPSHOT_TRIES {
                let answer = client
                    .call("server.refreshProviders", payload.clone())
                    .await;
                let snapshot = answer.ok().and_then(|a| snapshot_in(&a, &key));
                let Some(snapshots) = snapshots.upgrade() else {
                    return;
                };
                let pending = snapshot.as_ref().is_none_or(is_pending);
                if let Some(snapshot) = snapshot {
                    let Ok(mut held) = snapshots.lock() else {
                        return;
                    };
                    held.count += 1;
                    let count = held.count;
                    held.held.insert(key.clone(), (snapshot, count));
                    drop(held);
                    wake();
                }
                if !pending {
                    return;
                }
                drop(snapshots);
                tokio::time::sleep(SNAPSHOT_PENDING).await;
            }
            // Still loading or failing: let the next render ask again soon.
            if let Some(snapshots) = snapshots.upgrade()
                && let Ok(mut held) = snapshots.lock()
            {
                held.next
                    .insert(key, std::time::Instant::now() + SNAPSHOT_PENDING);
            }
        });
    }

    /// The provider instance and folder a thread's snapshot is held under.
    fn key_for(&self, thread: &Value) -> Option<SnapshotKey> {
        let roots = self.roots.lock().ok()?;
        let instance = instance(thread);
        let cwd = cwd(thread, &roots)?;
        (!instance.is_empty()).then(|| (instance.to_string(), cwd.to_string()))
    }

    fn stop_search(&mut self) {
        self.search_seq.fetch_add(1, Ordering::Relaxed);
        if let Some((_, task)) = self.searching.take() {
            task.abort();
        }
    }

    /// Asks for the paths `query` matches under `cwd`, once typing rests, unless that's
    /// already asked.
    fn search(&mut self, cwd: &str, query: &str) {
        let key = (cwd.to_string(), query.to_string());
        if self.searching.as_ref().is_some_and(|(k, _)| *k == key) {
            return;
        }
        self.stop_search();
        let Some((client, wake)) = self.searcher.clone() else {
            return;
        };
        let found = self.found.clone();
        let search_seq = self.search_seq.clone();
        let seq = search_seq.load(Ordering::Relaxed);
        let asked = key.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(SEARCH_WAIT).await;
            let payload = json!({"cwd": asked.0, "query": asked.1, "limit": SEARCH_LIMIT});
            // A machine that can't search, or won't let this one read its files, lists none.
            let paths = client
                .call("projects.searchEntries", payload)
                .await
                .map(|v| paths(&v))
                .unwrap_or_default();
            if seq == search_seq.load(Ordering::Relaxed)
                && let Ok(mut found) = found.lock()
            {
                found.key = asked;
                found.paths = paths;
                found.count += 1;
                drop(found);
                wake();
            }
        });
        self.searching = Some((key, task.abort_handle()));
    }

    /// Fills the project roots from a snapshot of the machine's whole shell, for a pane with no
    /// shell of its own to read them from. The snapshot holds every thread, so it's large, and
    /// it's only asked for here.
    pub fn fetch_roots(&self, client: Arc<Env>) {
        let roots = self.roots.clone();
        tokio::spawn(async move {
            if let Ok(shell) = client.shell().await
                && let Ok(mut roots) = roots.lock()
            {
                roots.extend(shell.projects.iter().filter_map(|p| {
                    Some((
                        p["id"].as_str()?.to_string(),
                        p["workspaceRoot"].as_str()?.to_string(),
                    ))
                }));
            }
        });
    }

    /// The menu for a new thread's first message: the provider's commands and skills only.
    pub fn for_new(projects: &[Value]) -> Slash {
        let mut slash = Slash {
            no_rex: true,
            ..Slash::default()
        };
        slash.set_projects(projects);
        slash
    }

    /// The project roots, from the projects a shell lists.
    pub fn set_projects(&mut self, projects: &[Value]) {
        if let Ok(mut roots) = self.roots.lock() {
            *roots = projects
                .iter()
                .filter_map(|p| {
                    Some((
                        p["id"].as_str()?.to_string(),
                        p["workspaceRoot"].as_str()?.to_string(),
                    ))
                })
                .collect();
        }
    }

    /// Mid-message, a word no skill matches isn't a menu: it's likely a path. Nor is a `$` or
    /// `@` that lists nothing.
    pub fn is_open(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|(at, mark, _)| (*at == 0 && *mark == '/') || !self.menu.items.is_empty())
    }

    /// The rows the menu draws in while it's open.
    pub fn rows(&self) -> usize {
        if self.is_open() {
            self.menu.items.len().min(ROWS)
        } else {
            0
        }
    }

    /// Follows the input: opens on `/`, re-ranks as the word changes, closes past it.
    pub fn sync(
        &mut self,
        editor: &Editor,
        config: Option<&Value>,
        thread: Option<&Value>,
        caps: &Value,
    ) {
        let text = editor.string();
        if self.closed_on.as_ref().is_some_and(|c| *c != text) {
            self.closed_on = None;
        }
        if self.hint.as_ref().is_some_and(|(t, _)| *t != text) {
            self.hint = None;
        }
        if let Some(name) = &self.theirs
            && !text.starts_with(&format!("/{name}"))
        {
            self.theirs = None;
        }
        let q = query(editor).filter(|_| self.closed_on.is_none());
        let Some(q) = q else {
            self.open = None;
            self.at_cwd = None;
            self.stop_search();
            return;
        };
        let ranked = if q.1 == '@' {
            let roots = self.roots.lock().map(|r| r.clone()).unwrap_or_default();
            let cwd = thread.and_then(|t| cwd(t, &roots)).map(str::to_string);
            let words: String = q.2.trim().chars().take(256).collect();
            if let Some(cwd) = &cwd {
                self.search(cwd, &words);
            } else {
                self.stop_search();
            }
            let Ok(found) = self.found.lock() else {
                return;
            };
            if self.open.as_ref() == Some(&q) && self.at_cwd == cwd && self.shown == found.count {
                return;
            }
            self.at_cwd = cwd.clone();
            self.shown = found.count;
            // Require both folder and query to match so stale results are never listed or picked.
            self.entries = match &cwd {
                Some(cwd) if found.key.0 == *cwd && found.key.1 == words => found
                    .paths
                    .iter()
                    .map(|(p, kind)| Entry::path(p, *kind))
                    .collect(),
                _ => Vec::new(),
            };
            drop(found);
            (0..self.entries.len()).collect()
        } else {
            self.at_cwd = None;
            if let Some(thread) = thread {
                self.refresh(thread, config);
            }
            let key = thread.and_then(|t| self.key_for(t));
            let (loaded, fetched) = key
                .as_ref()
                .and_then(|k| {
                    let held = self.snapshots.lock().ok()?;
                    Some((held.version(k), held.held.get(k).map(|(s, _)| s.clone())))
                })
                .unwrap_or_default();
            if self.open.as_ref() == Some(&q) && self.loaded == loaded {
                return;
            }
            self.stop_search();
            // The same menu, rebuilt for a snapshot that arrived: keep the row picked.
            let keep = (self.open.as_ref() == Some(&q))
                .then(|| self.selected().map(|e| (e.kind, e.name.clone())))
                .flatten();
            if self.loaded != loaded
                || self
                    .open
                    .as_ref()
                    .is_none_or(|(at, mark, _)| (*at, *mark) != (q.0, q.1))
            {
                self.loaded = loaded;
                let roots = self.roots.lock().map(|r| r.clone()).unwrap_or_default();
                self.entries = match (config, thread) {
                    (Some(c), Some(t)) => entries_with(c, t, &roots, caps, fetched.as_ref()),
                    _ => entries(&Value::Null, &Value::Null, &roots, caps),
                };
                if self.no_rex {
                    self.entries.retain(|e| e.kind != Kind::Rex);
                }
                if q.1 == '$' {
                    self.entries.retain(|e| e.kind == Kind::Skill);
                }
            }
            let ranked = if q.0 == 0 || (q.1 == '$' && q.2.is_empty()) {
                rank(&self.entries, &q.2)
            } else {
                rank_inline(&self.entries, &q.2)
            };
            if let Some((kind, name)) = keep {
                self.build(ranked, q);
                if let Some(at) = self.menu.items.iter().position(|i| {
                    i.id.parse::<usize>()
                        .ok()
                        .and_then(|i| self.entries.get(i))
                        .is_some_and(|e| e.kind == kind && e.name == name)
                }) {
                    self.menu.selected = at;
                }
                return;
            }
            ranked
        };
        self.build(ranked, q);
    }

    fn build(&mut self, ranked: Vec<usize>, q: (usize, char, String)) {
        let items = ranked
            .into_iter()
            .map(|i| {
                let e = &self.entries[i];
                let mut item = Item::new(i.to_string(), e.label());
                item.detail = e.description.clone();
                item.icon = Some(e.mark());
                item
            })
            .collect::<Vec<_>>();
        self.menu = Menu::new(items, None);
        self.open = Some(q);
    }

    fn selected(&self) -> Option<&Entry> {
        let item = self.menu.items.get(self.menu.selected)?;
        self.entries.get(item.id.parse::<usize>().ok()?)
    }

    /// Replaces the `/word` with the entry's text.
    fn complete(&mut self, editor: &mut Editor, index: usize) {
        let Some(entry) = self.entries.get(index).cloned() else {
            return;
        };
        let start = self.open.as_ref().map_or(0, |(at, ..)| *at);
        let end = start + word_end(&editor.text[start..]);
        let mut insert: Vec<char> = entry.insert().chars().collect();
        // Don't double the space that's already there.
        if editor.text.get(end) == Some(&' ') {
            insert.pop();
        }
        let at = start + insert.len() + usize::from(editor.text.get(end) == Some(&' '));
        editor.text.splice(start..end, insert);
        editor.cursor = at;
        self.theirs =
            (start == 0 && entry.kind == Kind::Command && crate::actions::is_slash(&entry.name))
                .then(|| entry.name.clone());
        self.hint = entry.hint.map(|h| (editor.string(), h));
        self.open = None;
    }

    pub fn key(&mut self, editor: &mut Editor, key: KeyEvent) -> Key {
        if !self.is_open() || self.menu.items.is_empty() {
            return Key::Pass;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.closed_on = Some(editor.string());
                self.open = None;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                self.menu.key(key);
            }
            KeyCode::Char('p' | 'n') if ctrl => {
                self.menu.key(key);
            }
            KeyCode::Tab | KeyCode::BackTab => {
                if let Some(Ok(i)) = self
                    .menu
                    .items
                    .get(self.menu.selected)
                    .map(|i| i.id.parse())
                {
                    self.complete(editor, i);
                }
            }
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
            {
                let Some(entry) = self.selected().cloned() else {
                    return Key::Pass;
                };
                let typed = editor.string();
                let index = self.menu.items[self.menu.selected].id.parse().unwrap_or(0);
                if entry.insert().trim_end() == typed.trim_end() {
                    self.complete(editor, index);
                    return Key::Send;
                }
                self.complete(editor, index);
            }
            _ => return Key::Pass,
        }
        Key::Done
    }

    /// Whether a mouse event lands on the menu.
    pub fn hits(&self, m: &MouseEvent) -> bool {
        self.is_open()
            && match m.kind {
                MouseEventKind::Down(MouseButton::Left) => self.menu.click(m.row).is_some(),
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => true,
                _ => false,
            }
    }

    /// A click picks the row; the wheel moves the selection.
    pub fn click(&mut self, editor: &mut Editor, m: &MouseEvent) {
        let last = self.menu.items.len().saturating_sub(1);
        match m.kind {
            MouseEventKind::ScrollUp => self.menu.selected = self.menu.selected.saturating_sub(1),
            MouseEventKind::ScrollDown => self.menu.selected = (self.menu.selected + 1).min(last),
            _ => {
                if let Some(Ok(i)) = self.menu.click(m.row).map(|id| id.parse()) {
                    self.complete(editor, i);
                }
            }
        }
    }

    /// Whether a line that starts with a tr3x command's name is the provider's command of that
    /// name, picked from the menu, so it goes to the agent.
    pub fn is_theirs(&self, line: &str) -> bool {
        self.theirs.as_ref().is_some_and(|name| {
            line.strip_prefix('/')
                .and_then(|l| l.split_whitespace().next())
                == Some(name.as_str())
        })
    }

    /// The hint to show after the cursor, while the input is as the completion left it.
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_ref().map(|(_, h)| h.as_str())
    }

    /// The screen rows (1-based) `draw` puts the menu on, next to the input's rows
    /// `top..=bottom` in a pane `rows` tall: above when it fits there, else below, else
    /// wherever there's more room. Empty while it's closed.
    pub fn covers(&self, (top, bottom): (usize, usize), rows: usize) -> std::ops::Range<usize> {
        if !self.is_open() || self.menu.items.is_empty() {
            return 0..0;
        }
        let want = self.menu.items.len().min(ROWS);
        let (above, below) = (top.saturating_sub(1), rows.saturating_sub(bottom));
        let (first, height) = if above >= want {
            (top - want, want)
        } else if below >= want {
            (bottom + 1, want)
        } else if above > below {
            (1, above)
        } else {
            (bottom + 1, below)
        };
        first..first + height
    }

    /// Draws the menu on the rows `covers` gives. `left` and `width` are the column.
    pub fn draw(
        &mut self,
        painter: &mut Painter,
        input: (usize, usize),
        rows: usize,
        left: usize,
        width: usize,
    ) -> String {
        let covered = self.covers(input, rows);
        let (first, height) = (covered.start, covered.len());
        if height == 0 {
            return String::new();
        }
        let lines = self.menu.lines(painter, (first - 1) as u16, width, height);
        lines
            .iter()
            .enumerate()
            .map(|(i, line)| format!("\x1b[{};1H\x1b[2K\x1b[{}G{line}", first + i, left + 1))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn names(entries: &[Entry], query: &str) -> Vec<String> {
        rank(entries, query)
            .into_iter()
            .map(|i| entries[i].name.clone())
            .collect()
    }

    fn config() -> Value {
        json!({"providers": [{
            "instanceId": "claude",
            "slashCommands": [
                {"name": "compact", "description": "Summarize the conversation", "input": {"hint": "<instructions>"}},
                {"name": "model", "description": "Set the model"},
                {"name": "review", "description": "Review code"},
                {"name": "review", "description": "Again"},
                {"name": "pdf", "description": "Skill as a command"}
            ],
            "skills": [
                {"name": "pdf", "description": "Read PDFs", "enabled": true},
                {"name": "pdf", "description": "Twice", "enabled": true},
                {"name": "off", "description": "Disabled", "enabled": false},
                {"name": "hidden", "description": "Not for users", "enabled": true, "userInvocable": false}
            ],
            "workspaceSnapshots": [{
                "cwd": "/repo",
                "slashCommands": [{"name": "deploy", "description": "Ship it"}],
                "skills": [{"name": "repo-skill", "description": "This repo's", "enabled": true}]
            }]
        }]})
    }

    fn thread(worktree: Option<&str>) -> Value {
        json!({"projectId": "p", "worktreePath": worktree, "modelSelection": {"instanceId": "claude"}})
    }

    /// T3 0.1.15 sends a provider's skills only in a folder's snapshot, which a client asks for.
    #[test]
    fn skills_come_from_the_snapshot_asked_for_when_the_config_has_none() {
        let mut config = config();
        config["providers"][0]["workspaceSnapshots"] = json!([]);
        config["providers"][0]["skills"] = json!([]);
        let mut roots = HashMap::new();
        roots.insert("p".to_string(), "/other".to_string());
        let t = thread(None);
        let skills = |e: &[Entry]| {
            e.iter()
                .filter(|e| e.kind == Kind::Skill)
                .map(|e| e.name.clone())
                .collect::<Vec<_>>()
        };
        assert!(skills(&entries(&config, &t, &roots, &Value::Null)).is_empty());

        let fetched = json!({
            "cwd": "/other",
            "slashCommands": [],
            "skills": [{"name": "pdf", "enabled": true}, {"name": "xlsx", "enabled": true}]
        });
        let e = entries_with(&config, &t, &roots, &Value::Null, Some(&fetched));
        assert_eq!(skills(&e), ["pdf", "xlsx"]);

        // A fetched snapshot is newer than the config's, even one for the same folder.
        config["providers"][0]["workspaceSnapshots"] =
            json!([{"cwd": "/other", "slashCommandsPending": true, "skills": []}]);
        let e = entries_with(&config, &t, &roots, &Value::Null, Some(&fetched));
        assert_eq!(skills(&e), ["pdf", "xlsx"]);
    }

    #[test]
    fn reads_the_folders_snapshot_from_a_refresh_answer() {
        let answer = json!({"providers": [
            {"instanceId": "codex", "workspaceSnapshots": [{"cwd": "/repo", "skills": []}]},
            {"instanceId": "claude", "workspaceSnapshots": [
                {"cwd": "/elsewhere", "skills": []},
                {"cwd": "/repo", "skills": [{"name": "pdf"}]}
            ]}
        ]});
        let key = ("claude".to_string(), "/repo".to_string());
        assert_eq!(
            snapshot_in(&answer, &key).unwrap()["skills"][0]["name"],
            "pdf"
        );
        let missing = ("claude".to_string(), "/nope".to_string());
        assert!(snapshot_in(&answer, &missing).is_none());
        assert!(snapshot_in(&Value::Null, &key).is_none());
    }

    /// T3 before 0.1.15 sends skills in the config: no need to ask, and no re-probing it.
    #[test]
    fn asks_only_when_the_config_has_no_skills() {
        let mut config = config();
        assert!(config_has_skills(&config, "claude", "/repo"));
        config["providers"][0]["skills"] = json!([]);
        assert!(config_has_skills(&config, "claude", "/repo"));
        assert!(!config_has_skills(&config, "claude", "/other"));
        config["providers"][0]["workspaceSnapshots"][0]["slashCommandsPending"] = json!(true);
        assert!(!config_has_skills(&config, "claude", "/repo"));
        assert!(!config_has_skills(&config, "codex", "/repo"));
    }

    #[test]
    fn a_snapshot_arriving_rebuilds_the_open_menu_and_keeps_the_row_picked() {
        let mut config = config();
        config["providers"][0]["workspaceSnapshots"] = json!([]);
        config["providers"][0]["skills"] = json!([]);
        let t = thread(None);
        let mut s = Slash::for_new(&[json!({"id": "p", "workspaceRoot": "/other"})]);
        let mut ed = typed("$");
        s.sync(&ed, Some(&config), Some(&t), &Value::Null);
        assert!(s.menu.items.is_empty());

        let arrive = |s: &Slash, cwd: &str, skills: Value| {
            let mut held = s.snapshots.lock().unwrap();
            held.count += 1;
            let count = held.count;
            let key = ("claude".to_string(), cwd.to_string());
            held.held
                .insert(key, (json!({"cwd": cwd, "skills": skills}), count));
        };
        let skill = |name: &str| json!({"name": name, "enabled": true});
        arrive(&s, "/other", json!([skill("alpha"), skill("beta")]));
        s.sync(&ed, Some(&config), Some(&t), &Value::Null);
        assert_eq!(s.menu.items.len(), 2);
        s.key(&mut ed, press(KeyCode::Down));
        assert_eq!(s.selected().unwrap().name, "beta");

        // Another folder's answer leaves the menu as it is.
        arrive(&s, "/elsewhere", json!([skill("gamma")]));
        s.sync(&ed, Some(&config), Some(&t), &Value::Null);
        assert_eq!(s.menu.items.len(), 2);
        assert_eq!(s.selected().unwrap().name, "beta");

        // This folder's adds a row above the picked one; the pick stays.
        arrive(
            &s,
            "/other",
            json!([skill("aardvark"), skill("alpha"), skill("beta")]),
        );
        s.sync(&ed, Some(&config), Some(&t), &Value::Null);
        assert_eq!(s.menu.items.len(), 3);
        assert_eq!(s.selected().unwrap().name, "beta");
    }

    #[test]
    fn lists_rex_then_commands_then_skills_once_each() {
        let e = entries(&config(), &thread(None), &HashMap::new(), &Value::Null);
        let kinds: Vec<(Kind, &str)> = e[ours(&Value::Null).len()..]
            .iter()
            .map(|e| (e.kind, e.name.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (Kind::Command, "compact"),
                (Kind::Command, "model"),
                (Kind::Command, "review"),
                (Kind::Skill, "pdf"),
            ]
        );
        assert_eq!(
            e[ours(&Value::Null).len()].hint.as_deref(),
            Some("<instructions>")
        );
    }

    #[test]
    fn the_threads_workspace_wins() {
        let roots = HashMap::from([("p".to_string(), "/repo".to_string())]);
        for (t, roots) in [
            (thread(Some("/repo")), HashMap::new()),
            (thread(None), roots),
        ] {
            let e = entries(&config(), &t, &roots, &Value::Null);
            let theirs: Vec<&str> = e[ours(&Value::Null).len()..]
                .iter()
                .map(|e| e.name.as_str())
                .collect();
            assert_eq!(theirs, vec!["deploy", "repo-skill"]);
        }
        // Another folder falls back to the provider's lists.
        let e = entries(
            &config(),
            &thread(Some("/elsewhere")),
            &HashMap::new(),
            &Value::Null,
        );
        assert!(e.iter().any(|e| e.name == "compact"));
        // An unknown provider leaves tr3x's own.
        let e = entries(
            &config(),
            &json!({"modelSelection": {"instanceId": "x"}}),
            &HashMap::new(),
            &Value::Null,
        );
        assert_eq!(e.len(), ours(&Value::Null).len());
    }

    #[test]
    fn ranks_exact_then_prefix_then_the_rest() {
        let e = entries(&config(), &thread(None), &HashMap::new(), &Value::Null);
        // Both models: tr3x's first.
        let m = rank(&e, "model");
        assert_eq!((e[m[0]].kind, e[m[1]].kind), (Kind::Rex, Kind::Command));
        // Shorter prefix matches first, then by kind and name.
        assert_eq!(names(&e, "s")[..4], ["stop", "steer", "settle", "snooze"]);
        assert_eq!(names(&e, "/sett")[0], "settle");
        // Fuzzy: in order, not together.
        assert_eq!(names(&e, "cpt"), ["compact"]);
        assert!(names(&e, "zzz").is_empty());
        // A skill matches on its description, after any name match.
        assert_eq!(names(&e, "pdfs"), ["pdf"]);
        assert_eq!(names(&e, "skill:pd"), ["pdf"]);
        assert_eq!(names(&e, "").len(), e.len());
    }

    #[test]
    fn three_hundred_rank_fast() {
        let mut e = entries(&config(), &thread(None), &HashMap::new(), &Value::Null);
        for i in 0..300 {
            let mut skill = Entry::new(
                Kind::Skill,
                &format!("skill-number-{i}"),
                "A long description of what this skill does for the agent when asked",
                None,
            );
            skill.long = skill.description.to_lowercase();
            e.push(skill);
        }
        let start = std::time::Instant::now();
        for q in ["s", "sk", "skn", "number-29", "agent"] {
            assert!(!rank(&e, q).is_empty());
        }
        // 50ms in a release build; a debug build on a busy machine is several times slower.
        let limit = if cfg!(debug_assertions) { 500 } else { 50 };
        assert!(start.elapsed() < std::time::Duration::from_millis(limit));
    }

    fn typed(text: &str) -> Editor {
        let mut e = Editor::default();
        e.insert(text);
        e
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn a_new_thread_lists_the_project_folders_commands_without_rexs() {
        let config = config();
        let thread = json!({"projectId": "p", "modelSelection": {"instanceId": "claude"}});
        let mut s = Slash::for_new(&[json!({"id": "p", "workspaceRoot": "/repo"})]);
        s.sync(&typed("/"), Some(&config), Some(&thread), &Value::Null);
        let listed: Vec<&str> = s.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(listed, vec!["deploy", "repo-skill"]);
    }

    #[test]
    fn opens_on_slash_completes_and_closes() {
        let (config, thread) = (config(), thread(None));
        let mut s = Slash::default();
        let mut ed = typed("/comp");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(s.is_open());
        assert!(matches!(s.key(&mut ed, press(KeyCode::Tab)), Key::Done));
        assert_eq!(ed.string(), "/compact ");
        assert_eq!(ed.cursor, 9);
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(!s.is_open());
        assert_eq!(s.hint(), Some("<instructions>"));
        ed.insert("x");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert_eq!(s.hint(), None);
        // A skill goes in as T3 puts it.
        let mut ed = typed("/pdf");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        s.key(&mut ed, press(KeyCode::Down));
        s.key(&mut ed, press(KeyCode::Enter));
        assert_eq!(ed.string(), "$pdf ");
        // Esc leaves the text, and typing opens it again. Past the `/`, it's closed.
        let mut ed = typed("/se");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        s.key(&mut ed, press(KeyCode::Esc));
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(!s.is_open());
        assert_eq!(ed.string(), "/se");
        ed.insert("t");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(s.is_open());
        ed.text.clear();
        ed.cursor = 0;
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(!s.is_open());
        // Mid-message, a word no skill's name starts isn't a menu, nor is a path.
        for text in ["see /settle", "see /pdf/x", "see /", "see /pdf now"] {
            let mut ed = typed(text);
            if text.ends_with("now") {
                ed.cursor = text.len() - 4;
                s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
                assert!(s.is_open(), "{text}");
                continue;
            }
            s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
            assert!(!s.is_open(), "{text}");
        }
    }

    #[test]
    fn mid_message_lists_skills_and_puts_in_a_mention() {
        let (config, thread) = (config(), thread(None));
        let mut s = Slash::default();
        let mut ed = typed("read it with /pd");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(s.is_open());
        let listed: Vec<Kind> = s
            .menu
            .items
            .iter()
            .map(|i| s.entries[i.id.parse::<usize>().unwrap()].kind)
            .collect();
        assert!(!listed.is_empty() && listed.iter().all(|k| *k == Kind::Skill));
        s.key(&mut ed, press(KeyCode::Enter));
        assert_eq!(ed.string(), "read it with $pdf ");
        assert_eq!(ed.cursor, ed.text.len());
        assert!(!s.is_theirs(&ed.string()));
        // In the middle, the rest stays.
        let mut ed = typed("use /pd then reply");
        ed.cursor = 7;
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        s.key(&mut ed, press(KeyCode::Tab));
        assert_eq!(ed.string(), "use $pdf then reply");
        assert_eq!(ed.cursor, 9);
    }

    #[test]
    fn dollar_lists_skills_anywhere_but_not_money() {
        let (config, thread) = (config(), thread(None));
        let mut s = Slash::default();
        for text in ["$", "$pd", "run $pd", "run $"] {
            s.sync(&typed(text), Some(&config), Some(&thread), &Value::Null);
            assert!(s.is_open(), "{text}");
            assert!(s.entries.iter().all(|e| e.kind == Kind::Skill), "{text}");
        }
        let mut ed = typed("run $pd now");
        ed.cursor = 7;
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        s.key(&mut ed, press(KeyCode::Enter));
        assert_eq!(ed.string(), "run $pdf now");
        // Enter on a whole skill sends it.
        let mut ed = typed("$pdf");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Send));
        for text in ["costs $5", "$9.99", "$10k.", "($5)", "$1e6", "$zzz"] {
            s.sync(&typed(text), Some(&config), Some(&thread), &Value::Null);
            assert!(!s.is_open(), "{text}");
        }
    }

    #[test]
    fn money() {
        for w in ["5", "9.99", "10k", "10k.", "1,000", "1e6", ".5", "5)"] {
            assert!(is_amount(w), "{w}");
        }
        for w in ["", "pdf", "1password", "1e", "5x", "k5"] {
            assert!(!is_amount(w), "{w}");
        }
    }

    #[test]
    fn at_lists_what_t3_found_and_puts_in_a_link() {
        let (config, here) = (config(), thread(Some("/repo")));
        let mut s = Slash::default();
        let mut ed = typed("look at @ma");
        s.sync(&ed, Some(&config), Some(&here), &Value::Null);
        // Nothing found yet: no menu.
        assert!(!s.is_open());
        let answer = json!({"entries": [
            {"path": "src/main.rs", "kind": "file"},
            {"path": "docs", "kind": "directory"},
            {"path": ""},
        ], "truncated": false});
        {
            let mut found = s.found.lock().unwrap();
            found.key = ("/repo".into(), "ma".into());
            found.paths = paths(&answer);
            found.count += 1;
        }
        s.sync(&ed, Some(&config), Some(&here), &Value::Null);
        assert!(s.is_open());
        let labels: Vec<(&str, &str)> = s
            .menu
            .items
            .iter()
            .map(|i| (i.label.as_str(), i.detail.as_str()))
            .collect();
        assert_eq!(labels, [("main.rs", "src"), ("docs/", "")]);
        s.key(&mut ed, press(KeyCode::Tab));
        assert_eq!(ed.string(), "look at [main.rs](src/main.rs) ");
        // Another folder's answer isn't this thread's.
        let other = thread(Some("/elsewhere"));
        s.sync(&typed("@ma"), Some(&config), Some(&other), &Value::Null);
        assert!(!s.is_open());
    }

    #[test]
    fn links_paths_as_t3_does() {
        assert_eq!(file_link("README.md"), "[README.md](README.md)");
        assert_eq!(
            file_link("docs/My File (draft).md"),
            "[My File (draft).md](docs/My%20File%20%28draft%29.md)"
        );
        assert_eq!(
            file_link("@scope/package.json"),
            "[package.json](@scope/package.json)"
        );
        assert_eq!(
            file_link("reports:final.md"),
            "[reports:final.md](./reports:final.md)"
        );
        assert_eq!(file_link("src"), "[src](./src)");
        assert_eq!(
            file_link("a/[x]_y.md"),
            "[&#91;x&#93;\\_y.md](a/%5Bx%5D_y.md)"
        );
        assert_eq!(file_link("a/é#1?.md"), "[é#1?.md](./a/%C3%A9%231%3F.md)");
        assert_eq!(file_link("src/a&b.md"), "[a\\&b.md](./src/a%26b.md)");
        assert_eq!(file_link("src/a{b}.md"), "[a{b}.md](./src/a%7Bb%7D.md)");
        assert_eq!(file_link("src/a,b.md"), "[a,b.md](./src/a,b.md)");
        assert_eq!(file_link("1:/x.md"), "[x.md](./1:/x.md)");
        assert_eq!(file_link("C:/x.md"), "[x.md](C:/x.md)");
        assert_eq!(file_link("Makefile"), "[Makefile](Makefile)");
        assert_eq!(file_link("./src/a&b.md"), "[a\\&b.md](./src/a%26b.md)");
        assert_eq!(file_link("a/.../b.md"), "[b.md](./a/.../b.md)");
    }

    fn dummy_env(id: &str) -> Arc<Env> {
        let machine = t3client::store::Machine {
            id: id.into(),
            label: id.to_uppercase(),
            alias: None,
            origins: vec!["http://127.0.0.1:9".into()],
            ssh: None,
            rex: None,
            via: t3client::store::Via::Link,
            version: String::new(),
        };
        Arc::new(Env::new(
            t3client::store::Store::new("/nonexistent"),
            machine,
        ))
    }

    #[tokio::test]
    async fn at_ignores_stale_results_and_folder_or_client_switches() {
        let (config, here) = (config(), thread(Some("/repo")));
        let mut s = Slash::default();
        s.search_with(dummy_env("a"), || {});

        let answer = json!({"entries": [
            {"path": "src/main.rs", "kind": "file"},
        ], "truncated": false});
        {
            let mut found = s.found.lock().unwrap();
            found.key = ("/repo".into(), "ma".into());
            found.paths = paths(&answer);
            found.count += 1;
        }
        s.sync(&typed("@ma"), Some(&config), Some(&here), &Value::Null);
        assert!(s.is_open());

        // Stale "ma" results must neither list nor be picked for another query.
        let mut ed = typed("cc @alice");
        s.sync(&ed, Some(&config), Some(&here), &Value::Null);
        assert!(!s.is_open());
        assert!(matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Pass));
        assert_eq!(ed.string(), "cc @alice");

        // Bare "@" must not reopen with the previous "ma" list.
        s.sync(&typed("@"), Some(&config), Some(&here), &Value::Null);
        assert!(!s.is_open());

        // Switching folder (to another folder or one with no cwd) closes the open menu even
        // when the editor text didn't change.
        s.sync(&typed("@ma"), Some(&config), Some(&here), &Value::Null);
        assert!(s.is_open());
        s.sync(
            &typed("@ma"),
            Some(&config),
            Some(&thread(Some("/elsewhere"))),
            &Value::Null,
        );
        assert!(!s.is_open());

        s.sync(&typed("@ma"), Some(&config), Some(&here), &Value::Null);
        assert!(s.is_open());
        s.sync(
            &typed("@ma"),
            Some(&config),
            Some(&thread(None)),
            &Value::Null,
        );
        assert!(!s.is_open());

        // Switching machine clears cached results even if the folder path is the same.
        s.sync(&typed("@ma"), Some(&config), Some(&here), &Value::Null);
        assert!(s.is_open());
        s.set_client(dummy_env("b"));
        s.sync(&typed("@ma"), Some(&config), Some(&here), &Value::Null);
        assert!(!s.is_open());
    }

    #[test]
    fn dollar_mid_message_ignores_env_vars_and_descriptions() {
        let mut config = config();
        config["providers"][0]["skills"] = json!([
            {
                "name": "pdf",
                "description": "Inspect file path and home dir",
                "scope": "user",
                "enabled": true
            },
            {
                "name": "lint",
                "description": "Run linter",
                "scope": "project",
                "enabled": true
            }
        ]);
        let thread = thread(None);
        let mut s = Slash::default();

        for text in ["echo $USER", "echo $PATH", "echo $HOME"] {
            let mut ed = typed(text);
            s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
            assert!(!s.is_open(), "{text}");
            assert!(
                matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Pass),
                "{text}"
            );
            assert_eq!(ed.string(), text);
        }

        // Bare mid-message "$" still lists every skill.
        s.sync(&typed("run $"), Some(&config), Some(&thread), &Value::Null);
        assert!(s.is_open());
        assert_eq!(s.menu.items.len(), 2);

        // Typing a skill prefix mid-message still completes.
        let mut ed = typed("run $pd");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(s.is_open());
        s.key(&mut ed, press(KeyCode::Enter));
        assert_eq!(ed.string(), "run $pdf ");

        for text in ["costs $5)", "costs $5,"] {
            s.sync(&typed(text), Some(&config), Some(&thread), &Value::Null);
            assert!(!s.is_open(), "{text}");
        }
    }

    #[test]
    fn short_menu_covers_below_input_box() {
        let mut config = config();
        config["providers"][0]["skills"] = json!([
            {"name": "pdf", "description": "Read PDFs", "enabled": true},
            {"name": "lint", "description": "Run linter", "enabled": true}
        ]);
        let thread = thread(None);
        let mut s = Slash::default();
        s.sync(&typed("$"), Some(&config), Some(&thread), &Value::Null);
        assert_eq!(s.menu.items.len(), 2);
        assert_eq!(s.covers((1, 6), 30), 7..9);
    }

    #[test]
    fn enter_on_whats_typed_sends_and_theirs_goes_to_the_agent() {
        let (config, thread) = (config(), thread(None));
        let mut s = Slash::default();
        let mut ed = typed("/settle");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Send));
        assert!(!s.is_theirs(ed.string().trim()));
        // The provider's /model, picked, is theirs; tr3x's is the default.
        let mut ed = typed("/model");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Send));
        assert!(!s.is_theirs("/model"));
        let mut ed = typed("/model");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        s.key(&mut ed, press(KeyCode::Down));
        assert!(matches!(s.key(&mut ed, press(KeyCode::Enter)), Key::Send));
        assert!(s.is_theirs("/model"));
        // Typed over, it's tr3x's again.
        let ed = typed("/effort");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        assert!(!s.is_theirs("/model"));
    }

    #[test]
    fn draws_above_when_it_fits_else_below() {
        let (config, thread) = (config(), thread(None));
        let mut s = Slash::default();
        let ed = typed("/");
        s.sync(&ed, Some(&config), Some(&thread), &Value::Null);
        let mut p = Painter::default();
        // Input on row 1 of 6: below, five rows.
        let out = s.draw(&mut p, (1, 1), 6, 0, 40);
        assert!(out.contains("\x1b[2;1H") && out.contains("\x1b[6;1H"));
        assert!(!out.contains("\x1b[7;1H"));
        // Input on row 10 of 12: above, eight rows.
        let out = s.draw(&mut p, (10, 10), 12, 0, 40);
        assert!(out.contains("\x1b[2;1H") && out.contains("\x1b[9;1H"));
        assert!(!out.contains("\x1b[10;1H"));
    }

    /// T3's `/clear` replaces the provider's, as in T3's menu; where T3 lacks it, the
    /// provider's stays.
    #[test]
    fn t3s_clear_replaces_the_providers() {
        let mut config = config();
        config["providers"][0]["slashCommands"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name": "clear", "description": "Clear the conversation"}));
        let clears = |caps: Value| -> Vec<Kind> {
            entries(&config, &thread(None), &HashMap::new(), &caps)
                .into_iter()
                .filter(|e| e.name == "clear")
                .map(|e| e.kind)
                .collect()
        };
        assert_eq!(clears(json!({"freshContext": true})), [Kind::Rex]);
        assert_eq!(clears(json!({})), [Kind::Command]);
    }
}
