//! A dev server an agent starts on another machine says `http://localhost:5173`, which on this
//! Mac is nothing. So while a thread on a machine tr3x reaches over SSH or a Rex host is open,
//! each localhost port its latest run names in a reply is forwarded to the same port here
//! (`ssh -L` or `rex -S <host> forward new -L`), to whichever of `127.0.0.1` and `::1` answers
//! there, once it answers as a web server. The link then opens as written on this Mac, and
//! Rex's own ⌘-click forwarding carries it on to a laptop or phone looking at the session. A
//! port already taken here is left alone, and so are the ports databases and Docker listen on.
//! The forwards close with the pane.

use std::collections::HashMap;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;
use t3client::env::Env;
use t3client::projection::ThreadState;
use t3client::store::Via;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;

/// Services that listen on localhost and aren't for a browser: Postgres, MySQL, Redis,
/// MongoDB, Elasticsearch, memcached, RabbitMQ, Consul, etcd, Docker's API, the kubelet.
const NOT_WEB: [u16; 15] = [
    5432, 3306, 6379, 27017, 9200, 9300, 11211, 5672, 15672, 8500, 2379, 2375, 2376, 4243, 10250,
];

struct Hold {
    task: JoinHandle<()>,
    /// It stopped trying: the port is taken here, or nothing there answered in time.
    gave_up: Arc<AtomicBool>,
}

/// How this machine reaches the remote thread's host to forward a localhost port.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Transport {
    Ssh(String),
    Rex { bin: PathBuf, host: String },
}

impl Transport {
    /// Command and arguments executed under [`WATCH`] to forward `127.0.0.1:<port>` to
    /// `<target>:<port>` on the remote host.
    fn argv(&self, port: u16, target: &str) -> Vec<String> {
        let spec = format!("127.0.0.1:{port}:{target}:{port}");
        match self {
            Transport::Ssh(host) => vec![
                "ssh".into(),
                "-N".into(),
                "-o".into(),
                "BatchMode=yes".into(),
                "-o".into(),
                "ExitOnForwardFailure=yes".into(),
                "-o".into(),
                "ServerAliveInterval=30".into(),
                "-o".into(),
                "ConnectTimeout=8".into(),
                "-L".into(),
                spec,
                "--".into(),
                host.clone(),
            ],
            Transport::Rex { bin, host } => vec![
                bin.to_string_lossy().into_owned(),
                "--autostart=false".into(),
                format!("--server={host}"),
                "forward".into(),
                "new".into(),
                "-L".into(),
                spec,
            ],
        }
    }
}

pub struct Forwards {
    /// How the thread's machine is reached for port forwarding. None for this machine and
    /// machines paired only by a link, which get no forwards.
    via: Option<Transport>,
    held: HashMap<u16, Hold>,
}

impl Drop for Forwards {
    fn drop(&mut self) {
        for hold in self.held.values() {
            hold.task.abort();
        }
    }
}

impl Forwards {
    /// Whether any port is forwarded, or being tried: starting the pane again would stop it.
    pub fn holding(&self) -> bool {
        !self.held.is_empty()
    }

    pub fn of(env: &Env) -> Forwards {
        let machine = env.machine();
        let via = match machine.via {
            Via::Ssh => machine
                .ssh
                .clone()
                .filter(|h| !h.is_empty())
                .map(Transport::Ssh),
            Via::Rex => machine
                .rex
                .clone()
                .filter(|h| !h.is_empty())
                .map(|host| Transport::Rex {
                    bin: crate::rex::Rex::find().bin,
                    host,
                }),
            _ => None,
        };
        Forwards {
            via,
            held: HashMap::new(),
        }
    }

    /// Forwards the ports the thread's latest run names that aren't yet. One whose forward
    /// ended, such as when the connection dropped, is tried again; one it gave up on isn't.
    pub fn follow(&mut self, state: &ThreadState) {
        let Some(via) = self.via.clone() else {
            return;
        };
        for port in ports_in_latest_run(state) {
            let again = match self.held.get(&port) {
                None => true,
                Some(h) => h.task.is_finished() && !h.gave_up.load(Ordering::Relaxed),
            };
            if again {
                let gave_up = Arc::new(AtomicBool::new(false));
                let task = tokio::spawn(hold(via.clone(), port, gave_up.clone()));
                self.held.insert(port, Hold { task, gave_up });
            }
        }
    }
}

