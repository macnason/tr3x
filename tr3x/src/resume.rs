//! Program Resume Protocol (OSC 7577): tells Rex how to start this pane again after a server
//! restart or crash, so thread tabs come back directly instead of as bare shells waiting for
//! sync to restart them.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>

use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;

use crate::term::out;

/// The token environment variable a terminal sets for OSC 7577 authentication.
const TOKEN_ENV: &str = "OSC7577_TOKEN";
/// Minimum total sequence length guaranteed by every conformant terminal.
const MAX_SEQUENCE_BYTES: usize = 2048;
/// Minimum argv count guaranteed by every conformant terminal.
const MAX_ARGV: usize = 64;

/// Token captured at process startup before any child process is spawned.
static TOKEN: OnceLock<String> = OnceLock::new();

/// Captures `OSC7577_TOKEN` and removes it from the environment so child processes (`ssh`,
/// Chromium, `rex`, etc.) cannot inherit it. Call before any other thread starts.
pub fn note_token() {
    if let Ok(raw) = std::env::var(TOKEN_ENV) {
        if valid_token(&raw) {
            let _ = TOKEN.set(raw);
        }
        // SAFETY: no other thread exists yet.
        unsafe { std::env::remove_var(TOKEN_ENV) };
    }
}

/// Passes the captured token back to a replacement process created by `exec` (`start_again`).
pub fn restore_token(command: &mut std::process::Command) {
    if let Some(token) = TOKEN.get() {
        command.env(TOKEN_ENV, token);
    }
}

/// Holds a registered OSC 7577 resume command for the lifetime of a pane.
///
/// Intentionally does NOT emit `clear=1` on `Drop`: SIGHUP/SIGTERM and PTY EOF during a Rex
/// server restart drop the running future, and the OSC 7577 spec forbids clearing on terminal
/// shutdown (doing so would delete the record right when restoration is needed). If the pane
/// exits while the terminal stays open, the terminal drops the record when `pid` exits.
pub struct Resume {
    token: Option<String>,
    argv: Vec<String>,
    last_time: u64,
}

impl Resume {
    /// Registers `argv` (and optional `cwd`) with the terminal if `OSC7577_TOKEN` was provided.
    pub fn start(argv: Vec<String>, cwd: Option<&Path>) -> Resume {
        let token = TOKEN
            .get()
            .cloned()
            .or_else(|| std::env::var(TOKEN_ENV).ok().filter(|t| valid_token(t)));
        Self::start_with(token, argv, cwd, out)
    }

    fn start_with(
        token: Option<String>,
        argv: Vec<String>,
        cwd: Option<&Path>,
        emit: impl FnMut(&str),
    ) -> Resume {
        let mut resume = Resume {
            token,
            argv,
            last_time: 0,
        };
        resume.report_with(cwd, emit);
        resume
    }

    /// Updates the reported working directory after the pane moves into a thread's folder.
    pub fn set_cwd(&mut self, cwd: &Path) {
        if self.token.is_some() {
            self.report_with(Some(cwd), out);
        }
    }

    fn report_with(&mut self, cwd: Option<&Path>, mut emit: impl FnMut(&str)) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        let now = self.next_time();
        let pid = std::process::id();
        let cwd_str = cwd.and_then(|p| p.to_str());
        let seq = format_report(pid, now, &self.argv, cwd_str, token)
            .or_else(|| cwd_str.and_then(|_| format_report(pid, now, &self.argv, None, token)));
        if let Some(seq) = seq {
            emit(&seq);
            self.last_time = now;
        }
    }

    /// Ensures timestamps never go backwards relative to the previous report from this pid.
    fn next_time(&self) -> u64 {
        unix_now().max(self.last_time).max(1)
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1)
}

/// Token rules from OSC 7577: 22..=64 bytes of `[A-Za-z0-9_-]`.
fn valid_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn has_control(s: &str) -> bool {
    s.chars().any(char::is_control)
}

/// First argv element must be an absolute path or a bare command name (not starting with `-`,
/// no `/`). Every element must be free of control characters.
fn valid_argv(argv: &[String]) -> bool {
    let Some(first) = argv.first() else {
        return false;
    };
    if argv.len() > MAX_ARGV || first.is_empty() {
        return false;
    }
    let valid_first = first.starts_with('/') || (!first.starts_with('-') && !first.contains('/'));
    valid_first && argv.iter().all(|a| !has_control(a))
}

fn valid_cwd(cwd: &str) -> bool {
    cwd.starts_with('/') && !has_control(cwd)
}

