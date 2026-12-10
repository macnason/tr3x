//! Leaf (github.com/DeepanshuMishraa/leaf) in the pane beside a thread. Leaf reads Markdown,
//! PDF, EPUB, Office files and pictures, shows diffs and pull requests, draws a WebKit browser
//! and a simulator into the pane with kitty graphics, so every device looking at the session
//! sees the same thing. The browser pane uses it when it's installed, on macOS, where its
//! browser runs; terminal-browser stays for web pages without it.
//!
//! What the pane can show is a [`Target`], which the picker passes back as an id: a web
//! address, a file's path, or `diff:`, `pr:` or `sim:` and what they name.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Value, json};

/// How long Leaf and `simctl` get to answer while the picker lists.
const WAIT: Duration = Duration::from_secs(4);

pub const INSTALL: &str = "curl -fsSL https://leaf.dipxsy.app | sh";

/// Files Leaf reads, by extension. HTML goes to the browser.
const READS: &[&str] = &[
    "md", "markdown", "mdx", "rst", "txt", "pdf", "epub", "docx", "doc", "odt", "rtf", "pptx",
    "xlsx", "csv", "png", "jpg", "jpeg", "gif", "webp", "svg", "heic",
];
const PAGES: &[&str] = &["html", "htm"];

/// What the pane shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// An http(s) address, or an HTML file's path.
    Web(String),
    /// A document or picture.
    File(PathBuf),
    /// The changes in a folder against its branch's base.
    Diff(PathBuf),
    /// A pull request's address.
    Pr(String),
    /// A simulator's udid.
    Sim(String),
}

impl Target {
    /// A picker id, or what someone typed. `None` for a web address or anything else
    /// [`crate::browse`] checks as one.
    pub fn parse(raw: &str) -> Result<Option<Self>> {
        let raw = raw.trim();
        if raw.chars().any(char::is_control) {
            bail!("That can't open beside the thread");
        }
        if let Some(dir) = raw.strip_prefix("diff:") {
            let dir = PathBuf::from(dir);
            if !dir.is_absolute() || !dir.is_dir() {
                bail!("The thread's folder isn't on this machine");
            }
            return Ok(Some(Self::Diff(dir)));
        }
        if let Some(url) = raw.strip_prefix("pr:") {
            if !url.starts_with("https://") || url.contains(char::is_whitespace) {
                bail!("Not a pull request's address");
            }
            return Ok(Some(Self::Pr(url.to_string())));
        }
        if let Some(udid) = raw.strip_prefix("sim:") {
            if udid.is_empty()
                || udid.starts_with('-')
                || !udid
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            {
                bail!("Not a simulator");
            }
            return Ok(Some(Self::Sim(udid.to_string())));
        }
        let path = raw.strip_prefix("file://").unwrap_or(raw);
        if path.starts_with('/') && !path.starts_with("//") {
            let path = PathBuf::from(path);
            // A document, or any other file on this machine that isn't a page: Leaf reads
            // code and text too.
            if readable(&path)
                || (path.is_file() && !ext(&path).is_some_and(|e| PAGES.contains(&e.as_str())))
            {
                return Ok(Some(Self::File(path)));
            }
        }
        Ok(None)
    }

    /// The picker id that names it, which finds a kept pane showing it.
    pub fn key(&self) -> String {
        match self {
            Self::Web(url) => url.clone(),
            Self::File(path) => path.to_string_lossy().into_owned(),
            Self::Diff(dir) => format!("diff:{}", dir.display()),
            Self::Pr(url) => format!("pr:{url}"),
            Self::Sim(udid) => format!("sim:{udid}"),
        }
    }

    /// What the picker calls it.
    pub fn title(&self) -> String {
        match self {
            Self::Web(url) if url.starts_with('/') => file_name(url),
            Self::Web(url) => url
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .trim_end_matches('/')
                .chars()
                .take(80)
                .collect(),
            Self::File(path) => file_name(&path.to_string_lossy()),
            Self::Diff(_) => "Changes".into(),
            Self::Pr(url) => match pull_request(url) {
                Some((_, n)) => format!("Pull Request #{n}"),
                None => "Pull Request".into(),
            },
            Self::Sim(_) => "Simulator".into(),
        }
    }

    /// Leaf's arguments, and the folder it runs in.
    pub fn args(&self) -> (Vec<String>, Option<PathBuf>) {
        match self {
            Self::Web(url) => (vec!["browser".into(), url.clone()], None),
            Self::File(path) => (
                vec!["open".into(), path.to_string_lossy().into_owned()],
                path.parent().map(Path::to_path_buf),
            ),
            Self::Diff(dir) => (vec!["diff".into(), "--branch".into()], Some(dir.clone())),
            Self::Pr(url) => (vec!["pr".into(), url.clone()], None),
            Self::Sim(udid) => (vec!["sim".into(), "open".into(), udid.clone()], None),
        }
    }
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string())
}

