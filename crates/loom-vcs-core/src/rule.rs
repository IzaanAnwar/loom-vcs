//! How a command fails, and what to run next. The rules are a closed list: each has one exit code and one name, so a
//! script or an agent branches on the name and never parses a message.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::host::LoginSetup;

/// Lists a closed set of names once: the enum, `ALL` and `name` come from the same lines, so none can miss one.
/// Exported for the command line's own closed lists.
#[macro_export]
macro_rules! closed_list {
    ($(#[$meta:meta])* pub enum $list:ident { $($(#[$vmeta:meta])* $variant:ident = $name:literal,)+ }) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub enum $list {
            $($(#[$vmeta])* $variant,)+
        }

        impl $list {
            pub const ALL: &[$list] = &[$($list::$variant,)+];

            pub fn name(self) -> &'static str {
                match self {
                    $($list::$variant => $name,)+
                }
            }
        }

        impl From<$list> for &'static str {
            fn from(value: $list) -> Self {
                value.name()
            }
        }
    };
}

pub use crate::closed_list;

closed_list! {
    /// Why a command stopped. Adding one is a contract change: CONTRACT.md lists every rule under its exit code.
    pub enum Rule {
        /// A fault in loom-vcs itself; a report is written.
        Bug = "bug",
        Usage = "usage",
        UrlCredentials = "url-credentials",
        NotConflicted = "not-conflicted",
        /// A git command loom-vcs does not have; `next` names `help git <verb>`, and the error lists what it may mean.
        DroppedCommand = "dropped-command",
        /// A command this build registers and does not run yet.
        NotBuilt = "not-built",
        Conflict = "conflict",
        ParentConflict = "parent-conflict",
        /// A resolved file still holds marker lines; `resolve --confirm` accepts them as content.
        MarkersLeft = "markers-left",
        CopyBehind = "copy-behind",
        CopyShared = "copy-shared",
        CwdRetired = "cwd-retired",
        Followed = "followed",
        Superseded = "superseded",
        Immutable = "immutable",
        SharedBranch = "shared-branch",
        BuiltOnOurs = "built-on-ours",
        BranchOrphaned = "branch-orphaned",
        PrClosed = "pr-closed",
        Protected = "protected",
        Secret = "secret",
        NewPath = "new-path",
        NoDescription = "no-description",
        NameTaken = "name-taken",
        InsideGit = "inside-git",
        GitBusy = "git-busy",
        ChecksRed = "checks-red",
        SetupFailed = "setup-failed",
        NotOwner = "not-owner",
        Obstruction = "obstruction",
        /// The store's filesystem cannot hold its lock, so writes are refused.
        StoreFs = "store-fs",
        Busy = "busy",
        /// Several operation heads; produced only once stores sync between devices.
        Stale = "stale",
        Network = "network",
        ApiLogin = "api-login",
        Lease = "lease",
        ProtectedRemote = "protected-remote",
        Disk = "disk",
        ExportUnstable = "export-unstable",
    }
}

impl Rule {
    /// The process exit code. Codes group rules by what the caller does next, so a script needs only the code.
    pub fn exit_code(self) -> u8 {
        match self {
            Rule::Bug => 1,
            Rule::Usage | Rule::UrlCredentials | Rule::NotConflicted | Rule::DroppedCommand | Rule::NotBuilt => 2,
            Rule::Conflict | Rule::ParentConflict | Rule::MarkersLeft => 3,
            Rule::CopyBehind
            | Rule::CopyShared
            | Rule::CwdRetired
            | Rule::Followed
            | Rule::Superseded
            | Rule::Immutable
            | Rule::SharedBranch
            | Rule::BuiltOnOurs
            | Rule::BranchOrphaned
            | Rule::PrClosed
            | Rule::Protected
            | Rule::Secret
            | Rule::NewPath
            | Rule::NoDescription
            | Rule::NameTaken
            | Rule::InsideGit
            | Rule::GitBusy
            | Rule::ChecksRed
            | Rule::SetupFailed
            | Rule::NotOwner
            | Rule::Obstruction
            | Rule::StoreFs => 4,
            Rule::Busy | Rule::Stale => 5,
            Rule::Network | Rule::ApiLogin | Rule::Lease | Rule::ProtectedRemote => 6,
            Rule::Disk => 7,
            Rule::ExportUnstable => 8,
        }
    }

