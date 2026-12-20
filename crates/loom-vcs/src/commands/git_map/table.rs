//! What each git verb may mean, and what to run here for each meaning. An example names only a command this slice
//! runs; a meaning with no such command says when one comes, and a shell answer is shown, never offered as a step.

/// One thing a git user may mean by a verb, and the loom-vcs command for it.
pub struct Intent {
    /// What was meant, as the git user would say it.
    pub intent: &'static str,
    /// The command that does it: loom-vcs's, or the shell's for a shell answer.
    pub command: &'static str,
    pub example: Example,
    /// What it does, plainly, where that differs from what git does.
    pub effect: &'static str,
    /// Only the owner, present at the machine, can run it.
    pub needs_owner: bool,
}

pub enum Example {
    /// A `loom-vcs` line, after the program's name.
    LoomVcs(&'static [&'static str]),
    /// A shell line.
    Shell(&'static [&'static str]),
    /// No command yet: when one comes.
    Later(&'static str),
}

pub struct GitVerb {
    pub verb: &'static str,
    /// The meanings, the most common first.
    pub intents: &'static [Intent],
}

const fn runs(
    intent: &'static str,
    command: &'static str,
    line: &'static [&'static str],
    effect: &'static str,
) -> Intent {
    Intent { intent, command, example: Example::LoomVcs(line), effect, needs_owner: false }
}