/// Builds a complete OSC 7577 report sequence, returning `None` if any spec constraint fails
/// or the resulting sequence exceeds 2048 bytes.
fn format_report(
    pid: u32,
    time: u64,
    argv: &[String],
    cwd: Option<&str>,
    token: &str,
) -> Option<String> {
    if pid == 0 || time == 0 || !valid_token(token) || !valid_argv(argv) {
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let encoded_argv: Vec<String> = argv.iter().map(|a| b64.encode(a.as_bytes())).collect();
    let mut body = format!("pid={pid}:time={time}:argv={}", encoded_argv.join(","));
    if let Some(dir) = cwd {
        if !valid_cwd(dir) {
            return None;
        }
        body.push_str(":cwd=");
        body.push_str(&b64.encode(dir.as_bytes()));
    }
    finish_sequence(&body, token)
}

fn finish_sequence(body: &str, token: &str) -> Option<String> {
    let mut mac_input = Vec::with_capacity(body.len() + 1 + token.len());
    mac_input.extend_from_slice(body.as_bytes());
    mac_input.push(b':');
    mac_input.extend_from_slice(token.as_bytes());
    let mac = sha256_hex(&mac_input);
    let seq = format!("\x1b]7577;{body}:mac={mac}\x1b\\");
    (seq.len() <= MAX_SEQUENCE_BYTES).then_some(seq)
}

/// Pure-Rust SHA-256 (FIPS 180-4) as 64 lowercase hex characters.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }

    let mut hex = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(hex, "{word:08x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn matches_osc_7577_spec_example() {
        // Literal example from https://www.superlogical.com/rex/docs/build/program-resume:
        // "nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim" with token
        // "dummy-token-replace-me".
        let seq = format_report(
            74877,
            1795543200,
            &[
                "nvim".into(),
                "-S".into(),
                "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
            ],
            None,
            "dummy-token-replace-me",
        )
        .unwrap();
        assert_eq!(
            seq,
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
        );
    }

    #[test]
    fn formats_report_with_cwd_and_preserves_record_on_drop() {
        let token = "dummy-token-replace-me";
        let argv = vec![
            "/Users/me/.local/bin/tr3x".to_string(),
            "chat".to_string(),
            "env1/thread-1".to_string(),
        ];
        let mut emitted = Vec::new();
        {
            let mut resume = Resume::start_with(
                Some(token.to_string()),
                argv,
                Some(Path::new("/Users/me/repo")),
                |s| emitted.push(s.to_string()),
            );
            assert_eq!(emitted.len(), 1);
            assert!(emitted[0].contains(":cwd="));
            resume.report_with(Some(Path::new("/Users/me/repo-wt")), |s| {
                emitted.push(s.to_string())
            });
            assert_eq!(emitted.len(), 2);
            // Dropping on signal cancellation or PTY EOF must not emit clear=1.
        }
        assert_eq!(emitted.len(), 2);
        assert!(emitted.iter().all(|s| !s.contains("clear=1")));
    }

    #[test]
    fn omits_cwd_when_only_cwd_pushes_report_past_limit() {
        let token = "dummy-token-replace-me";
        let argv = vec!["/bin/tr3x".to_string(), "chat".to_string()];
        let long_cwd = format!("/{}", "a".repeat(1900));
        let mut emitted = Vec::new();
        let _resume = Resume::start_with(
            Some(token.to_string()),
            argv,
            Some(Path::new(&long_cwd)),
            |s| emitted.push(s.to_string()),
        );
        assert_eq!(emitted.len(), 1);
        assert!(!emitted[0].contains(":cwd="));
        assert!(emitted[0].len() <= MAX_SEQUENCE_BYTES);
    }

    #[test]
    fn rejects_invalid_tokens_argv_cwd_and_oversized_reports() {
        let token = "dummy-token-replace-me";
        let ok = vec!["/bin/tr3x".to_string(), "chat".to_string()];
        assert!(format_report(1, 1, &ok, None, "short").is_none());
        assert!(format_report(1, 1, &ok, None, "has spaces in the token value!!").is_none());
        assert!(format_report(1, 1, &["./tr3x".into()], None, token).is_none());
        assert!(format_report(1, 1, &["-tr3x".into()], None, token).is_none());
        assert!(format_report(1, 1, &["/bin/tr3x".into(), "a\nb".into()], None, token).is_none());
        assert!(format_report(1, 1, &["tr3x".into(), "chat".into()], None, token).is_some());
        assert!(format_report(1, 1, &ok, Some("relative/dir"), token).is_none());
        let huge = vec!["/bin/tr3x".to_string(), "x".repeat(2000)];
        assert!(format_report(1, 1, &huge, None, token).is_none());
    }
}
