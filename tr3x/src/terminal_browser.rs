//! Installs terminal-browser for the browser pane, as its own installer does: the release
//! terminal-browser.sh/install names for this machine, checked against the SHA-256 that script
//! gives, unpacked to ~/.local/share/terminal-browser/app with ~/.local/bin/terminal-browser
//! starting it. tr3x never installs it on its own; the pane that opens without it offers to.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

const SCRIPT: &str = "https://terminal-browser.sh/install";

/// A release, as a row of the install script's `PLATFORMS`.
#[derive(Debug, PartialEq)]
pub struct Release {
    pub version: String,
    url: String,
    sha256: String,
    /// Bytes.
    pub size: u64,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Where the launcher goes, which [`crate::browse::program`] finds.
pub fn target() -> PathBuf {
    home().join(".local/bin/terminal-browser")
}

fn app_dir() -> PathBuf {
    home().join(".local/share/terminal-browser/app")
}

/// This machine as the install script names it: `darwin-arm64`, `linux-x64`…
fn platform() -> Option<&'static str> {
    let arm = cfg!(target_arch = "aarch64")
        || (cfg!(target_os = "macos") && cfg!(target_arch = "x86_64") && translated());
    match (cfg!(target_os = "macos"), cfg!(target_os = "linux"), arm) {
        (true, _, true) => Some("darwin-arm64"),
        (true, _, false) if cfg!(target_arch = "x86_64") => Some("darwin-x64"),
        (_, true, true) => Some("linux-arm64"),
        (_, true, false) if cfg!(target_arch = "x86_64") => Some("linux-x64"),
        _ => None,
    }
}

/// An Intel build running under Rosetta, which wants the Apple silicon release.
fn translated() -> bool {
    std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "sysctl.proc_translated"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
}

/// The release `script` names for `platform`.
fn release_in(script: &str, platform: &str) -> Option<Release> {
    let version = script
        .lines()
        .find_map(|l| l.trim().strip_prefix("VERSION="))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_default();
    script.lines().find_map(|line| {
        let line = line.trim().trim_start_matches("PLATFORMS=");
        let words: Vec<&str> = line
            .split_whitespace()
            .map(|w| w.trim_matches('"'))
            .collect();
        let [name, url, sha256, size] = words.as_slice() else {
            return None;
        };
        (*name == platform
            && url.starts_with("https://")
            && sha256.len() == 64
            && sha256.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| Release {
            version: version.clone(),
            url: url.to_string(),
            sha256: sha256.to_lowercase(),
            size: size.parse().unwrap_or(0),
        })
    })
}

/// The release terminal-browser's installer would fetch for this machine.
pub async fn latest() -> Result<Release> {
    let platform = platform().context("terminal-browser has no build for this machine")?;
    let script = crate::update::curl(&[SCRIPT])
        .await
        .context("couldn't reach terminal-browser.sh")?;
    release_in(&String::from_utf8_lossy(&script), platform)
        .with_context(|| format!("terminal-browser.sh lists no {platform} build"))
}