fn ext(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// A file Leaf reads, not a page.
fn readable(path: &Path) -> bool {
    ext(path).is_some_and(|e| READS.contains(&e.as_str()))
}

/// Leaf: `TR3X_LEAF`, else on PATH, else where its installer, cargo or Homebrew put it.
pub fn program() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TR3X_LEAF") {
        let p = PathBuf::from(p);
        return executable(&p).then_some(p);
    }
    let home = crate::terminal_browser::home();
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(
            home.iter()
                .flat_map(|h| [h.join(".local/bin"), h.join(".cargo/bin")]),
        )
        .chain(["/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .filter(|d| d.is_absolute() && !d.to_string_lossy().contains('='))
        .map(|d| d.join("leaf"))
        .find(|p| executable(p))
}

fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    p.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Leaf for the pane: installed, on macOS, and not turned off with
/// `TR3X_BROWSER=terminal-browser`.
pub fn usable() -> Option<PathBuf> {
    if !cfg!(target_os = "macos")
        || std::env::var("TR3X_BROWSER").is_ok_and(|v| v == "terminal-browser")
    {
        return None;
    }
    program()
}

/// What the pane runs: Leaf on `target`, holding the pane open on an error until Enter, as
/// Rex closes a pane when its program exits.
pub fn argv(leaf: &Path, target: &Target) -> (Vec<String>, Option<PathBuf>) {
    let (args, dir) = target.args();
    let mut argv: Vec<String> = [
        "/usr/bin/env",
        &format!("PATH={}", search_path()),
        "/bin/sh",
        "-c",
        r#""$@"; s=$?; if [ "$s" -ne 0 ]; then printf '\nPress Enter to close.'; read -r _; fi; exit "$s""#,
        "leaf-beside",
    ]
    .map(String::from)
    .to_vec();
    argv.push(leaf.to_string_lossy().into_owned());
    argv.extend(args);
    (argv, dir)
}

/// A PATH for Leaf, which runs `gh` and `git`: this one, then where Homebrew, cargo and
/// installers put tools, as a pane started without a login shell has none of them.
fn search_path() -> String {
    let home = crate::terminal_browser::home();
    let here = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&here).collect();
    dirs.extend(
        home.iter()
            .flat_map(|h| [h.join(".local/bin"), h.join(".cargo/bin")]),
    );
    dirs.extend(
        [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
        ]
        .map(PathBuf::from),
    );
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| {
        d.is_absolute() && !d.to_string_lossy().contains([':', '=']) && seen.insert(d.clone())
    });
    std::env::join_paths(dirs)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Absolute paths to files Leaf opens in `text`, in order: Markdown links and bare paths,
/// without a `:line` suffix or trailing punctuation, and only those on this machine.
pub fn paths(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while let Some(at) = text[i..].find('/') {
        let start = i + at;
        i = start + 1;
        let before = start.checked_sub(1).map(|b| bytes[b]);
        if !matches!(
            before,
            None | Some(b' ' | b'\n' | b'\t' | b'(' | b'`' | b'[' | b'<' | b'"' | b'\'')
        ) {
            continue;
        }
        let tail = &text[start..];
        let end = tail
            .find(|c: char| c.is_whitespace() || "<>\"'`|)]".contains(c))
            .unwrap_or(tail.len());
        i = start + end.max(1);
        let mut raw = tail[..end].trim_end_matches(['.', ',', ';', '!', '?', '*', '_']);
        // `file.md:42` or `file.md:42:7`
        for _ in 0..2 {
            if let Some((head, n)) = raw.rsplit_once(':')
                && !n.is_empty()
                && n.bytes().all(|b| b.is_ascii_digit())
            {
                raw = head;
            }
        }
        let path = PathBuf::from(raw);
        let wanted =
            ext(&path).is_some_and(|e| READS.contains(&e.as_str()) || PAGES.contains(&e.as_str()));
        if wanted && path.is_file() {
            out.push(path);
        }
    }
    out
}

/// A GitHub pull request's repository and number, from its address.
pub fn pull_request(url: &str) -> Option<(String, u64)> {
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.split(['/', '?', '#']);
    let (owner, repo, pull, n) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if pull != "pull" || owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((format!("{owner}/{repo}"), n.parse().ok()?))
}

/// A path's picker item.
pub fn file_item(path: &Path) -> Value {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let page = ext(path).is_some_and(|e| PAGES.contains(&e.as_str()));
    let icon = match ext(path).as_deref() {
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "heic") => "document",
        _ if page => "globe",
        _ => "document",
    };
    let dir = path
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_default();
    json!({"id": path.to_string_lossy(), "title": name, "subtitle": short_dir(&dir), "icon": icon})
}

