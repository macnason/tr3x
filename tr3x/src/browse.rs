//! A browser beside the thread: terminal-browser (terminal-browser.com), a real Chromium drawn
//! with the kitty graphics protocol, in a pane split off the right of the thread's window.
//!
//! Rex opens a link someone clicks on the device they click it on, and doesn't tell tr3x, so a
//! click can't be routed here. Open… (⌃⌘B) and Reply's `/browse` do it instead:
//! they list the thread's links and HTML previews, newest first, and open the one picked. The
//! pane runs on the machine Rex's server runs on, so `localhost` is that machine's, and every
//! device looking at the session sees and drives the same page.
//!
//! One browser per window: a second link opens as a tab in the browser already there.
//!
//! With Leaf installed ([`crate::leaf`]), the same picker also opens the thread's changes,
//! its pull request, a simulator, and the documents it mentions in Leaf, while web links and
//! HTML previews keep using terminal-browser by default (`TR3X_BROWSER=leaf` on macOS sends
//! pages to Leaf too).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use t3client::projection::ThreadState;
use t3client::transcript::{self, BlockKind};

use crate::rex::{Rex, lua_str};
use crate::t3;

/// The pane's block label, which finds it again.
const LABEL: &str = "Viewer";
/// What the pane was called before.
const OLD_LABELS: [&str; 2] = ["Browser", "Beside"];
/// The thread's share of the window beside the browser.
const RATIO: f64 = 0.42;
/// The native Rex file browser pane's label, flavor and split ratio.
const FILES_LABEL: &str = "Files";
const FILES_FLAVOR: &str = "com.superlogical.fs.browser";
const FILES_RATIO: f64 = 0.55;
/// How many links the picker lists.
const MOST: usize = 40;
/// How long terminal-browser and `ps` get to answer.
const WAIT: Duration = Duration::from_secs(10);
/// How long finding the browser in a pane and opening a tab take in all, inside the 20 s the
/// palette gives an action.
const DEADLINE: Duration = Duration::from_secs(15);

#[cfg(target_os = "macos")]
pub const INSTALL: &str = "brew install terminal-browser";
#[cfg(not(target_os = "macos"))]
pub const INSTALL: &str = "curl -fsSL https://terminal-browser.sh/install | bash";

/// terminal-browser on PATH, else where its installer or Homebrew puts it.
pub fn program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(crate::terminal_browser::home().map(|h| h.join(".local/bin")))
        .chain([
            "/opt/homebrew/bin".into(),
            "/usr/local/bin".into(),
            "/home/linuxbrew/.linuxbrew/bin".into(),
        ])
        // Absolute, so a pane started elsewhere finds the same one, and without `=`, which
        // `env` would take for a variable.
        .filter(|d| d.is_absolute() && !d.to_string_lossy().contains('='))
        .map(|d| d.join("terminal-browser"))
        .find(|p| {
            use std::os::unix::fs::PermissionsExt;
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// The http(s) URLs in `text`, in order, without trailing punctuation.
fn urls(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = ["https://", "http://"]
        .iter()
        .filter_map(|s| rest.find(s))
        .min()
    {
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| c.is_whitespace() || "<>\"'`|)]".contains(c))
            .unwrap_or(tail.len());
        let url = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', '*', '_']);
        if url
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.is_empty())
        {
            out.push(url.to_string());
        }
        rest = &tail[end.max(1)..];
    }
    out
}

/// A link's title in the picker: the address without its scheme.
fn short(url: &str) -> String {
    let bare = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let mut s: String = bare.chars().take(80).collect();
    if bare.chars().count() > 80 {
        s.push('…');
    }
    s
}

/// The thread's HTML previews, links and documents as `rex.ui.pick` items, newest first, each
/// once. HTML previews only where T3 keeps their pages on this machine.
pub fn items_in(state: &ThreadState, state_dir: Option<&Path>) -> Vec<Value> {
    ranked_in(state, state_dir)
        .into_iter()
        .map(|(_, v)| v)
        .collect()
}

/// [`items_in`], each with its age: how many blocks back from the newest it was mentioned.
/// Within a message, in the order it mentions them.
fn ranked_in(state: &ThreadState, state_dir: Option<&Path>) -> Vec<(usize, Value)> {
    let attachments = state_dir.map(|d| d.join("attachments"));
    let embeds = crate::media::embeds(state);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (age, block) in transcript::blocks(state).iter().rev().enumerate() {
        if out.len() >= MOST {
            break;
        }
        if let Some(embed) = embeds.get(&block.item_id) {
            if let Some(dir) = attachments.as_ref().filter(|_| embed.safe()) {
                let file = dir.join(format!("{}.html", embed.attachment));
                let id = file.to_string_lossy().into_owned();
                if file.is_file() && seen.insert(id.clone()) {
                    out.push((
                        age,
                        json!({"id": id, "title": embed.title, "icon": "document"}),
                    ));
                }
            }
            continue;
        }
        if !matches!(block.kind, BlockKind::User | BlockKind::Assistant) {
            continue;
        }
        let body = &block.body;
        let mut here: Vec<(usize, String, Value)> = Vec::new();
        let leaf = crate::leaf::usable().is_some();
        for url in urls(body) {
            let at = body.find(&url).unwrap_or(0);
            let item = match crate::leaf::pull_request(&url).filter(|_| leaf) {
                Some((repo, n)) => {
                    json!({"id": format!("pr:{url}"), "title": format!("Pull Request #{n}"), "subtitle": repo, "icon": "branch"})
                }
                None => json!({"id": url, "title": short(&url), "icon": "globe"}),
            };
            here.push((at, url, item));
        }
        for path in crate::leaf::paths(body) {
            let id = path.to_string_lossy().into_owned();
            let at = body.find(&id).unwrap_or(0);
            here.push((at, id, crate::leaf::file_item(&path)));
        }
        here.sort_by_key(|(at, ..)| *at);
        for (_, id, item) in here {
            if out.len() < MOST && seen.insert(id) {
                out.push((age, item));
            }
        }
    }
    out
}