/// Where a dev server on the other machine listens: `localhost` can be either.
const TARGETS: [&str; 2] = ["127.0.0.1", "[::1]"];
/// A server the agent names before it's up gets this many tries, `RETRY` apart.
const TRIES: u32 = 12;
const RETRY: Duration = Duration::from_secs(10);

/// Runs `"$@"`, and stops it when tr3x's pipe closes, however tr3x ends: sends SIGTERM first
/// so `rex forward new` removes its remote tunnel block and `ssh` closes cleanly, then
/// escalates to SIGKILL directly on `$p` after ~1.5 s if the child ignores or hangs on SIGTERM.
/// A background job's stdin is `/dev/null`, so the pipe goes to the watcher as fd 3.
const WATCH: &str = "exec 3<&0; \"$@\" </dev/null & p=$!; \
    (read _ <&3; kill -TERM $p 2>/dev/null; i=0; \
     while [ $i -lt 15 ] && kill -0 $p 2>/dev/null; do sleep 0.1; i=$((i + 1)); done; \
     kill -KILL $p 2>/dev/null) & wait $p";

/// Holds `127.0.0.1:PORT` here on the other machine's `PORT`, for as long as the forward runs,
/// while the port is free here. Each try forwards to one address there and checks that it
/// answers.
async fn hold(via: Transport, port: u16, gave_up: Arc<AtomicBool>) {
    for _ in 0..TRIES {
        for target in TARGETS {
            if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err() {
                gave_up.store(true, Ordering::Relaxed);
                return;
            }
            // No `kill_on_drop`: killing `/bin/sh` before it forks the watcher would leave `$p`
            // orphaned. Dropping `pipe` delivers EOF so the watcher terminates `$p` cleanly.
            let Ok(mut child) = Command::new("/bin/sh")
                .args(["-c", WATCH, "sh"])
                .args(via.argv(port, target))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                gave_up.store(true, Ordering::Relaxed);
                return;
            };
            // `wait` closes the child's stdin, which is the pipe that keeps the forward going.
            let pipe = child.stdin.take();
            if answers(&mut child, port).await {
                let _ = child.wait().await;
                return;
            }
            // Closing the pipe triggers the watcher's SIGTERM -> SIGKILL escalation on `$p`.
            drop(pipe);
            if tokio::time::timeout(Duration::from_millis(2500), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
            for _ in 0..20 {
                if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        tokio::time::sleep(RETRY).await;
    }
    gave_up.store(true, Ordering::Relaxed);
}

/// Whether the forward reaches a web server: an HTTP request through it gets an HTTP answer,
/// or a TLS one from a server on https. Through a forward with nothing behind it, ssh accepts
/// the connection here and then drops it.
async fn answers(ssh: &mut Child, port: u16) -> bool {
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if ssh.try_wait().ok().flatten().is_some() {
            return false;
        }
        let Ok(mut stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await else {
            continue;
        };
        let request = format!("HEAD / HTTP/1.0\r\nHost: localhost:{port}\r\n\r\n");
        if stream.write_all(request.as_bytes()).await.is_err() {
            return false;
        }
        let mut head = [0u8; 5];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut head)).await;
        return matches!(read, Ok(Ok(n)) if n > 0 && is_web(&head[..n]));
    }
    false
}

/// The start of an HTTP response, or a TLS record (an alert or a handshake).
fn is_web(head: &[u8]) -> bool {
    b"HTTP/".starts_with(head) && head.len() >= 4 || matches!(head.first(), Some(0x15 | 0x16))
}

/// The localhost ports the agent's replies in the latest run link to.
fn ports_in_latest_run(state: &ThreadState) -> Vec<u16> {
    let Some(run) = state
        .latest_run()
        .and_then(|r| r.get("id"))
        .and_then(Value::as_str)
    else {
        return Vec::new();
    };
    let mut ports = Vec::new();
    for item in state.items() {
        if item.get("runId").and_then(Value::as_str) != Some(run)
            || item.get("type").and_then(Value::as_str) != Some("assistant_message")
        {
            continue;
        }
        for port in ports_in(item.get("text").and_then(Value::as_str).unwrap_or("")) {
            if !ports.contains(&port) {
                ports.push(port);
            }
        }
    }
    ports
}