const fn shell(intent: &'static str, line: &'static [&'static str], effect: &'static str) -> Intent {
    Intent { intent, command: line[0], example: Example::Shell(line), effect, needs_owner: false }
}

const fn later(intent: &'static str, command: &'static str, when: &'static str, effect: &'static str) -> Intent {
    Intent { intent, command, example: Example::Later(when), effect, needs_owner: false }
}

const fn owner(intent: Intent) -> Intent {
    Intent { needs_owner: true, ..intent }
}

const SLICE_2: &str = "slice 2";
const SLICE_3: &str = "slice 3";
const LATER: &str = "a later slice";

const STATUS: Intent = runs(
    "see what changed and where the copy stands",
    "status",
    &["status"],
    "status shows the working change, conflicts, the stack with each branch's state and PR, and how far the copy is \
     behind trunk",
);
const UNSTAGE: Intent = runs(
    "unstage files",
    "status",
    &["status"],
    "nothing is staged, as there is no index: the files keep their edits, and commit records every edit in the copy",
);
const DIFF: Intent = runs(
    "see the edits not yet committed",
    "diff",
    &["diff"],
    "diff shows every edit in the working change, @, as there is no index; git's HEAD is @- once you have committed",
);
const DIFF_BETWEEN: Intent = runs(
    "compare two revisions",
    "diff",
    &["diff", "--from", "<from>", "--to", "<to>"],
    "@ is the working change, git's HEAD is @- once you have committed, and origin/<branch> is <branch>@origin",
);
const LOG: Intent = runs(
    "see history",
    "log",
    &["log"],
    "log lists changes by change id, which stays the same when a change is rewritten; @ is the working change, and \
     git's HEAD is @- once you have committed",
);
const SHOW_LAST: Intent = runs(
    "see the last commit",
    "show",
    &["show", "@-"],
    "@ is the working change; git's HEAD, the last commit, is @- once you have committed",
);
const COMMIT: Intent = runs(
    "record your edits as a commit",
    "commit",
    &["commit", "-m", "<message>"],
    "there is no index: commit records every edit in the copy, new files included (git's -a leaves those out), and \
     starts a new empty change on top",
);
const STAGE: Intent = runs(
    "stage edits for the next commit",
    "status",
    &["status"],
    "nothing to stage: edits are saved into the working change as you go, and commit records all of them when you \
     are ready",
);
const SPLIT: Intent =
    later("commit only some paths", "split", SLICE_2, "until then, commit records every edit in the copy");
const REWORD_LAST: Intent = runs(
    "change the last commit's message",
    "describe",
    &["describe", "@-", "-m", "<message>"],
    "describe changes only the message; @- is the last commit, git's HEAD",
);
const SQUASH: Intent = later(
    "fold more edits into the last commit",
    "squash",
    SLICE_2,
    "until then, commit them as a change of their own",
);
const DISCARD_PATHS: Intent = runs(
    "discard edits to some files",
    "restore",
    &["restore", "--", "<path>"],
    "restore takes the files from the parent change, dropping their edits from the working change; undo brings them \
     back",
);
const DISCARD_ALL: Intent = runs(
    "throw away every edit",
    "restore",
    &["restore"],
    "restore with no path discards every edit in the working change; undo brings them back, which git cannot",
);
const FILES_FROM: Intent = runs(
    "take files from another revision",
    "restore",
    &["restore", "--from", "<rev>", "--", "<path>"],
    "restore puts the files as they are in <rev> into the working change; git's HEAD is @- once you have committed, \
     and origin/<branch> is <branch>@origin",
);
const BRANCH_HERE: Intent = runs(
    "start a branch for the edits you have",
    "status",
    &["status"],
    "nothing to create or switch: the edits stay in this copy's change, and publish names its branch once, when it \
     sends it",
);
const SEPARATE_WORK: Intent = runs(
    "start separate work",
    "copy new",
    &["copy", "new", "<name>", "--at", "trunk"],
    "copy new makes another folder at trunk in about a second; the edits in this copy stay here and do not move with \
     you",
);
const WORK_FROM: Intent = runs(
    "look at or work from another branch or commit",
    "copy new",
    &["copy", "new", "<name>", "--at", "<rev>"],
    "copy new makes another folder at <rev> and leaves this one as it is; git's origin/<branch> is <branch>@origin, \
     fetched by sync",
);
const LIST_BRANCHES: Intent = runs(
    "list branches",
    "status",
    &["status"],
    "status lists each change of the stack with its branch, state and PR; a branch is named once, at publish",
);
const DROP_CHANGE: Intent = runs(
    "drop a change",
    "abandon",
    &["abandon", "<change>"],
    "abandon drops the change and keeps it recoverable; the changes above it move onto its parent, and a published \
     branch keeps its name and is never deleted",
);
const SET_ASIDE: Intent = runs(
    "set the edits aside to work from a clean tree",
    "copy new",
    &["copy", "new", "<name>", "--at", "@-"],
    "copy new makes another folder at the last commit; the edits stay saved in this copy, so there is nothing to pop: \
     come back to this folder",
);
const SYNC: Intent = runs(
    "catch up with trunk",
    "sync",
    &["sync"],
    "sync fetches, lands what merged and restacks each stack onto its base, trunk unless you chose another, with no \
     merge commit, and may push the PR above a landed change to retarget it; your files change only when you then \
     run update",
);
const UPDATE: Intent = runs(
    "bring the files up to date after sync",
    "update",
    &["update"],
    "update swaps the copy's folder for one at its change's tree in one step; a shell that did not load shell-init \
     must cd back into the copy",
);
const MERGE_INTO: Intent = runs(
    "merge another branch into this work",
    "new",
    &["new", "@", "<rev>"],
    "new starts a change whose parents are the working change and <rev>, and the copy moves onto it; run update to \
     bring the merged files. git's origin/<branch> is <branch>@origin",
);
const RESOLVE: Intent = runs(
    "deal with conflicts",
    "resolve",
    &["resolve", "--list"],
    "a conflict never stops a command: it is kept in the change, and resolve lists it and takes a side; there is \
     nothing to continue or abort",
);
const MOVE: Intent = runs(
    "move work onto another change",
    "move",
    &["move", "<change>", "--onto", "<rev>"],
    "move puts <change> and the changes above it onto <rev>; once you have committed, your work is @- and below, so \
     name its bottom change",
);
const REORDER: Intent = runs(
    "reorder changes",
    "move",
    &["move", "<change>", "--after", "<rev>"],
    "move --after puts <change> and the changes above it after <rev>; with --only it moves the change alone",
);
const PICK: Intent = runs(
    "copy a change onto this work",
    "restore",
    &["restore", "--from", "<rev>", "--base", "<rev>-"],
    "restore applies <rev>'s own diff to the working change three-way and records any conflict; commit first to keep \
     the picked work a change of its own",
);
const UNCOMMIT: Intent = runs(
    "undo the last commit and keep its edits",
    "undo",
    &["undo"],
    "undo reverts this session's last operation other than a save; when that was commit, its edits are back in the \
     working change",
);
const GO_BACK: Intent = runs(
    "go back to an earlier state",
    "undo",
    &["undo", "--to", "<op>"],
    "undo --to sets this session's changes back to how they were after <op>, from op log; trunk and landings stay",
);
const UNDO: Intent = runs(
    "go back after a mistake",
    "undo",
    &["undo"],
    "undo reverts this session's last operation other than a save; later saves stay, and so does trunk",
);
const OP_LOG: Intent = runs(
    "see what happened",
    "op log",
    &["op", "log"],
    "op log lists the store's operations; undo reverts this session's own, another session's needs the owner, and \
         landings and publish records stay",
);
const UNDO_OTHER: Intent = owner(runs(
    "undo another session's operation",
    "undo",
    &["undo", "<op>", "--any-actor"],
    "only the owner, present at this machine, can undo another session's operation",
));
const REVERT: Intent = runs(
    "back out a change already on trunk",
    "revert",
    &["revert", "<change>"],
    "revert makes a new change that undoes it; trunk is never rewritten",
);
const PUBLISH: Intent = runs(
    "send this work for review",
    "publish",
    &["publish"],
    "publish pushes and opens or updates a PR; a non-empty working change is sent too, and every push is leased",
);
const PUBLISH_DRAFT: Intent = runs(
    "send work that is not ready for review",
    "publish",
    &["publish", "--draft"],
    "publish --draft pushes and opens the PR as a draft; a non-empty working change is sent too",
);
const TAG: Intent = later("tag a release", "tag", SLICE_3, "tag makes annotated tags, and only the owner moves one");
const TEAMMATE: Intent = runs(
    "take a teammate's branch",
    "copy new",
    &["copy", "new", "<name>", "--at", "<branch>@origin"],
    "copy new makes another folder at the teammate's head once sync has fetched it; their branch is never rewritten",
);
const CLONE: Intent = runs(
    "get a repository",
    "clone",
    &["clone", "<url>", "<dir>"],
    "clone makes a store and a first copy with your own git login; it refuses inside a git work tree",
);
const LIST_COPIES: Intent =
    runs("list working folders", "copy list", &["copy", "list"], "copy list lists the copies of this store");
const CLOSE_COPY: Intent = runs(
    "remove a working folder",
    "copy close",
    &["copy", "close", "<name>"],
    "copy close saves and archives the copy and frees its name; nothing is deleted",
);

/// Every git verb the map answers for: those people and agents type, not only git's own porcelain.
pub const GIT_VERBS: &[GitVerb] = &[
    GitVerb { verb: "status", intents: &[STATUS] },
    GitVerb { verb: "diff", intents: &[DIFF, DIFF_BETWEEN] },
    GitVerb { verb: "log", intents: &[LOG] },
    GitVerb { verb: "show", intents: &[SHOW_LAST] },
    GitVerb { verb: "add", intents: &[STAGE, SPLIT] },
    GitVerb {
        verb: "rm",
        intents: &[
            shell(
                "delete a file",
                &["rm", "<path>"],
                "delete it with the shell; the next save records the deletion, and commit takes it",
            ),
            later(
                "stop tracking a file but keep it",
                "forget",
                LATER,
                "forget takes a file out of the change and keeps it on disk",
            ),
        ],
    },
    GitVerb {
        verb: "mv",
        intents: &[shell(
            "move or rename a file",
            &["mv", "<from>", "<to>"],
            "move it with the shell; the next save records the move",
        )],
    },
    GitVerb { verb: "commit", intents: &[COMMIT, SPLIT, REWORD_LAST, SQUASH] },
    GitVerb { verb: "restore", intents: &[DISCARD_PATHS, FILES_FROM, UNSTAGE] },
    GitVerb { verb: "checkout", intents: &[DISCARD_PATHS, FILES_FROM, BRANCH_HERE, SEPARATE_WORK, WORK_FROM] },
    GitVerb { verb: "switch", intents: &[BRANCH_HERE, SEPARATE_WORK, WORK_FROM] },
    GitVerb { verb: "branch", intents: &[LIST_BRANCHES, BRANCH_HERE, SEPARATE_WORK, DROP_CHANGE] },
    GitVerb { verb: "stash", intents: &[SET_ASIDE, DISCARD_ALL] },
    GitVerb { verb: "merge", intents: &[SYNC, MERGE_INTO, RESOLVE] },
    GitVerb { verb: "rebase", intents: &[SYNC, MOVE, REORDER, RESOLVE] },
    GitVerb { verb: "cherry-pick", intents: &[PICK] },
    GitVerb { verb: "reset", intents: &[UNSTAGE, DISCARD_ALL, UNCOMMIT, GO_BACK] },
    GitVerb { verb: "revert", intents: &[REVERT, DROP_CHANGE] },
    GitVerb { verb: "push", intents: &[PUBLISH, PUBLISH_DRAFT, TAG] },
    GitVerb { verb: "pull", intents: &[SYNC, UPDATE, TEAMMATE] },
    GitVerb { verb: "fetch", intents: &[SYNC] },
    GitVerb { verb: "clone", intents: &[CLONE] },
    GitVerb {
        verb: "init",
        intents: &[later("start a new repository", "init", LATER, "until then, clone a repository a host holds")],
    },
    GitVerb { verb: "tag", intents: &[TAG] },
    GitVerb { verb: "worktree", intents: &[SEPARATE_WORK, LIST_COPIES, CLOSE_COPY] },
    GitVerb {
        verb: "clean",
        intents: &[
            runs(
                "remove new files",
                "restore",
                &["restore", "--", "<path>"],
                "new files are saved into the working change; restore takes them out, and undo brings them back",
            ),
            shell(
                "remove ignored build output",
                &["rm", "-r", "<path>"],
                "ignored files are never in a change; remove them with the shell",
            ),
        ],
    },
    GitVerb {
        verb: "blame",
        intents: &[later(
            "see who changed each line",
            "annotate",
            SLICE_2,
            "annotate names the session and agent behind each line",
        )],
    },
    GitVerb { verb: "reflog", intents: &[OP_LOG, UNDO, UNDO_OTHER] },
    GitVerb {
        verb: "rev-parse",
        intents: &[
            runs(
                "name the current change",
                "status",
                &["status"],
                "status gives the working change's id; git's HEAD is @- once you have committed",
            ),
            runs(
                "name the current branch",
                "status",
                &["status"],
                "status lists each change's branch; a change has none until publish names it",
            ),
        ],
    },
    GitVerb {
        verb: "ls-files",
        intents: &[shell(
            "list the files",
            &["rg", "--files", "--hidden", "--no-require-git", "--ignore-file", ".loomignore"],
            "lists every file the ignore rules keep, hidden ones included, with or without a .git; each one is in the \
             change, as there is no index",
        )],
    },
    GitVerb {
        verb: "remote",
        intents: &[later(
            "see or add remotes",
            "remote",
            LATER,
            "until then, the store uses the one remote it was cloned from",
        )],
    },
    GitVerb {
        verb: "config",
        intents: &[later(
            "change a setting",
            "config",
            LATER,
            "config sets remotes, trunk's remote and the protected branches",
        )],
    },
    GitVerb {
        verb: "gc",
        intents: &[owner(runs(
            "free disk space the store no longer needs",
            "gc",
            &["gc"],
            "gc frees what nothing in the store names any more; only the owner, present at this machine, runs it, and \
             it never runs by itself",
        ))],
    },
];

/// What `help git` with no verb lists: what git users most often mean.
pub const GENERAL: &[Intent] = &[PUBLISH, COMMIT, SYNC, SEPARATE_WORK, DISCARD_PATHS, UNDO, STATUS];

/// How loom-vcs differs from git, in the few words `help git` opens with.
pub const ABOUT: &str = "loom-vcs saves every edit into the working change, @, at each command and hook. There is no \
                         index, no branch to switch and no stash: each piece of work has its own copy, and a branch \
                         is named once, when publish sends it. git's HEAD is @- once you have committed.";