/// What the viewer has open for `thread` first, the one showing at the top, each marked.
fn open_first(thread: &str, mut items: Vec<Value>) -> Vec<Value> {
    let kept = crate::viewer::for_thread(thread);
    let mut top = Vec::new();
    for (i, k) in kept.iter().enumerate() {
        let mark = if i == 0 { "Showing" } else { "Open" };
        let mut item = match items.iter().position(|v| v["id"] == k.id.as_str()) {
            Some(at) => items.remove(at),
            None => json!({"id": k.id, "title": k.title, "icon": icon_for(&k.id)}),
        };
        item["subtitle"] = json!(mark);
        top.push(item);
    }
    top.extend(items);
    top
}

/// The icon for a picker id with no item of its own.
fn icon_for(id: &str) -> &'static str {
    match id.split_once(':').map(|(kind, _)| kind) {
        Some("diff") => "code",
        Some("pr") => "branch",
        Some("sim") => "package",
        Some("http" | "https") => "globe",
        _ => "document",
    }
}

/// How many blocks back the thread last edited a file, if it has.
fn last_edit(state: &ThreadState) -> Option<usize> {
    transcript::blocks(state)
        .iter()
        .rev()
        .position(|b| b.kind == BlockKind::Tool && b.item_type == "file_change")
}

/// The picker's items, most likely wanted first: whatever the conversation touched last. The
/// thread's changes rank by its last file edit, its pull request by its last mention, and a
/// simulator comes last.
fn rank(state: &ThreadState, extras: Vec<Value>, mentioned: Vec<(usize, Value)>) -> Vec<Value> {
    let blocks = transcript::blocks(state);
    let mentioned_at = |needle: &str| {
        blocks.iter().rev().position(|b| {
            matches!(b.kind, BlockKind::User | BlockKind::Assistant) && b.body.contains(needle)
        })
    };
    let mut all: Vec<(usize, usize, Value)> = Vec::new();
    for item in extras {
        let id = item["id"].as_str().unwrap_or_default();
        // Behind anything the conversation mentioned when the thread never touched it.
        let age = if id.starts_with("diff:") {
            last_edit(state).unwrap_or(usize::MAX - 2)
        } else if let Some(url) = id.strip_prefix("pr:") {
            mentioned_at(url).unwrap_or(usize::MAX - 1)
        } else {
            usize::MAX
        };
        all.push((age, 0, item));
    }
    all.extend(mentioned.into_iter().map(|(age, v)| (age, 1, v)));
    // Stable: within a block, the thread's own things, then mentions in order.
    all.sort_by_key(|(age, own, _)| (*age, *own));
    // The linked pull request can be mentioned too: keep it where it ranks best.
    let mut seen = HashSet::new();
    all.into_iter()
        .map(|(.., v)| v)
        .filter(|v| seen.insert(v["id"].as_str().unwrap_or_default().to_string()))
        .collect()
}

/// [`items_in`] for a thread, `env/thread`, fetched from its machine.
pub async fn items(thread: &str) -> Result<Vec<Value>> {
    let (client, r) = t3::thread(thread)?;
    let state = client.thread(&r.thread, true).await?;
    let own = extras(&client, &state).await;
    let mentioned = ranked_in(&state, client.state_dir().as_deref());
    Ok(open_first(thread, rank(&state, own, mentioned)))
}

/// The thread's changes, pull request and a simulator, when Leaf can show them.
pub async fn extras(client: &t3client::env::Env, state: &ThreadState) -> Vec<Value> {
    let thread = state.thread();
    let folder = thread_folder(client, thread).await;
    crate::leaf::extras(thread, folder.as_deref()).await
}

/// The thread's worktree or project folder on its machine.
async fn thread_folder(client: &t3client::env::Env, thread: &Value) -> Option<String> {
    if let Some(dir) = thread["worktreePath"].as_str() {
        return Some(dir.to_string());
    }
    let id = thread["projectId"].as_str()?;
    let shell = client.shell().await.ok()?;
    shell
        .projects
        .iter()
        .find(|p| p["id"] == id)
        .and_then(|p| p["workspaceRoot"].as_str())
        .map(String::from)
}