/// Downloads `release`, checks it, and installs it. Returns the launcher, and any system
/// libraries Linux is missing for it.
pub async fn install(release: &Release) -> Result<(PathBuf, Vec<String>)> {
    let dir = crate::state::dir().join("terminal-browser-download");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let result = fetch_into(release, &dir).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn fetch_into(release: &Release, dir: &Path) -> Result<(PathBuf, Vec<String>)> {
    let tarball = dir.join("terminal-browser.tar.gz");
    let tarball_s = tarball.to_string_lossy().into_owned();
    // It's well over 100 MB.
    crate::update::curl(&["--max-time", "1800", "-o", &tarball_s, &release.url])
        .await
        .context("couldn't download terminal-browser")?;
    if crate::update::sha256(&tarball).await? != release.sha256 {
        bail!("terminal-browser's download doesn't match its checksum");
    }
    let app = app_dir();
    let fresh = app.with_extension("new");
    let _ = std::fs::remove_dir_all(&fresh);
    std::fs::create_dir_all(&fresh)?;
    let status = tokio::process::Command::new("tar")
        .arg("-xzf")
        .arg(&tarball)
        .arg("-C")
        .arg(&fresh)
        .args(["--strip-components", "1"])
        .status()
        .await?;
    if !status.success() || !fresh.join("bin/terminal-browser").is_file() {
        let _ = std::fs::remove_dir_all(&fresh);
        bail!("couldn't unpack terminal-browser");
    }
    let _ = std::fs::remove_dir_all(&app);
    std::fs::rename(&fresh, &app)?;
    if crate::platform::MAC {
        // A download can be quarantined; this one was asked for.
        let _ = std::process::Command::new("/usr/bin/xattr")
            .args(["-dr", "com.apple.quarantine"])
            .arg(&app)
            .output();
    }
    let target = target();
    std::fs::create_dir_all(target.parent().context("no home folder")?)?;
    let tmp = target.with_extension("new");
    std::fs::write(&tmp, launcher(&app.join("bin/terminal-browser")))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, &target)?;
    Ok((target, missing_libraries(&app)))
}

/// The script at ~/.local/bin/terminal-browser, as its installer writes it.
fn launcher(program: &Path) -> String {
    let quoted = program.to_string_lossy().replace('\'', r"'\''");
    format!("#!/bin/sh\nexec '{quoted}' \"$@\"\n")
}

/// System libraries Chromium needs that Linux doesn't have, from `ldd`.
fn missing_libraries(app: &Path) -> Vec<String> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    let Ok(out) = std::process::Command::new("ldd")
        .arg(app.join("electron/pixel"))
        .output()
    else {
        return Vec::new();
    };
    let mut missing: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains("not found"))
        .filter_map(|l| l.split_whitespace().next().map(str::to_string))
        .collect();
    missing.sort();
    missing.dedup();
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_release_for_this_platform_from_the_script() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let script = format!(
            "#!/bin/bash\nVERSION=\"v0.19.0\"\nPLATFORMS=\"darwin-arm64 https://x.sh/d.tar.gz {a} 136774561\n\
             linux-x64 https://x.sh/l.tar.gz {b} 143362185\n\
             linux-arm64 http://x.sh/insecure.tar.gz {a} 1\"\n"
        );
        assert_eq!(
            release_in(&script, "darwin-arm64"),
            Some(Release {
                version: "v0.19.0".into(),
                url: "https://x.sh/d.tar.gz".into(),
                sha256: a.clone(),
                size: 136774561,
            })
        );
        let linux = release_in(&script, "linux-x64").unwrap();
        assert_eq!(
            (linux.url.as_str(), linux.sha256),
            ("https://x.sh/l.tar.gz", "b".repeat(64))
        );
        assert_eq!(release_in(&script, "linux-arm64"), None);
        assert_eq!(release_in(&script, "windows-x64"), None);
    }

    #[test]
    fn the_launcher_quotes_its_path() {
        assert_eq!(
            launcher(Path::new("/h/it's/bin/terminal-browser")),
            "#!/bin/sh\nexec '/h/it'\\''s/bin/terminal-browser' \"$@\"\n"
        );
    }

    #[test]
    fn there_is_a_release_for_this_machine() {
        assert!(platform().is_some());
    }

    /// Fetches the real release into a throwaway home. It needs the network, so it runs only
    /// on request: `cargo test -p tr3x installs_terminal_browser -- --ignored --test-threads=1`.
    #[tokio::test]
    #[ignore]
    async fn installs_terminal_browser_from_its_release() {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: this test runs on its own, with --test-threads=1.
        unsafe {
            std::env::set_var("HOME", home.path());
            std::env::set_var("TR3X_STATE_DIR", home.path().join("state"));
        }
        let release = latest().await.unwrap();
        let (at, _) = install(&release).await.unwrap();
        assert_eq!(at, home.path().join(".local/bin/terminal-browser"));
        assert!(app_dir().join("bin/terminal-browser").is_file());
        assert!(!home.path().join("state/terminal-browser-download").exists());
    }
}
