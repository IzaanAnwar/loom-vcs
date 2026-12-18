//! A git host on 127.0.0.1 reached over SSH: the system's `sshd`, run as the test's own user on a free port with keys
//! made for the test, serving git through `git shell` only. An ssh agent of the test's own, when one is needed.
//!
//! Nothing reads or writes the person's `~/.ssh`: clients get a configuration file naming the test's keys and
//! known_hosts, and no agent but the test's.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const SSHD: &str = "/usr/sbin/sshd";

pub struct SshServer {
    dir: PathBuf,
    port: u16,
    child: Child,
}

impl SshServer {
    /// Starts sshd with its files in `dir`; it allows the key `authorized_key` (a public key file) only.
    pub fn start(dir: &Path, authorized_key: &Path) -> Self {
        std::fs::create_dir_all(dir).expect("creating the ssh server directory");
        let host_key = dir.join("host_key");
        keygen(&host_key);
        let public = std::fs::read_to_string(authorized_key).expect("reading the authorized key");
        let forced = "restrict,command=\"git shell -c \\\"$SSH_ORIGINAL_COMMAND\\\"\"";
        std::fs::write(dir.join("authorized_keys"), format!("{forced} {public}")).expect("writing authorized_keys");
        let port = free_port();
        let config = dir.join("sshd_config");
        let text = format!(
            "ListenAddress 127.0.0.1:{port}\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\nAcceptEnv GIT_PROTOCOL\nLogLevel ERROR\n",
            host_key.display(),
            dir.join("authorized_keys").display(),
            dir.join("sshd.pid").display(),
        );
        std::fs::write(&config, text).expect("writing sshd_config");
        let log = std::fs::File::create(dir.join("sshd.log")).expect("creating the sshd log");
        let child = crate::clean_command(SSHD)
            .args(["-D", "-e", "-f"])
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("starting sshd");
        wait_until(|| TcpStream::connect(("127.0.0.1", port)).is_ok(), "sshd to listen");
        Self { dir: dir.to_path_buf(), port, child }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The `[127.0.0.1]:<port> <key>` line a known_hosts file trusts this server with.
    pub fn known_hosts_line(&self) -> String {
        let public = std::fs::read_to_string(self.dir.join("host_key.pub")).expect("reading the host key");
        let key: Vec<&str> = public.split_whitespace().take(2).collect();
        format!("[127.0.0.1]:{} {}\n", self.port, key.join(" "))
    }

    /// The ssh URL of the repository at the absolute path `repo`, logging in as the test's own user.
    pub fn url(&self, repo: &Path) -> String {
        format!("ssh://{}@127.0.0.1:{}{}", user(), self.port, repo.display())
    }
}

impl Drop for SshServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An ssh agent of the test's own, holding the keys added to it.
pub struct SshAgent {
    socket: PathBuf,
    child: Child,
}

impl SshAgent {
    pub fn start(dir: &Path) -> Self {
        std::fs::create_dir_all(dir).expect("creating the agent directory");
        let socket = dir.join("agent.sock");
        let child = crate::clean_command("ssh-agent")
            .arg("-D")
            .arg("-a")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("starting ssh-agent");
        wait_until(|| socket.exists(), "ssh-agent to listen");
        Self { socket, child }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn add(&self, key: &Path) {
        let out = crate::clean_command("ssh-add")
            .arg(key)
            .env("SSH_AUTH_SOCK", &self.socket)
            .stdin(Stdio::null())
            .output()
            .expect("running ssh-add");
        assert!(out.status.success(), "ssh-add: {}", String::from_utf8_lossy(&out.stderr));
    }
}

impl Drop for SshAgent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Makes an ed25519 key pair at `path` and `path.pub`, without a passphrase.
pub fn keygen(path: &Path) {
    let out = crate::clean_command("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "loom-vcs-test", "-f"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .expect("running ssh-keygen");
    assert!(out.status.success(), "ssh-keygen: {}", String::from_utf8_lossy(&out.stderr));
}

/// An ssh client configuration that uses only `identity` (a private key, or the public half of an agent's key) and
/// trusts only the hosts in `known_hosts`, plus `extra` lines (`Option value`) as a person's own configuration might
/// hold.
pub fn client_config(path: &Path, identity: &Path, known_hosts: &Path, extra: &[&str]) {
    let mut text = format!(
        "Host *\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
        identity.display(),
        known_hosts.display()
    );
    for line in extra {
        text.push_str(&format!("  {line}\n"));
    }
    std::fs::write(path, text).expect("writing the ssh client configuration");
}

fn user() -> String {
    let out = Command::new("id").arg("-un").output().expect("running id");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("finding a free port");
    listener.local_addr().expect("local address").port()
}

/// Waits up to about ten seconds, counted in tries so no test reads a clock.
fn wait_until(ready: impl Fn() -> bool, what: &str) {
    for _ in 0..500 {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("gave up waiting for {what}");
}