/// Opens the thread's folder in Rex's native file browser (`com.superlogical.fs.browser`,
/// Rex 1.1.0+) beside the window holding `block`, or focuses one already open there.
pub async fn open_files(block: &str, thread: &str) -> Result<()> {
    let (client, r) = t3::thread(thread)?;
    if !client.is_local() {
        bail!("File browser only opens folders on this machine");
    }
    let folder = match client.shell().await {
        Ok(shell) => {
            if let Some(t) = shell.threads.iter().find(|t| t["id"] == r.thread) {
                t["worktreePath"].as_str().map(String::from).or_else(|| {
                    let pid = t["projectId"].as_str()?;
                    shell
                        .projects
                        .iter()
                        .find(|p| p["id"] == pid)
                        .and_then(|p| p["workspaceRoot"].as_str())
                        .map(String::from)
                })
            } else {
                let state = client.thread(&r.thread, false).await?;
                thread_folder(&client, state.thread()).await
            }
        }
        Err(_) => {
            let state = client.thread(&r.thread, false).await?;
            thread_folder(&client, state.thread()).await
        }
    };
    let dir = folder.context("This thread has no folder")?;
    let path = Path::new(&dir);
    if !path.is_absolute() || !path.is_dir() {
        bail!("This thread's folder isn't on this machine");
    }
    let _lock = crate::terminal_browser::lock(
        &crate::state::dir().join("browse-open.lock"),
        Duration::from_secs(5),
    )
    .await
    .context("Another pane is still opening; try again")?;
    let rex = Rex::find();
    let session = rex
        .session_of(block)
        .await
        .context("Couldn't find this pane in Rex")?;
    let window = find_window(&rex, &session, |w| {
        blocks(w).any(|b| b["block_id"] == block)
    })
    .await?;
    if let Some(pane) = blocks(&window)
        .find(|b| b["flavor"] == FILES_FLAVOR)
        .and_then(|b| b["block_id"].as_str())
    {
        let focus = json!({"session_id": session, "block_id": pane}).to_string();
        rex.call("session.focus_block", &focus).await?;
        return rex.show_on_phones(&session).await;
    }
    let script = files_split_script(&anchor(&window, block), &dir);
    if let Err(err) = rex.lua(&session, &script).await {
        let msg = format!("{err:#}");
        if is_unsupported_files_error(&msg) {
            bail!("Update Rex to 1.1.0 or later to browse files in a pane");
        }
        return Err(err);
    }
    rex.show_on_phones(&session).await
}

fn files_split_script(anchor: &str, dir: &str) -> String {
    let data = json!({
        "anchor": anchor,
        "ratio": FILES_RATIO,
        "label": FILES_LABEL,
        "flavor": FILES_FLAVOR,
        "dir": dir,
    });
    format!(
        r#"local d = rex.json.decode({})
local _, err = rex.session.new_split{{ anchor_id = d.anchor, direction = "horizontal",
  side = "after", ratio = d.ratio, focus = true,
  layout = {{ block = {{ flavor = d.flavor, label = d.label,
    options = {{ working_dir = d.dir }} }} }} }}
rex.session.disown_block{{}}
if err then error(err, 0) end
return {{}}"#,
        lua_str(&data.to_string())
    )
}

fn is_unsupported_files_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    (lower.contains("flavor") || lower.contains("creator") || lower.contains(FILES_FLAVOR))
        && (lower.contains("unknown")
            || lower.contains("unsupported")
            || lower.contains("not found")
            || lower.contains("no creator"))
}

/// Opens the thread's first item whose id starts with `kind`, as `diff:` or `sim:`.
pub async fn open_kind(block: &str, thread: &str, kind: &str, missing: &str) -> Result<()> {
    if crate::leaf::usable().is_none() {
        bail!(
            "Leaf shows this beside the thread. Install it: {}",
            crate::leaf::INSTALL
        );
    }
    let items = items(thread).await?;
    let id = items
        .iter()
        .filter_map(|i| i["id"].as_str())
        .find(|id| id.starts_with(kind))
        .with_context(|| missing.to_string())?;
    open(block, id).await
}

pub async fn print_items(thread: &str) -> Result<()> {
    println!("{}", Value::Array(items(thread).await?));
    Ok(())
}

/// What `terminal-browser open` takes: an http(s) URL, a bare host such as `localhost:3000`, or
/// an HTML file's path. Nothing that could read as another scheme or as one of its options.
fn target(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("Give an address to open");
    }
    let refuse = || anyhow::anyhow!("Only web addresses and HTML files open in the browser pane");
    if raw.starts_with('-') || raw.chars().any(char::is_control) {
        return Err(refuse());
    }
    if raw.starts_with("//") {
        return Err(refuse());
    }
    if raw.starts_with('/') {
        return Ok(raw.to_string());
    }
    let lower = raw.to_ascii_lowercase();
    if ["http://", "https://"].iter().any(|s| lower.starts_with(s)) {
        let rest = raw.split_once("://").map(|(_, r)| r).unwrap_or_default();
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.is_empty() || raw.contains(char::is_whitespace) {
            return Err(refuse());
        }
        return Ok(raw.to_string());
    }
    if lower.starts_with("file:///") {
        let path = raw["file://".len()..]
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        let path = unescape(path);
        if path.chars().any(char::is_control) || path.starts_with("//") {
            return Err(refuse());
        }
        return Ok(path);
    }
    // `host` or `host:port`, then a path, given a scheme so no `name:` reads as one.
    let host = raw.split(['/', '?', '#']).next().unwrap_or_default();
    let ok = !raw.contains(char::is_whitespace)
        && match host.split_once(':') {
            None => !host.is_empty(),
            Some((name, port)) => {
                !name.is_empty()
                    && port.bytes().all(|b| b.is_ascii_digit())
                    && port.parse::<u16>().is_ok_and(|p| p > 0)
            }
        };
    if !ok {
        return Err(refuse());
    }
    Ok(format!("http://{raw}"))
}