    /// Whether the same command may succeed if run again unchanged.
    pub fn retry(self) -> bool {
        matches!(self, Rule::Busy | Rule::Stale | Rule::Network)
    }

    /// Whether only the owner, present at this machine, can take the step that clears it.
    pub fn needs_owner(self) -> bool {
        matches!(self, Rule::NotOwner | Rule::SharedBranch)
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

closed_list! {
    /// Something worth knowing about a command that succeeded. A closed list, like [`Rule`].
    pub enum WarningKind {
        /// An undone `commit` or `new` kept its change, because other work follows it.
        KeptHasSaves = "kept-has-saves",
        /// Part of what was undone had landed, so it stays.
        Landed = "landed",
        /// A change the operation would have touched was abandoned since.
        SkippedAbandoned = "skipped-abandoned",
        /// A teammate built on one of our changes; their head is kept aside.
        BuiltOnOurs = "built-on-ours",
        /// The store was busy past the hook's budget; the save runs at the next chance.
        SaveDeferred = "save-deferred",
        /// A hook could not run; it exited 0 so the tool call goes on, and the message says why.
        HookFailed = "hook-failed",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    pub kind: WarningKind,
    pub message: String,
    pub next: Vec<Next>,
}

/// A step to run next, as an argument vector, so a caller runs it without quoting or parsing a sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// `loom-vcs` with these arguments.
    LoomVcs(Vec<String>),
    /// Change the shell's directory: commands from a retired folder must run from the copy.
    Cd(PathBuf),
    /// Give git the login a host's own tool holds; only hosts with such a tool have one.
    HostLogin(LoginSetup),
}

impl Next {
    pub fn loom_vcs<S: AsRef<str>>(args: &[S]) -> Self {
        Next::LoomVcs(args.iter().map(|a| a.as_ref().to_owned()).collect())
    }

    pub fn argv(&self) -> Vec<String> {
        match self {
            Next::LoomVcs(args) => std::iter::once("loom-vcs".to_owned()).chain(args.iter().cloned()).collect(),
            Next::Cd(dir) => vec!["cd".to_owned(), dir.display().to_string()],
            Next::HostLogin(setup) => setup.argv(),
        }
    }
}

/// One way forward among several: the reader picks one and runs its steps in order. `next` is never a choice; its
/// steps all run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alternative {
    pub label: String,
    pub steps: Vec<Next>,
}

impl Alternative {
    pub fn new(label: impl Into<String>, steps: Vec<Next>) -> Self {
        Self { label: label.into(), steps }
    }
}

/// A command that stopped: its rule, a message for a person, and what to run instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub rule: Rule,
    pub message: String,
    /// Steps to run, in order.
    pub next: Vec<Next>,
    /// Ways forward to choose between, when no one set of steps is right.
    pub options: Vec<Alternative>,
    /// When a retry may succeed: set for `busy`, from the lock holder's expected hold.
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn new(rule: Rule, message: impl Into<String>) -> Self {
        Self { rule, message: message.into(), next: Vec::new(), options: Vec::new(), retry_after: None }
    }

    pub fn with_next(mut self, next: Next) -> Self {
        self.next.push(next);
        self
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.rule, self.message)
    }
}

impl std::error::Error for Failure {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_has_its_own_name() {
        let mut names: Vec<_> = Rule::ALL.iter().map(|r| r.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Rule::ALL.len());
    }

    #[test]
    fn exit_codes_run_from_one_to_eight_and_zero_is_never_a_failure() {
        let mut codes: Vec<_> = Rule::ALL.iter().map(|r| r.exit_code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes, (1..=8).collect::<Vec<u8>>());
    }

    #[test]
    fn a_next_command_is_an_argument_vector() {
        assert_eq!(Next::loom_vcs(&["copy", "new"]).argv(), ["loom-vcs", "copy", "new"]);
        assert_eq!(Next::Cd(PathBuf::from("/c")).argv(), ["cd", "/c"]);
        assert_eq!(Next::HostLogin(LoginSetup::GitHub).argv(), ["gh", "auth", "setup-git"]);
    }
}
