//! `fakehub <root> [--port N] [--token T] [--git-password P]`: a fake GitHub on 127.0.0.1 for trying loom-vcs end to
//! end by hand or from a script, with no real host. Every bare repository `<root>/<owner>/<name>.git` is served as
//! `owner/name`: git clones and pushes at `<origin>/<owner>/<name>.git`, and the REST API is at `<origin>/api/v3`.
//!
//! It prints its origin on one line once it listens, then serves until it is stopped.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::ExitCode;

use loom_vcs_fakehub::FakeGitHub;

const USAGE: &str = "usage: fakehub <root> [--port N] [--token T] [--git-password P]";

struct Options {
    root: PathBuf,
    port: u16,
    token: Option<String>,
    git_password: Option<String>,
}

fn options(mut args: impl Iterator<Item = String>) -> Result<Options, String> {
    let (mut root, mut port, mut token, mut git_password) = (None, 0, None, None);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--port" => port = value("--port")?.parse().map_err(|_| "--port takes a number".to_string())?,
            "--token" => token = Some(value("--token")?),
            "--git-password" => git_password = Some(value("--git-password")?),
            flag if flag.starts_with('-') => return Err(format!("unknown option {flag}")),
            path if root.is_none() => root = Some(PathBuf::from(path)),
            _ => return Err("one root only".into()),
        }
    }
    Ok(Options { root: root.ok_or("the root is missing")?, port, token, git_password })
}

fn main() -> ExitCode {
    let options = match options(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(why) => {
            eprintln!("fakehub: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    if !options.root.is_dir() {
        eprintln!("fakehub: {} is not a directory", options.root.display());
        return ExitCode::from(2);
    }
    let listener = match TcpListener::bind(("127.0.0.1", options.port)) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("fakehub: listening on 127.0.0.1:{}: {e}", options.port);
            return ExitCode::FAILURE;
        }
    };
    let hub = FakeGitHub::listen(listener);
    hub.serve_root(&options.root);
    if let Some(token) = &options.token {
        hub.require_token(token);
    }
    if let Some(password) = &options.git_password {
        hub.require_git_password(password);
    }
    println!("{}", hub.origin());
    loop {
        std::thread::park();
    }
}