/// `%XX` escapes in a file URL's path.
fn unescape(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Runs `program` with `args`, quiet (terminal-browser's usage telemetry is on unless told
/// otherwise) and within [`WAIT`]. None when it doesn't answer in time or can't start.
async fn output(program: &Path, args: &[&str]) -> Option<std::process::Output> {
    let mut c = tokio::process::Command::new(program);
    c.args(args).env("DO_NOT_TRACK", "1").kill_on_drop(true);
    tokio::time::timeout(WAIT, c.output()).await.ok()?.ok()
}

/// Opens `url` beside the thread in the window holding `block`: as a tab in the browser already
/// there, else in a new pane on the right. Without terminal-browser, the pane offers to install
/// it, then opens `url`.
pub async fn open(block: &str, raw: &str) -> Result<()> {
    use crate::leaf::Target;
    let picked = match Target::parse(raw)? {
        Some(t) => t,
        None => Target::Web(target(raw)?),
    };
    let url = match picked {
        Target::Web(url) => match crate::leaf::for_web() {
            Some(leaf) => return open_leaf(block, &leaf, Target::Web(url)).await,
            None => url,
        },
        other => match crate::leaf::usable() {
            Some(leaf) => return open_leaf(block, &leaf, other).await,
            None => bail!(
                "Leaf shows this beside the thread. Install it: {}",
                crate::leaf::INSTALL
            ),
        },
    };
    let program = program();
    // One budget for waiting on the lock, a pane starting and a new tab, inside the palette's
    // 20 s.
    let until = tokio::time::Instant::now() + DEADLINE;
    let left = || until.saturating_duration_since(tokio::time::Instant::now());
    // One open at a time, so two quick links make one pane, not two.
    let _lock = crate::terminal_browser::lock(
        &crate::state::dir().join("browse-open.lock"),
        Duration::from_secs(5),
    )
    .await
    .context("Another link is still opening; try again")?;
    let rex = Rex::find();
    let session = rex
        .session_of(block)
        .await
        .context("Couldn't find this pane in Rex")?;
    let mut window = find_window(&rex, &session, |w| {
        blocks(w).any(|b| b["block_id"] == block)
    })
    .await?;
    let id = window["window_id"].clone();
    let pane = blocks(&window)
        .find(|b| b["label"] == LABEL || OLD_LABELS.iter().any(|l| b["label"] == *l))
        .and_then(|b| b["block_id"].as_str())
        .map(str::to_string);
    if let Some(pane) = pane {
        let focus = json!({"session_id": session, "block_id": pane}).to_string();
        // A kept Leaf pane sits in the same slot: detach it so it stays alive out of sight,
        // then open terminal-browser in its place.
        if crate::viewer::load().iter().any(|k| k.block == pane) {
            rex.call("session.detach_block", &focus).await?;
            window = find_window(&rex, &session, |w| w["window_id"] == id).await?;
        } else {
            // A pane just opened may not be the browser yet: wait for it a little. One that never
            // gets past a shell, or never starts, has nothing to lose.
            let mut now = Runs::Starting;
            let mut waited = true;
            for attempt in 0..8 {
                if attempt > 0 {
                    if left() < Duration::from_secs(8) {
                        waited = false;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(400)).await;
                }
                now = runs(&rex.block_method(&session, &pane, "process").await?);
                if now != Runs::Starting {
                    break;
                }
            }
            // Out of time before it could start: leave it, rather than close what may be starting.
            if now == Runs::Starting && waited {
                now = Runs::Idle;
            }
            match (now, &program) {
                (Runs::Browser(pid), Some(program)) => {
                    tokio::time::timeout(left(), new_tab(pid, program, &url))
                        .await
                        .map_err(|_| anyhow::anyhow!("terminal-browser didn't answer"))??;
                    rex.call("session.focus_block", &focus).await?;
                    return rex.show_on_phones(&session).await;
                }
                // Offering to install it already, installing it, or not given time to start.
                (Runs::Installer | Runs::Starting, _) | (Runs::Browser(_), None) => {
                    rex.call("session.focus_block", &focus).await?;
                    return rex.show_on_phones(&session).await;
                }
                (Runs::Other, _) => bail!("A pane called {LABEL} is running something else"),
                // Nothing running: replace it. Closing folds away the split it sat in, so the new
                // one goes beside what's left.
                (Runs::Idle, _) => {
                    rex.call("block.close", &focus).await?;
                    window = find_window(&rex, &session, |w| w["window_id"] == id).await?;
                }
            }
        }
    }
    let argv = match &program {
        Some(program) => vec![
            "/usr/bin/env".to_string(),
            "DO_NOT_TRACK=1".to_string(),
            program.to_string_lossy().into_owned(),
            "open".to_string(),
            url,
        ],
        None => {
            let exe = crate::icons::real_exe().to_string_lossy().into_owned();
            crate::rex::pane_argv(&exe, &["browser-pane", "--", &url])
        }
    };
    let data = json!({
        "anchor": anchor(&window, block),
        "ratio": RATIO,
        "label": LABEL,
        "argv": argv,
    });
    let script = format!(
        r#"local d = rex.json.decode({})
local _, err = rex.session.new_split{{ anchor_id = d.anchor, direction = "horizontal",
  side = "after", ratio = d.ratio, focus = true,
  layout = {{ block = {{ flavor = "com.superlogical.terminal.shell", label = d.label,
    options = {{ shell = "none", login = false, command = d.argv }} }} }} }}
rex.session.disown_block{{}}
if err then error(err, 0) end
return {{}}"#,
        lua_str(&data.to_string())
    );
    rex.lua(&session, &script).await?;
    rex.show_on_phones(&session).await
}

/// Opens `target` in Leaf beside the thread in the window holding `block`, in place of
/// whatever the pane showed.
async fn open_leaf(block: &str, leaf: &Path, target: crate::leaf::Target) -> Result<()> {
    use crate::viewer::{self, Kept};
    let key = target.key();
    let title = target.title();
    let target = match target {
        // Leaf's browser takes addresses; an HTML file goes as a file URL.
        crate::leaf::Target::Web(path) if path.starts_with('/') => crate::leaf::Target::Web(
            format!("file://{}", path.replace('%', "%25").replace(' ', "%20")),
        ),
        t => t,
    };
    let _lock = crate::terminal_browser::lock(
        &crate::state::dir().join("browse-open.lock"),
        Duration::from_secs(5),
    )
    .await
    .context("Something else is still opening; try again")?;
    let rex = Rex::find();
    let session = rex
        .session_of(block)
        .await
        .context("Couldn't find this pane in Rex")?;
    let view = rex.inspect(&session).await?;
    let window = view["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|w| blocks(w).any(|b| b["block_id"] == block))
        .cloned()
        .context("Go to a T3 thread first")?;
    let wid = window["window_id"].as_str().unwrap_or_default().to_string();
    let thread = blocks(&window)
        .filter_map(|b| b["label"].as_str()?.strip_prefix("t3:"))
        .next()
        .map(str::to_string);
    let windows: HashSet<String> = view["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|w| w["window_id"].as_str().map(str::to_string))
        .collect();
    let session_arg = json!({"session_id": session}).to_string();
    let alive: HashSet<String> = rex.call("session.list_blocks", &session_arg).await?["blocks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["block_id"].as_str().map(str::to_string))
        .collect();
    let visible: Vec<String> = blocks(&window)
        .filter(|b| b["label"] == LABEL || OLD_LABELS.iter().any(|l| b["label"] == *l))
        .filter_map(|b| b["block_id"].as_str().map(str::to_string))
        .collect();
    let mut kept = viewer::load();
    kept.retain(|k| k.session != session || alive.contains(&k.block));
    let call = |method: &'static str, args: Value| {
        let rex = &rex;
        async move { rex.call(method, &args.to_string()).await }
    };
    // Showing it already: go to it.
    if let Some(v) = visible
        .iter()
        .find(|v| kept.iter().any(|k| &k.block == *v && k.id == key))
    {
        call(
            "session.focus_block",
            json!({"session_id": session, "block_id": v}),
        )
        .await?;
        if let Some(k) = kept.iter_mut().find(|k| &k.block == v) {
            k.used = viewer::now();
        }
        viewer::save(&kept);
        return rex.show_on_phones(&session).await;
    }
    let reuse = kept
        .iter()
        .find(|k| k.window == wid && k.id == key && !visible.contains(&k.block))
        .map(|k| k.block.clone());
    let before: HashSet<String> = blocks(&window)
        .filter_map(|b| b["block_id"].as_str().map(str::to_string))
        .collect();
    // In the pane's place: beside it, then it goes, so the new one takes its space.
    let shown = match (&reuse, visible.first()) {
        (Some(r), Some(v)) => {
            call(
                "session.move_block",
                json!({"session_id": session, "block_id": r, "anchor_block_id": v}),
            )
            .await?;
            r.clone()
        }
        (Some(r), None) => {
            call("session.move_block", json!({"session_id": session, "block_id": r, "anchor_block_id": block, "ratio": RATIO})).await?;
            r.clone()
        }
        (None, v) => {
            let (anchor, ratio) = match v {
                Some(v) => (v.clone(), 0.5),
                None => (anchor(&window, block), RATIO),
            };
            let (argv, dir) = crate::leaf::argv(leaf, &target);
            let data = json!({
                "anchor": anchor,
                "ratio": ratio,
                "label": LABEL,
                "argv": argv,
                "cwd": dir.map(|d| d.to_string_lossy().into_owned()),
            });
            let script = format!(
                r#"local d = rex.json.decode({})
local options = {{ shell = "none", login = false, command = d.argv }}
if type(d.cwd) == "string" then options.cwd = d.cwd end
local _, err = rex.session.new_split{{ anchor_id = d.anchor, direction = "horizontal",
  side = "after", ratio = d.ratio, focus = true,
  layout = {{ block = {{ flavor = "com.superlogical.terminal.shell", label = d.label,
    options = options }} }} }}
rex.session.disown_block{{}}
if err then error(err, 0) end
return {{}}"#,
                lua_str(&data.to_string())
            );
            rex.lua(&session, &script).await?;
            let after = find_window(&rex, &session, |w| w["window_id"] == wid.as_str()).await?;
            blocks(&after)
                .filter(|b| b["label"] == LABEL)
                .filter_map(|b| b["block_id"].as_str())
                .find(|b| !before.contains(*b))
                .context("The pane didn't open")?
                .to_string()
        }
    };
    // What showed before: kept out of sight when it's Leaf's, else closed.
    for v in &visible {
        let args = json!({"session_id": session, "block_id": v});
        if kept.iter().any(|k| &k.block == v) {
            call("session.detach_block", args).await?;
        } else {
            call("block.close", args).await?;
        }
    }
    call(
        "session.focus_block",
        json!({"session_id": session, "block_id": shown}),
    )
    .await?;
    kept.retain(|k| k.block != shown);
    kept.push(Kept {
        block: shown.clone(),
        session: session.clone(),
        window: wid,
        thread,
        id: key,
        title,
        used: viewer::now(),
    });
    let (kept, close) = viewer::prune(
        &session,
        kept,
        &alive_with(&alive, &shown),
        &windows,
        &HashSet::from([shown]),
    );
    for b in close {
        let _ = call("block.close", json!({"session_id": session, "block_id": b})).await;
    }
    viewer::save(&kept);
    rex.show_on_phones(&session).await
}

fn alive_with(alive: &HashSet<String>, block: &str) -> HashSet<String> {
    let mut alive = alive.clone();
    alive.insert(block.to_string());
    alive
}

/// The pane opened without terminal-browser: Enter installs it, then the pane becomes it on
/// `url`; `q` closes.
pub async fn pane(url: String) -> Result<()> {
    use crate::term::out;
    use tokio::signal::unix::{SignalKind, signal};
    // Closing the pane drops what it's doing: an install stops curl and tar and clears what
    // they left. Held to the end, since tokio doesn't hand signals back; `exec` resets them.
    let mut hup = signal(SignalKind::hangup())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let run = async {
        let result = become_browser(&url).await;
        if let Err(e) = &result {
            out(&format!(
                "\r\n {}✗{} {e:#}\r\n",
                crate::chat::RED,
                crate::chat::RESET
            ));
            crate::pr::wait_key().await;
        }
        result
    };
    tokio::select! {
        result = run => result,
        _ = hup.recv() => Ok(()),
        _ = term.recv() => Ok(()),
        _ = int.recv() => Ok(()),
    }
}

async fn become_browser(url: &str) -> Result<()> {
    use crate::chat::{BOLD, DIM, GREEN, RESET, YELLOW};
    use crate::term::out;
    let url = target(url)?;
    let program = match program() {
        Some(program) => program,
        None => {
            out(&format!(
                "\r\n {BOLD}terminal-browser{RESET} isn't installed\r\n {DIM}{url}{RESET}\r\n\r\n {BOLD}Enter{RESET} installs terminal-browser {DIM}· q closes{RESET}\r\n"
            ));
            if !crate::pr::confirm().await {
                return Ok(());
            }
            let installing = async {
                let release = crate::terminal_browser::latest().await?;
                let size = match release.size / 1_000_000 {
                    0 => String::new(),
                    mb => format!(" ({mb} MB)"),
                };
                out(&format!(
                    "\r\n {DIM}Downloading terminal-browser {}{size}…{RESET}\r\n",
                    release.version
                ));
                crate::terminal_browser::install(&release).await
            };
            let (at, missing) = installing
                .await
                .with_context(|| format!("couldn't install terminal-browser; try `{INSTALL}`"))?;
            out(&format!(
                " {GREEN}✓{RESET} terminal-browser {DIM}{}{RESET}\r\n",
                at.display()
            ));
            if !missing.is_empty() {
                out(&format!(
                    " {YELLOW}!{RESET} Missing system libraries: {}\r\n\r\n {BOLD}Enter{RESET} opens it once they're installed {DIM}· q closes{RESET}\r\n",
                    missing.join(" ")
                ));
                if !crate::pr::confirm().await {
                    return Ok(());
                }
            }
            at
        }
    };
    out("\x1b[2J\x1b[H");
    // The pane becomes the browser, so a later link finds it there and opens as a tab.
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&program)
        .args(["open", &url])
        .env("DO_NOT_TRACK", "1")
        .exec();
    Err(err).context("couldn't start terminal-browser")
}

/// Opens `url` as a tab in the browser `pid` runs.
async fn new_tab(pid: u64, program: &Path, url: &str) -> Result<()> {
    let key = browser_in(pid, program).await?;
    let out = output(program, &["new-tab", "--browser", &key, url])
        .await
        .context("terminal-browser didn't answer")?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        let why = why.lines().map(str::trim).find(|l| !l.is_empty());
        bail!("{}", why.unwrap_or("terminal-browser couldn't open a tab"));
    }
    Ok(())
}

async fn find_window(rex: &Rex, session: &str, find: impl Fn(&Value) -> bool) -> Result<Value> {
    let view = rex.inspect(session).await?;
    view["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|w| find(w))
        .cloned()
        .context("Go to a T3 thread first")
}

/// What the browser splits off: the window's whole tiled layout, so it runs full height beside
/// the conversation and a Reply pane under it alike.
fn anchor(window: &Value, block: &str) -> String {
    window["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["kind"] != "floating")
        .find_map(|l| {
            l["layout"]["split"]["split_id"]
                .as_str()
                .or(l["layout"]["block_id"].as_str())
        })
        .unwrap_or(block)
        .to_string()
}

/// What a pane labelled Browser runs, from Rex's `process`.
#[derive(Debug, PartialEq)]
enum Runs {
    /// terminal-browser, with its pid.
    Browser(u64),
    /// Nothing, or a shell at its prompt, as Rex restarting leaves a pane: safe to replace.
    Idle,
    /// tr3x, offering to install terminal-browser or installing it.
    Installer,
    /// On its way to terminal-browser: not started yet, or `env` or its launcher before they
    /// `exec` it.
    Starting,
    /// Something else, left alone.
    Other,
}

fn runs(process: &Value) -> Runs {
    // A process's file name, from its path: Linux cuts a process name to 15 bytes.
    let file = |p: &Value| -> String {
        let path = p["path"]
            .as_str()
            .and_then(|p| Path::new(p).file_name()?.to_str());
        path.or(p["name"].as_str())
            .unwrap_or_default()
            .trim_start_matches('-')
            .to_string()
    };
    let child = &process["child"];
    // No program: it exited, if Rex says how; else it hasn't started yet. Only a pane tr3x
    // labelled gets here.
    let Some(pid) = child["pid"].as_u64() else {
        return if process["last_exit"].is_null() {
            Runs::Starting
        } else {
            Runs::Idle
        };
    };
    let browser = |name: &str| matches!(name, "terminal-browser" | "terminal-browse");
    let front = &process["foreground"];
    let (child_file, front_file) = (file(child), file(front));
    if browser(&child_file) {
        return Runs::Browser(pid);
    }
    // A browser behind a launcher that doesn't `exec` it.
    if browser(&front_file)
        && let Some(pid) = front["pid"].as_u64()
    {
        return Runs::Browser(pid);
    }
    let me = crate::icons::real_exe();
    let me = me.file_name().and_then(|n| n.to_str()).unwrap_or("tr3x");
    if child_file == "tr3x" || child_file == me {
        return Runs::Installer;
    }
    // The pane's command runs through `env`, and the launcher is an `sh` script: on their way
    // to the browser, unless they run something else. `open` takes one that stays a shell for
    // idle.
    let sh = |name: &str| matches!(name, "sh" | "dash");
    if child_file == "env" || (sh(&child_file) && (front.is_null() || sh(&front_file))) {
        return Runs::Starting;
    }
    // A shell pane's child is `login` on a Mac; what it runs now is its foreground.
    let shell = ["zsh", "bash", "sh", "fish", "dash", "nu"].contains(&front_file.as_str());
    if front["pid"].is_u64() && shell {
        return Runs::Idle;
    }
    Runs::Other
}

/// The key `terminal-browser ls` gives the browser `pid` runs, the one on its terminal: browsers
/// share one background process, so the terminal tells them apart. An error when it can't be
/// reached, so it's never closed.
async fn browser_in(pid: u64, program: &Path) -> Result<String> {
    let unreachable =
        || anyhow::anyhow!("Couldn't reach the browser in the pane; close it to start a new one");
    let tty = tty_of(pid).await.ok_or_else(unreachable)?;
    // A browser just started may not be listed yet; one that doesn't answer won't be.
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let out = output(program, &["ls", "--all", "--json"])
            .await
            .ok_or_else(unreachable)?;
        if out.status.success()
            && let Ok(list) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(key) = browser_on(&list, &tty)
        {
            return Ok(key);
        }
    }
    Err(unreachable())
}

fn browser_on(list: &Value, tty: &str) -> Option<String> {
    list["browsers"]
        .as_array()?
        .iter()
        .find(|b| b["tty"] == tty)
        .and_then(|b| b["key"].as_str())
        .map(str::to_string)
}

/// `pid`'s controlling terminal, as `/dev/ttys009`.
async fn tty_of(pid: u64) -> Option<String> {
    let out = output(Path::new("ps"), &["-o", "tty=", "-p", &pid.to_string()]).await?;
    let tty = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tty = tty.trim_start_matches("/dev/");
    (out.status.success() && !matches!(tty, "" | "?" | "??")).then(|| format!("/dev/{tty}"))
}

fn blocks(window: &Value) -> impl Iterator<Item = &Value> {
    window["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|l| l["blocks"].as_array().into_iter().flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_urls_in_prose_and_markdown() {
        let text = "See https://a.dev/x. Also [docs](https://b.dev/y?q=1) and \
                    `http://localhost:3000/` or <https://c.dev>, then https:// alone.";
        assert_eq!(
            urls(text),
            [
                "https://a.dev/x",
                "https://b.dev/y?q=1",
                "http://localhost:3000/",
                "https://c.dev"
            ]
        );
    }

    #[test]
    fn opens_web_addresses_and_files_only() {
        for ok in ["https://x.dev", "HTTP://x.dev", "/tmp/a.html"] {
            assert_eq!(target(ok).unwrap(), ok);
        }
        for bare in ["localhost:3000", "localhost:3000/a?b", "example.com"] {
            assert_eq!(target(bare).unwrap(), format!("http://{bare}"));
        }
        assert_eq!(
            target("javascript:1/alert(1)").unwrap(),
            "http://javascript:1/alert(1)"
        );
        assert_eq!(target("file:///tmp/a%20b.html").unwrap(), "/tmp/a b.html");
        assert_eq!(target("file:///tmp/a.html#x").unwrap(), "/tmp/a.html");
        for bad in [
            "",
            " ",
            "javascript:alert(1)",
            "javascript:0;alert(1)",
            "java\tscript:alert(1)",
            "ssh://x",
            "vscode://file/x",
            "file://host/x",
            "file://javascript:alert(1)",
            "--allow-clipboard-read",
            "localhost:99999",
            "file:///tmp/a%00b.html",
            "foo bar",
            "http://",
            "http:///path",
            "https://a b",
            "//evil.dev/x",
            "file:////evil.dev/x",
            "file:///%2fevil.dev/x",
        ] {
            assert!(target(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn replaces_only_a_pane_with_nothing_running() {
        let browser = json!({"child": {"pid": 5, "name": "terminal-browse",
            "path": "/x/MacOS/terminal-browser"}, "foreground": {"pid": 5}});
        assert_eq!(runs(&browser), Runs::Browser(5));
        assert_eq!(runs(&json!({"last_exit": 0})), Runs::Idle);
        // As Rex reports a Mac shell pane: `login`, then the shell or what it runs.
        let login = json!({"pid": 7, "name": "login", "path": "/usr/bin/login"});
        let shell =
            json!({"child": login, "foreground": {"pid": 8, "name": "zsh", "path": "/bin/zsh"}});
        assert_eq!(runs(&shell), Runs::Idle);
        let busy = json!({"child": login, "foreground": {"pid": 9, "name": "sleep"}});
        assert_eq!(runs(&busy), Runs::Other);
        assert_eq!(runs(&json!({"child": login})), Runs::Other);
        let vim =
            json!({"child": {"pid": 8, "name": "nvim"}, "foreground": {"pid": 8, "name": "nvim"}});
        assert_eq!(runs(&vim), Runs::Other);
        let offer = json!({"child": {"pid": 4, "name": "tr3x", "path": "/x/bin/tr3x"}});
        assert_eq!(runs(&offer), Runs::Installer);
        // Just opened: no program yet, then `env` and the launcher before they exec it.
        assert_eq!(runs(&json!({})), Runs::Starting);
        assert_eq!(
            runs(&json!({"last_exit": null, "child": null})),
            Runs::Starting
        );
        let env = json!({"child": {"pid": 3, "name": "env", "path": "/usr/bin/env"}});
        assert_eq!(runs(&env), Runs::Starting);
        let launcher = json!({"child": {"pid": 3, "name": "sh", "path": "/bin/sh"},
            "foreground": {"pid": 3, "name": "sh", "path": "/bin/sh"}});
        assert_eq!(runs(&launcher), Runs::Starting);
        let wrapped = json!({"child": {"pid": 3, "name": "bash", "path": "/bin/bash"},
            "foreground": {"pid": 6, "name": "terminal-browse", "path": "/a/terminal-browser"}});
        assert_eq!(runs(&wrapped), Runs::Browser(6));
        let sh_wrapped = json!({"child": {"pid": 3, "name": "sh", "path": "/bin/sh"},
            "foreground": {"pid": 6, "name": "terminal-browse", "path": "/a/terminal-browser"}});
        assert_eq!(runs(&sh_wrapped), Runs::Browser(6));
        let sh_busy = json!({"child": {"pid": 3, "name": "sh", "path": "/bin/sh"},
            "foreground": {"pid": 9, "name": "nvim", "path": "/usr/bin/nvim"}});
        assert_eq!(runs(&sh_busy), Runs::Other);
    }

    #[test]
    fn lists_links_newest_first_once_and_skips_tool_output() {
        let state = ThreadState::from_snapshot(&json!({"projection": {
            "thread": {"id": "t"},
            "runs": [{"id": "r1", "ordinal": 1, "status": "completed"}],
            "turnItems": [
                {"id": "u", "runId": "r1", "ordinal": 1, "type": "user_message",
                    "text": "see https://old.dev"},
                {"id": "c", "runId": "r1", "ordinal": 2, "type": "command_execution",
                    "input": "curl https://tool.dev", "status": "completed"},
                {"id": "a", "runId": "r1", "ordinal": 3, "type": "assistant_message",
                    "text": "Try http://localhost:3000 or https://old.dev", "status": "completed"},
            ],
        }}))
        .unwrap();
        let ids: Vec<String> = items_in(&state, None)
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, ["http://localhost:3000", "https://old.dev"]);
    }

    #[test]
    fn short_titles_drop_the_scheme() {
        assert_eq!(short("https://example.com/"), "example.com");
    }

    #[test]
    fn finds_the_browser_on_the_panes_terminal() {
        let list = json!({"browsers": [
            {"key": "9-1", "tty": "/dev/ttys008"},
            {"key": "9-3", "tty": "/dev/ttys009"},
        ]});
        assert_eq!(browser_on(&list, "/dev/ttys009").as_deref(), Some("9-3"));
        assert_eq!(browser_on(&list, "/dev/ttys001"), None);
    }

    #[test]
    fn splits_off_the_whole_tiled_layout() {
        let window = json!({"layers": [
            {"kind": "tiled", "layout": {"split": {"split_id": "split:1"}}},
            {"kind": "floating", "layout": {"block_id": "block:f"}},
        ]});
        assert_eq!(anchor(&window, "block:c"), "split:1");
        let single = json!({"layers": [{"kind": "tiled", "layout": {"block_id": "block:c"}}]});
        assert_eq!(anchor(&single, "block:x"), "block:c");
    }

    #[test]
    fn files_split_script_uses_fs_browser_and_detects_older_rex() {
        let script = files_split_script("split:1", "/Users/me/repo with spaces");
        assert!(script.contains("com.superlogical.fs.browser"));
        assert!(script.contains("working_dir = d.dir"));
        assert!(script.contains("/Users/me/repo with spaces"));
        assert!(is_unsupported_files_error(
            "unknown flavor com.superlogical.fs.browser"
        ));
        assert!(is_unsupported_files_error("no creator for flavor"));
        assert!(!is_unsupported_files_error("working_dir does not exist"));
    }
}