fn short_dir(dir: &str) -> String {
    match crate::terminal_browser::home()
        .and_then(|h| dir.strip_prefix(&*h.to_string_lossy()).map(String::from))
    {
        Some(rest) => format!("~{rest}"),
        None => dir.to_string(),
    }
}

async fn output(program: &Path, args: &[&str]) -> Option<String> {
    let mut c = tokio::process::Command::new(program);
    c.args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null());
    let out = tokio::time::timeout(WAIT, c.output()).await.ok()?.ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The simulator the pane opens: a booted one, else Leaf's first iPhone. Only once
/// `leaf sim install` has turned simulators on.
pub async fn simulator(leaf: &Path) -> Option<(String, String)> {
    let on = output(leaf, &["config", "--simulator"]).await?;
    if on.trim() != "true" {
        return None;
    }
    let listed: Vec<Value> = serde_json::from_str(&output(leaf, &["sim", "--list"]).await?).ok()?;
    let booted = output(
        Path::new("/usr/bin/xcrun"),
        &["simctl", "list", "devices", "booted", "-j"],
    )
    .await
    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
    .map(|v| {
        v["devices"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .flat_map(|l| l.as_array().into_iter().flatten())
            .filter_map(|d| d["udid"].as_str().map(String::from))
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    let pick = listed
        .iter()
        .find(|d| {
            d["id"]
                .as_str()
                .is_some_and(|id| booted.iter().any(|b| b == id))
        })
        .or_else(|| listed.iter().find(|d| d["icon"] == "iphone"))?;
    Some((
        pick["id"].as_str()?.to_string(),
        pick["title"].as_str()?.to_string(),
    ))
}

/// The thread's own things for the picker, before its links: its changes, its pull request, a
/// simulator. Only what Leaf can show here.
pub async fn extras(thread: &Value, folder: Option<&str>) -> Vec<Value> {
    let Some(leaf) = usable() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(dir) = folder.filter(|d| Path::new(d).join(".git").exists()) {
        out.push(json!({"id": format!("diff:{dir}"), "title": "Changes", "subtitle": short_dir(dir), "icon": "code"}));
    }
    if let Some(pr) = crate::pr::linked(thread)
        && let Some(url) = pr["url"].as_str()
    {
        let title = match pr["number"].as_u64() {
            Some(n) => format!("Pull Request #{n}"),
            None => "Pull Request".into(),
        };
        let state = pr["snapshot"]["state"].as_str().unwrap_or_default();
        out.push(
            json!({"id": format!("pr:{url}"), "title": title, "subtitle": state, "icon": "branch"}),
        );
    }
    if let Some((udid, name)) = simulator(&leaf).await {
        out.push(json!({"id": format!("sim:{udid}"), "title": "Simulator", "subtitle": name, "icon": "package"}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_name_what_they_open() {
        let dir = std::env::temp_dir();
        let d = dir.to_string_lossy();
        assert_eq!(
            Target::parse(&format!("diff:{d}")).unwrap(),
            Some(Target::Diff(dir.clone()))
        );
        assert!(Target::parse("diff:relative").is_err());
        assert_eq!(
            Target::parse("pr:https://github.com/o/r/pull/1").unwrap(),
            Some(Target::Pr("https://github.com/o/r/pull/1".into()))
        );
        assert!(Target::parse("pr:file:///etc").is_err());
        assert_eq!(
            Target::parse("sim:ABC-123").unwrap(),
            Some(Target::Sim("ABC-123".into()))
        );
        assert!(Target::parse("sim:--device").is_err());
        assert!(Target::parse("sim:a b").is_err());
        assert_eq!(
            Target::parse("/x/plan.md").unwrap(),
            Some(Target::File("/x/plan.md".into()))
        );
        assert_eq!(Target::parse("/x/page.html").unwrap(), None);
        assert_eq!(Target::parse("https://a.b").unwrap(), None);
    }

    #[test]
    fn reads_pull_request_links() {
        assert_eq!(
            pull_request("https://github.com/o/r/pull/58"),
            Some(("o/r".into(), 58))
        );
        assert_eq!(
            pull_request("https://github.com/o/r/pull/58/files"),
            Some(("o/r".into(), 58))
        );
        assert_eq!(pull_request("https://github.com/o/r/issues/58"), None);
    }

    #[test]
    fn finds_paths_to_files_on_this_machine() {
        let dir = tempdir();
        let md = dir.join("plan.md");
        let pdf = dir.join("spec.pdf");
        std::fs::write(&md, "#").unwrap();
        std::fs::write(&pdf, "%PDF").unwrap();
        let text = format!(
            "See [plan]({}) and `{}:12`, also {}/missing.md and http://x/y.md.",
            md.display(),
            pdf.display(),
            dir.display()
        );
        assert_eq!(paths(&text), vec![md, pdf]);
    }

    fn tempdir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("tr3x-leaf-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