/// Ports of `http(s)://localhost:PORT` links in `text`, and the same for `127.0.0.1`,
/// `0.0.0.0` and `[::1]`. Below 1024 is a system's, not a dev server's.
fn ports_in(text: &str) -> Vec<u16> {
    const HOSTS: [&str; 4] = ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::1]:"];
    let mut ports = Vec::new();
    for scheme in ["http://", "https://"] {
        for (at, _) in text.match_indices(scheme) {
            let rest = &text[at + scheme.len()..];
            let Some(after) = HOSTS.iter().find_map(|h| rest.strip_prefix(h)) else {
                continue;
            };
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            let next = after[digits.len()..].chars().next();
            if next.is_some_and(|c| c.is_ascii_alphanumeric()) {
                continue;
            }
            if let Ok(port) = digits.parse::<u16>()
                && port >= 1024
                && !NOT_WEB.contains(&port)
                && !ports.contains(&port)
            {
                ports.push(port);
            }
        }
    }
    ports
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn finds_localhost_ports_in_links() {
        let text = "Running at http://localhost:5173/ and https://127.0.0.1:8443/app, \
                    API on http://0.0.0.0:3000. Not http://localhost:80, http://localhost:5432, \
                    http://localhost:5173x, http://example.com:9000 or http://[::1]:abc";
        assert_eq!(ports_in(text), vec![5173, 3000, 8443]);
        assert_eq!(ports_in("http://[::1]:4000"), vec![4000]);
        assert!(ports_in("localhost:5173 without a scheme").is_empty());
    }

    #[test]
    fn only_the_latest_runs_replies_count() {
        let state = ThreadState::from_snapshot(&json!({"projection": {
            "thread": {"id": "t"},
            "runs": [{"id": "r1", "ordinal": 1}, {"id": "r2", "ordinal": 2}],
            "turnItems": [
                {"id": "a", "runId": "r1", "ordinal": 1, "type": "assistant_message",
                 "text": "http://localhost:3000"},
                {"id": "b", "runId": "r2", "ordinal": 2, "type": "command_execution",
                 "input": "curl http://localhost:4000"},
                {"id": "c", "runId": "r2", "ordinal": 3, "type": "assistant_message",
                 "text": "Up on http://localhost:5173/"},
            ],
        }}))
        .unwrap();
        assert_eq!(ports_in_latest_run(&state), vec![5173]);
    }

    #[test]
    fn a_web_server_answers_in_http_or_tls() {
        assert!(is_web(b"HTTP/"));
        assert!(is_web(b"HTTP"));
        assert!(is_web(&[0x15, 3, 3, 0, 2]));
        assert!(!is_web(b"E\0\0\0n"));
        assert!(!is_web(b"-ERR "));
        assert!(!is_web(b"H"));
    }

    /// `TR3X_FORWARD_HOST=devbox TR3X_FORWARD_PORT=5799 cargo test -- --ignored forward`, with
    /// a server on that port there.
    #[tokio::test]
    #[ignore]
    async fn holds_a_port_on_a_real_host() {
        let host = std::env::var("TR3X_FORWARD_HOST").unwrap();
        let port: u16 = std::env::var("TR3X_FORWARD_PORT").unwrap().parse().unwrap();
        let gave_up = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(hold(Transport::Ssh(host), port, gave_up.clone()));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(
            !task.is_finished(),
            "gave up: {}",
            gave_up.load(Ordering::Relaxed)
        );
        assert!(
            TcpStream::connect((Ipv4Addr::LOCALHOST, port))
                .await
                .is_ok()
        );
        task.abort();
        let _ = task.await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok(),
            "freed"
        );
    }

    #[test]
    fn builds_ssh_and_rex_forward_arguments() {
        let ssh = Transport::Ssh("devbox".into()).argv(5173, "127.0.0.1");
        assert_eq!(ssh[0], "ssh");
        assert!(
            ssh.windows(2)
                .any(|w| w == ["-L", "127.0.0.1:5173:127.0.0.1:5173"])
        );
        assert_eq!(&ssh[ssh.len() - 2..], ["--", "devbox"]);

        let rex = Transport::Rex {
            bin: PathBuf::from("/opt/rex"),
            host: "studio".into(),
        }
        .argv(3000, "[::1]");
        assert_eq!(
            rex,
            [
                "/opt/rex",
                "--autostart=false",
                "--server=studio",
                "forward",
                "new",
                "-L",
                "127.0.0.1:3000:[::1]:3000",
            ]
        );
    }

    #[test]
    fn selects_transport_from_machine_pairing_method() {
        use t3client::store::{Machine, Store};
        let make = |via, ssh: Option<&str>, rex: Option<&str>| {
            let m = Machine {
                id: "m1".into(),
                label: "m1".into(),
                alias: None,
                origins: vec![],
                ssh: ssh.map(str::to_string),
                rex: rex.map(str::to_string),
                via,
                version: String::new(),
            };
            Env::new(Store::new(std::env::temp_dir()), m)
        };
        assert_eq!(
            Forwards::of(&make(Via::Ssh, Some("box"), None)).via,
            Some(Transport::Ssh("box".into()))
        );
        assert!(matches!(
            Forwards::of(&make(Via::Rex, None, Some("studio"))).via,
            Some(Transport::Rex { ref host, .. }) if host == "studio"
        ));
        assert_eq!(Forwards::of(&make(Via::Rex, None, Some(""))).via, None);
        assert_eq!(Forwards::of(&make(Via::Local, None, None)).via, None);
        assert_eq!(Forwards::of(&make(Via::Link, None, None)).via, None);
    }

    #[tokio::test]
    async fn rex_forward_holds_while_http_answers_and_stops_cleanly_on_abort() {
        use std::os::unix::fs::PermissionsExt;
        // Reserve an ephemeral port, then drop the listener so our fake `rex forward new` can bind it.
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("rex");
        let marker = dir.path().join("sigterm");
        // Fake `rex forward new` that answers one HTTP HEAD and records SIGTERM on shutdown.
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
d=$(dirname "$0")
echo "$*" > "$d/args"
exec python3 -u -c '
import signal, socket, sys, pathlib
marker = pathlib.Path("{marker}")
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", {port}))
srv.listen(4)
srv.settimeout(0.2)
def on_term(signum, frame):
    marker.write_text("stopped")
    srv.close()
    sys.exit(0)
signal.signal(signal.SIGTERM, on_term)
while True:
    try:
        conn, _ = srv.accept()
        conn.recv(256)
        conn.sendall(b"HTTP/1.0 200 OK\r\n\r\n")
        conn.close()
    except TimeoutError:
        pass
'
"#,
                marker = marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gave_up = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(hold(
            Transport::Rex {
                bin,
                host: "studio".into(),
            },
            port,
            gave_up.clone(),
        ));
        // Wait until the fake forward has bound and passed the HTTP probe.
        let args_file = dir.path().join("args");
        for _ in 0..120 {
            if args_file.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(args_file.is_file());
        let recorded = std::fs::read_to_string(&args_file).unwrap();
        assert!(recorded.contains("--server=studio forward new -L"));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!task.is_finished());
        assert!(!gave_up.load(Ordering::Relaxed));

        // Aborting the task closes the watcher pipe -> SIGTERM to fake `rex forward new`.
        task.abort();
        let _ = task.await;
        for _ in 0..120 {
            if marker.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(marker.is_file(), "expected SIGTERM cleanup on abort");
    }

    #[tokio::test]
    async fn watcher_escalates_to_sigkill_for_term_resistant_forward() {
        use std::os::unix::fs::PermissionsExt;
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("rex");
        let ready = dir.path().join("ready");
        // Fake `rex forward new` that ignores SIGTERM and holds the listening socket.
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
exec python3 -u -c '
import signal, socket, pathlib
signal.signal(signal.SIGTERM, signal.SIG_IGN)
srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", {port}))
srv.listen(4)
srv.settimeout(0.2)
pathlib.Path("{ready}").write_text("up")
while True:
    try:
        conn, _ = srv.accept()
        conn.recv(256)
        conn.sendall(b"HTTP/1.0 200 OK\r\n\r\n")
        conn.close()
    except TimeoutError:
        pass
'
"#,
                ready = ready.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let gave_up = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(hold(
            Transport::Rex {
                bin,
                host: "studio".into(),
            },
            port,
            gave_up.clone(),
        ));
        for _ in 0..120 {
            if ready.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready.is_file());
        tokio::time::sleep(Duration::from_millis(500)).await;

        // Abort the task; the watcher must escalate from SIGTERM to SIGKILL and free the port.
        task.abort();
        let _ = task.await;
        let mut freed = false;
        for _ in 0..100 {
            if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
                freed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(freed, "TERM-resistant forward was not killed by watcher");
    }
}
