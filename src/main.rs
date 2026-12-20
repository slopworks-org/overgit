mod base;
mod bootstrap;
mod commit;
mod doctor;
mod format;
mod git;
mod inspect;
mod inspection;
mod model;
mod mutation;
mod ops;
mod pull;
mod recovery;
mod repo;
mod sync;
mod update;
mod worktree;

use anyhow::Result;
use clap::{Parser, Subcommand};
use repo::Repo;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

static QUIET: AtomicBool = AtomicBool::new(false);
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => { if !$crate::QUIET.load(std::sync::atomic::Ordering::Relaxed) { println!($($arg)*); } };
}

pub(crate) const VERSION: &str = match option_env!("OVERGIT_BUILD_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => env!("CARGO_PKG_VERSION"),
};

#[derive(Parser)]
#[command(
    version = VERSION,
    about = "An independent Git overlay in a shared working tree",
    long_about = "An independent Git overlay in a shared working tree\n\nSetup & track:\n  overgit init | clone    Create or install an overlay in a Git worktree\n  overgit add | rm        Own, override, or hide files, dirs, and patterns\n  overgit restore         Return paths or patterns to the base repository\n  overgit commit -m <msg> Save overlay changes\n\nUpdate base repo:\n  overgit base pull       Detach, pull the base repo, and reattach automatically\n  overgit sync            Three-way merge upstream base changes into owned files\n\nRe-mount vs merge:\n  attach only restores saved overlay files onto disk;\n  sync merges new upstream base changes into your owned files.\n\nUse overgit <command> --help for workflows and safety details.\nExit codes: 0 success, 1 failure, 2 usage, 3 pending sync/pull, 4 attention\nneeded.\nGit passthrough commands retain Git exit codes."
)]
struct Cli {
    #[arg(short = 'C', default_value = ".", help = "Run from this directory")]
    working_directory: PathBuf,
    #[arg(short, long, help = "Suppress progress and report output")]
    quiet: bool,
    #[arg(long,  value_parser = ["auto", "always", "never"], default_value = "auto", help = "Colorize diagnostic output (auto, always, never)")]
    color: String,
    #[command(subcommand)]
    command: Command,
}
// Define the parser and its handler together. Each command declares the
// repository access it needs before any of its handler code can run.
macro_rules! commands {
    ($name:ident($input:ty); $( $(#[$doc:meta])* $variant:ident $(($help:literal))? {
        $($(#[$attr:meta])* $field:ident: $ty:ty [$($arg:meta),*] $($description:literal)?,)*
    } $scope:ident($context:ident) => $body:expr; )*) => {
        #[derive(Subcommand)]
        enum $name {
            $( $(#[$doc])* $(#[command(about = $help.split("\n\n").next(), long_about = $help)])?
                $variant { $($(#[$attr])* $(#[arg($arg)])* $(#[arg(help = $description)])? $field: $ty),* }, )*
        }
        impl $name {
            fn run(self, input: &$input) -> Result<i32> {
                match self {
                    $( Self::$variant { $($field),* } =>
                        commands!(@run $scope, input, $context, $body), )*
                }
            }
        }
    };
    (@run direct, $cwd:ident, $context:ident, $body:expr) => {{
        let $context = $cwd;
        $body
    }};
    (@run worktree_write, $input:ident, $context:ident, $body:expr) => {{
        let $context = $input;
        let _lock = Access::Write.prepare($context)?;
        $body
    }};
    (@run $scope:ident, $cwd:ident, $context:ident, $body:expr) => {{
        let $context = &Repo::discover($cwd)?;
        let _lock = Access::$scope.prepare($context)?;
        $body
    }};
}

commands! {
    Command(std::path::Path);

    Init("Create an empty overlay in the current base repository\n\nRun inside an existing base Git worktree. One overlay per worktree; bare\nrepositories, sparse checkout and submodule overlays are unsupported. The\noverlay lives in .overgit with Git metadata at .overgit/gitdir (not\n.overgit/.git) so external multi-repo tools do not treat .overgit/ as a\nnested Git repository, and is excluded from base Git.\n\nExample:\n  overgit init --remote <overlay-url>\n  overgit add config.toml personal.sh\n  overgit commit -m \"personal setup\"\n  overgit push -u origin main\n\nOverrides and single-file whiteouts include original base contents in overlay\nhistory. Share the overlay only with people allowed to read those contents.\nKeep important overlay commits pushed; raw git clean -xfd/-Xfd (or -xffd) and\nraw git stash -a/--all can delete .overgit and local recovery data. Use\novergit base clean or overgit base stash -u instead.") {
        remote: Option<String> [long] "Set the overlay origin URL",
        branch: String [long, default_value = "main"] "Initial overlay branch",
    } direct(cwd) => bootstrap::init(cwd, remote.as_deref(), &branch);
    Clone("Clone an overlay, optionally cloning its base first\n\nWith --base, clone the base into DIRECTORY before installing the overlay.\nWithout --base, run inside an existing base worktree. Repeating the same\noverlay remote and branch is safe.\n\nOverlay Git metadata is installed at .overgit/gitdir (not .overgit/.git) so\nexternal multi-repo tools do not treat .overgit/ as a nested repository. In\nexternal worktree setup scripts, check [ ! -f .overgit/manifest.json ] rather\nthan [ ! -e .overgit ] before cloning into a new worktree.\n\nExamples:\n  overgit clone <overlay-url> --base <base-url> project\n  overgit clone <overlay-url>\n\nThe overlay contains original base snapshots as well as your changes. Only\nshare it with recipients permitted to read that base data.") {
        url: String [] "Overlay repository URL",
        directory: Option<PathBuf> [] "Destination for a newly cloned base",
        base: Option<String> [long] "Clone this base repository first",
        branch: Option<String> [long] "Select the overlay branch",
    } direct(cwd) => bootstrap::clone_overlay(cwd, &url, directory.as_deref(), base.as_deref(), branch.as_deref());
    Add("Own files or recursive directories and immediately stage their content\n\nPaths are relative to the invocation directory. Directories are recursive;\nregular files, executable files and symlink leaves are supported. Existing\nownership is skipped unless --force is given, except adding over a single-file\nwhiteout replaces it automatically without --force or --replace.\n\nBy default, base-tracked files become overrides (three-way merged on sync),\nand untracked files become additions. Adding a file over a single-file whiteout\n(rm FILE), inside an opaque directory (rm DIR), or matching a delete pattern\n(rm --pattern) automatically records it as replace (ours-only, ignoring upstream\nchanges on sync and storing no base snapshot in overlay history); other base\nfiles under DIR stay hidden. Pass --replace to mark any base-tracked file as\nreplace directly (or --replace --force to switch an existing override). Pass\n--override to force three-way merge ownership (inside an opaque directory or\npattern, over a whiteout, or --override --force to switch an existing replace\nback to override against the current base).\n\nStaged base changes at target paths must be resolved first. Symlink parents,\nnested repositories, non-UTF-8 ownership and case/Unicode-equivalent aliases\nare rejected. Added paths cannot contain newline or end in CR. Reserved aliases\nare ignored by base Git, including in sibling worktrees.") {
        force: bool [short, long] "Restage already owned paths from current working files",
        replace: bool [long, conflicts_with = "override_mode"] "Own base-tracked files as full replacements that ignore upstream changes on sync",
        override_mode: bool [long = "override"] "Own base-tracked files as overrides that three-way merge upstream changes on sync",
        paths: Vec<PathBuf> [required = true],
    } Write(repo) => {
        let mode = if replace {
            ops::AddMode::Replace
        } else if override_mode {
            ops::AddMode::Override
        } else {
            ops::AddMode::Auto
        };
        ops::add(repo, &paths, force, mode)
    };
    Rm("Hide base files, make directories opaque, add pattern masks, or remove overlay additions\n\nA base file becomes a whiteout. Removing a directory makes it opaque. --pattern\nrecords a gitignore-style glob rule (patterns without '/' match filenames at any\ndepth, e.g. SPEC.md; patterns with '/' match repository-relative paths, with\n'**', '*', '?' and '[...]' supported). Attach and sync hide matching\nbase files, including new files from upstream. Untracked files are preserved.\n\nTo replace a project directory with your own files:\n  overgit rm .agents\n  # Create your replacement files in .agents/\n  overgit add .agents\n  overgit commit -m \"replace project agents\"\n\nTo hide every SPEC.md tracked by the base anywhere in the repository:\n  overgit rm --pattern SPEC.md\n  overgit commit -m \"hide spec files\"\n\nRemoving a replacement hides the base file again. Use overgit restore .agents\nor overgit restore --pattern SPEC.md to remove a rule and restore base files.") {
        force: bool [short, long] "Back up uncommitted content before removing it",
        patterns: Vec<String> [short = 'p', long = "pattern", value_name = "PATTERN"]
            "Hide tracked base files matching a gitignore-style glob pattern",
        paths: Vec<PathBuf> [required_unless_present = "patterns"],
    } Write(repo) => ops::remove(repo, &paths, &patterns, force, ops::Removal::Whiteout);
    Restore("Give paths or pattern masks back to the base\n\nRelinquishes ownership and restores base content. Overlay additions are removed\nunless --keep-file is given. To release an opaque directory and its replacements, run\n  overgit restore .agents\nTo remove a pattern mask and restore base files hidden only by it, run\n  overgit restore --pattern SPEC.md\nExplicitly owned entries matching the pattern stay owned. Restoring one\nreplacement under an active mask leaves the mask in effect.\nFor a backup, use overgit recovery restore.") {
        force: bool [short, long] "Back up uncommitted content before replacing it",
        all: bool [long, conflicts_with_all = ["paths", "patterns"]] "Relinquish all overlay ownership",
        keep_file: bool [long] "Keep overlay additions in the working tree unless a mask hides the base file",
        patterns: Vec<String> [short = 'p', long = "pattern", value_name = "PATTERN"]
            "Remove a pattern rule and restore matching base files",
        paths: Vec<PathBuf> [required_unless_present_any = ["all", "patterns"]],
    } Write(repo) => ops::remove(repo, &paths, &patterns, force, ops::Removal::Restore { all, keep_file });
    /// List paths and rules owned by the overlay
    List {
        kind: Option<String> [long, value_parser = ["add", "override", "replace", "delete", "opaque", "pattern"]]
            "Filter by ownership kind",
        porcelain: bool [long] "Emit tab-separated, NUL-terminated records with the path last",
    } Read(repo) => inspect::list(repo, kind.as_deref(), porcelain);
    /// Report ownership; exit 1 if any path is outside the overlay
    #[command(visible_alias = "inspect")]
    Which {
        porcelain: bool [long] "Emit tab-separated, NUL-terminated records with the path last",
        paths: Vec<PathBuf> [required = true],
    } Read(repo) => inspect::which(repo, &paths, porcelain);
    /// Show both repositories and local overlay health; porcelain is JSON
    Status {
        short: bool [short, long, conflicts_with = "porcelain"] "Omit branch and summary lines",
        all: bool [long, conflicts_with = "porcelain"] "Include unchanged owned paths",
        porcelain: bool [long] "Emit versioned JSON for both repositories and diagnostics",
    } Read(repo) => inspect::status(repo, short, all, porcelain);
    Commit("Record current owned content; missing files retain their saved content\n\nBy default, stages current existing owned files before committing. Missing\nowned files retain their saved content; use rm for intentional deletion.\nWithout -m, Git opens its configured editor. Use --no-all to commit only the\nexisting overlay index. Finish pending sync before committing.") {
        message: Option<String> [short, long] "Commit message; omit to open the Git editor",
        amend: bool [long] "Replace the last overlay commit",
        no_all: bool [long] "Commit the existing index without staging working files",
    } Write(repo) => commit::run(repo, message.as_deref(), amend, no_all);
    Diff("Show an overlay diff using Git options\n\nArguments are forwarded to git diff against the overlay. Use -- before Git\narguments to forward help, for example overgit diff -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Read(repo) => repo.forward("diff", &args);
    Log("Show overlay history using Git options\n\nArguments are forwarded to git log against the overlay. Use -- before Git\narguments to forward help, for example overgit log -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Read(repo) => repo.forward("log", &args);
    Push("Push the overlay using Git options\n\nArguments are forwarded to git push. Use -- before Git arguments to forward\nhelp, for example overgit push -- --help. Git exit status is preserved.\n\nThe overlay includes complete original base snapshots for overrides and\nwhiteouts. Push only to recipients permitted to read those files, even if your\ncurrent overlay hides or redacts them.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.forward("push", &args);
    Fetch("Fetch the overlay using Git options\n\nArguments are forwarded to git fetch against the overlay. Use -- before Git\narguments to forward help, for example overgit fetch -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.forward("fetch", &args);
    Pull("Pull into a private worktree, then safely apply the result\n\nCommit overlay changes first. Git pull arguments run in an isolated checkout\nwith user hooks disabled; the base is never pulled. Use -- --help to forward\nGit help.\n\nSession commands:\n  overgit pull --status       Show the pending pull\n  overgit pull --git <args>   Run Git in the isolated overlay\n  overgit pull --continue     Install the resolved result\n  overgit pull --abort        Archive isolated edits and end the session\n\nPending merge/rebase/squash work exits 3 and stays in .overgit/local/pull/tree.\nEdit files there, stage with pull --git add <path>, then continue. The original\nproject is unchanged while pending. If the original project changes, preserve\nthat work, abort and retry. Aborted edits remain available through recovery\nlist.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Write(repo) => pull::run(repo, &args);
    /// Run Git against the base, detaching and reattaching for worktree updates
    #[command(
        long_about = "Run Git against the base repository\n\nOvergit detaches for pull, merge, rebase, checkout, switch, reset, cherry-pick,\nrevert, stash, restore, bisect, am, apply, clean, mv and rm. Dry runs of clean,\nmv and rm pass through, as do read-only patch reports, help, stash list and\nstash show. Git aliases use their target's rule. Detach manually before shell\naliases or external commands that rewrite owned paths.\n\n  overgit base pull\n  overgit base rebase --continue\n  overgit base -- --help\n\nDuring a conflict the overlay stays detached. Finish or abort with overgit base\nto reattach, or run overgit attach once Git is idle. If Git leaves base edits on\nowned paths, review and commit or discard them with overgit base to reattach.\nA manual detach stays in effect. After reattaching, if upstream changed owned\npaths, Overgit prints a hint to run overgit sync to merge them.\novergit base clean protects .overgit when given a single -f (on older Git set\n-c clean.requireForce=true before clean) and refuses -ff; overgit base stash\nrefuses -a/--all (use -u/--include-untracked). Raw git clean -xfd/-Xfd and\nraw git stash -a/--all can delete .overgit and local backups."
    )]
    Base {
        git_args: Vec<std::ffi::OsString> [trailing_var_arg = true, allow_hyphen_values = true]
            "Git options, subcommand and arguments",
    } direct(cwd) => base::run(cwd, &git_args);
    Git("Run arbitrary Git against the overlay, bypassing overgit safeguards\n\nRuns Git directly against the overlay and can modify its manifest, index and\nworking files outside overgit safeguards. Keep a recoverable commit first.\nArguments after the Git subcommand, including --help, belong to Git. For\nexample overgit git status --help. Exit status is preserved.") {
        args: Vec<String> [required = true, trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.passthrough(args);
    Attach("Restore saved overlay files and local Git state onto disk\n\nRestores saved overlay files and local Git state onto disk (and hides base\nfiles under opaque directories or delete patterns) without merging upstream\nbase changes. Use overgit sync to merge upstream changes into your owned files.\nModified owned files are backed up before replacement. Use doctor --fix to\nrepair drift while preserving ordinary edits.\n\nEveryday base update:\n  overgit base pull\n  overgit sync\n\nManual base update workflow:\n  overgit detach\n  git pull\n  overgit attach\n  overgit sync\n\nRaw git clean -xfd/-Xfd (or -xffd) and raw git stash -a/--all can delete\n.overgit and local backups. Use overgit base clean or overgit base stash -u\ninstead, and keep important overlay commits pushed. When additions are removed\n(for example by git clean -fd), attach restores saved content.") {
        dry_run: bool [short = 'n', long] "Preview without writing; exit 4 if changes are needed",
        force: bool [short, long] "Move obstructing directories into recovery backups when attached without masks",
    } Write(repo) => {
        repo.assert_no_sync()?;
        let changed = ops::reconcile(repo, dry_run, force)?;
        Ok(if changed && dry_run { 4 } else { 0 })
    };
    Detach("Save current overlay content and restore pristine base files\n\nSaves current overlay edits, then restores base index content so base Git can\nupdate normally. Known pristine base drift does not replace saved overlay\ncontent; use add --force to make that replacement intentional. Unrelated base\nedits are preserved.\n\novergit base <cmd> handles detach and reattach automatically. For manual\nupdates, run detach -> base Git operation -> attach (restore overlay) -> sync\n(merge upstream changes). Hooks do not detach for you. Finish or abort base\nmerge/rebase/cherry-pick/revert/bisect operations before mutating the overlay.") {
        force: bool [short, long] "Rescue unexpected whiteout content and directory obstructions",
    } Write(repo) => ops::detach(repo, force, false);
    Sync("Three-way merge current base revisions into the overlay\n\nAfter updating the base (overgit base pull, or manual detach -> update ->\nattach), sync three-way merges new upstream base HEAD changes into owned files\n(unlike attach, which only restores saved overlay files). Replace entries\nignore upstream edits and transition cleanly to add if upstream deletes the base\nfile. Sync hides new base files under opaque directories or delete patterns and\nmerges changes to explicit override replacements. Text conflicts get markers;\nbinary, symlink, deletion and addition collisions require explicit decisions.\n\n  overgit sync --dry-run\n  overgit sync\n  overgit resolve <path>          After editing conflict markers\n  overgit resolve --keep <path>   Keep your version\n  overgit resolve --replace <path> Keep your version and ignore future upstream edits\n  overgit sync --continue\n\nUse resolve --help for other decisions. --abort restores pre-sync state and\nrescues edits made during resolution. Exit 3 means pending decisions; exit 4\ncan mean missing local inputs, requiring attach first. Finish or abort sync\nbefore commit, detach, attach or pull.") {
        dry_run: bool [short = 'n', long, conflicts_with_all = ["cont", "abort"]]
            "Preview merge decisions without writing",
        cont: bool [long = "continue", conflicts_with = "abort"] "Finish a sync after all paths have been resolved",
        abort: bool [long] "Restore pre-sync state, rescuing newer edits first",
        only: Vec<PathBuf> [long, conflicts_with_all = ["cont", "abort"]]
            "Sync one file or opaque directory; repeat for multiple paths",
        inspect: Option<PathBuf> [long, conflicts_with_all = ["dry_run", "cont", "abort", "only"]]
            "Print JSON snapshots for a pending path decision",
        style: String [long, default_value = "merge", value_parser = ["merge", "diff3", "zdiff3"]]
            "Conflict marker style",
    } Write(repo) => {
        repo.assert_attached()?;
        if let Some(path) = inspect {
            sync::inspect(repo, &repo.path(&path)?)
        } else if abort {
            sync::abort(repo)
        } else if cont {
            sync::continue_sync(repo)
        } else {
            sync::run(repo, &repo.paths(&only)?, &style, dry_run)
        }
    };
    Resolve("Resolve sync conflicts or explicitly choose an ownership decision\n\nWithout a decision flag, accept your edited text after removing conflict\nmarkers. --adopt handles a newly base-tracked overlay addition and may itself\nproduce conflicts. --keep turns an upstream-deleted override into an addition.\n--replace keeps overlay content and switches ownership to replace (or add if\nupstream deleted the base file), ignoring future upstream edits on sync.\n--drop and --take-upstream relinquish ownership, rescuing discarded content.\n\nAfter resolving all paths, run overgit sync --continue. Exit 3 means other\ndecisions remain pending.") {
        keep: bool [long, conflicts_with_all = ["replace", "drop", "adopt", "take_upstream"]] "Keep overlay content",
        replace: bool [long, conflicts_with_all = ["drop", "adopt", "take_upstream"]] "Keep overlay content and switch ownership to replace",
        drop: bool [long, conflicts_with_all = ["adopt", "take_upstream"]] "Relinquish ownership",
        adopt: bool [long, conflicts_with = "take_upstream"] "Merge an addition collision against an empty fork",
        take_upstream: bool [long] "Relinquish ownership and take the base version",
        force: bool [short, long] "Accept edited content even if conflict markers remain",
        paths: Vec<PathBuf> [required = true],
    } Write(repo) => {
        repo.assert_attached()?;
        let choices = [(keep, "keep"), (replace, "replace"), (drop, "drop"), (adopt, "adopt"), (take_upstream, "take-upstream")];
        let decision = choices.into_iter().find_map(|(set, name)| set.then_some(name));
        sync::resolve(repo, &repo.paths(&paths)?, decision, force)
    };
    Doctor("Diagnose local state; fix repairs safe drift while retaining normal edits\n\nUse doctor --fix after an interrupted mutation. Safe repairs preserve normal\nlocal edits; attach instead restores saved bytes. Recovery refuses to overwrite\na changed HEAD or unresolved external overlay merge.\n\ndoctor --fix also prunes stale unlocked overlay worktrees when migrating legacy\n.overgit/.git overlays to .overgit/gitdir and updates already-installed managed\nbase hooks.\n\n--rebuild explicitly reconstructs lost ownership and resets unknown fork\npoints. Recovering whiteouts, opaque directories and pattern rules requires a\nsurviving manifest or a copy from overlay history. Recovery entries are\nreported without reading or validating payloads; inspect them with recovery\ninspect. Warnings exit 4; informational context does not fail the command.") {
        fix: bool [long] "Repair safe drift and recover interrupted mutations",
        rebuild: bool [long, requires = "fix"]
            "Infer lost ownership from overlay files and reset unknown fork points against the current base",
        porcelain: bool [long] "Emit a JSON array of diagnostics with severity and recovery hints",
        verbose: bool [short, long, conflicts_with = "porcelain"]
            "Expand truncated path lists and routine info summaries",
    } Discover(repo) => {
        let _lock = fix.then(|| repo.lock()).transpose()?;
        doctor::run(
            repo,
            doctor::Options {
                fix,
                rebuild,
                porcelain,
                verbose,
            },
        )
    };
    Recovery("Browse saved recovery data and restore selected working files\n\nSaved data is local to this worktree in .overgit/local/backups.\n\n  overgit recovery list\n  overgit recovery inspect <id>\n  overgit recovery restore <id> --dry-run\n  overgit recovery restore <id>\n  overgit recovery prune --older-than 30d --dry-run\n\nUse the exact ID from list. Directory rescues and aborted pulls require --path\nto select a leaf. Inspection remains available during pending operations or a\ndamaged overlay index. Whole-directory restoration and archived-session\nresumption are not provided.") {
        #[command(subcommand)]
        action: RecoveryCommand [],
    } Discover(repo) => recovery::run(repo, action);
    Hooks("Manage opt-in base hooks that reapply the overlay\n\nOpt-in hooks reapply the overlay after base checkout, merge and rewrite, before\nexisting shell hook code. Your hook runs last and can change files. An attach\nfailure does not prevent it from running. Foreign-language hooks are skipped.\nHooks never detach before a base operation; use detach, update, attach, sync\nfor base updates.\n\nManaged hooks check for .overgit/gitdir (and legacy .overgit/.git). Run\novergit doctor --fix or reinstall hooks to update older managed hook blocks.") {
        #[command(subcommand)]
        action: HookCommand [],
    } Write(repo) => bootstrap::hooks(repo, matches!(action, HookCommand::Install));
    Worktree("Manage paired linked worktrees for the base and overlay\n\nPaired worktrees share Git history but use independent branches and local\nrecovery data. Added paths are excluded by the union of mounted overlays, so\nthe same paths are also ignored in sibling base worktrees.\n\nUse overgit worktree add to create paired worktrees. In external worktree\nsetup scripts, check [ ! -f .overgit/manifest.json ] rather than\n[ ! -e .overgit ], and exclude .overgit in multi-repo workspace managers if\nolder .overgit/.git checkouts exist.") {
        #[command(subcommand)]
        action: WorktreeCommand [],
    } Discover(repo) => action.run(repo);
    Update("Update overgit to the latest build on the configured update channel\n\nDownloads the latest verified release archive from GitHub, checks its SHA-256\nchecksum and reported version, and atomically replaces the running executable.\n\nChannels:\n  main    Latest builds from the main branch (default)\n\nExamples:\n  overgit update                  Install the latest build on the saved channel\n  overgit update --check          Check for updates without installing\n  overgit update --channel main   Select the main channel and update\n  overgit update --force          Reinstall even if already up to date\n\nThe selected channel is stored in $XDG_CONFIG_HOME/overgit/update-channel\n(or $HOME/.config/overgit/update-channel). With --check, --channel inspects\nthat channel without changing the saved setting. Requires curl and tar.") {
        check: bool [long] "Check for updates without installing or changing settings",
        channel: Option<update::Channel> [long, value_enum] "Select the update channel (saved unless --check is set)",
        force: bool [short, long, conflicts_with = "check"] "Reinstall even if already up to date",
    } direct(_cwd) => update::run(check, channel, force);
}
#[derive(Subcommand)]
enum HookCommand {
    /// Install managed blocks without replacing existing shell hook code
    Install,
    /// Remove only overgit-managed blocks
    Uninstall,
}
commands! {
    RecoveryCommand(Repo);

    /// List local recovery entries without reading their payloads
    List {
        porcelain: bool [long] "Emit versioned JSON",
    } direct(repo) => recovery::list(repo, porcelain);
    Inspect("Preview one saved snapshot or an archive's immediate children\n\nPreview bytes are bounded and escaped. Directories show immediate children; use\n--path to select a saved file or symlink. Unsupported or incomplete entries are\nnot assumed restorable.") {
        id: String [] "Exact entry ID from recovery list",
        path: Option<String> [long] "Leaf relative to the rescued directory or archived project tree",
        porcelain: bool [long] "Emit versioned JSON",
    } direct(repo) => recovery::inspect(repo, &id, path.as_deref(), porcelain);
    Restore("Restore a saved leaf to the worktree, preserving indexes and ownership\n\nChanges only the working file, backing up differing uncommitted content first.\nBoth indexes, ownership and the source backup stay unchanged. Identical content\nis a no-op.\n\nUse --dry-run first. It exits 4 for a change and 0 for a no-op; restoration\nexits 0 on success. --to is relative to the invocation directory; a recorded\noriginal path is relative to the project root. Metadata snapshots require --to\nfor extraction into an ordinary project file.\n\nRestoration refuses directory obstructions, whiteout destinations, unsafe\nparent links, submodules and active sync/pull/mutation recovery. After\ninterruption, use doctor --fix. A restored unowned path is visible to base Git.\nTo save a restored owned file, use add --force followed by commit.") {
        id: String [] "Exact entry ID from recovery list",
        path: Option<String> [long] "Leaf relative to the rescued directory or archived project tree",
        to: Option<PathBuf> [long] "Extract to this project path instead of the recorded original path",
        dry_run: bool [short = 'n', long] "Validate and preview only; exit 4 if a file would change",
        porcelain: bool [long] "Emit versioned JSON",
    } direct(repo) => recovery::restore(repo, &id, path.as_deref(), to.as_deref(), dry_run, porcelain);
    #[command(group(clap::ArgGroup::new("selector").required(true).multiple(true).args(["ids", "older_than", "keep_last", "all"])))]
    Prune("Delete selected local recovery entries\n\nRequires at least one selector: --id, --older-than, --keep-last, or --all.\nCombining --older-than with --keep-last deletes only entries that are both\nolder than DURATION and outside the newest COUNT recognized entries.\n\nBulk selectors skip and report unsupported, symlink, non-UTF-8, or corrupt\nentries without deleting them. --id validates every requested ID up front and\nfails without deleting anything if any ID is missing or unsupported.\n\nUse --dry-run first. It exits 4 if at least one entry would be deleted, and 0\notherwise. Refuses to run during pending sync, pull, or mutation recovery.") {
        ids: Vec<String> [long = "id", value_name = "ID", conflicts_with_all = ["all", "older_than", "keep_last"]]
            "Delete exact recovery entry IDs (repeatable)",
        older_than: Option<String> [long, value_name = "DURATION"]
            "Delete entries older than DURATION (<count><unit> with s, m, h, d, or w)",
        keep_last: Option<usize> [long, value_name = "COUNT"]
            "Keep the newest COUNT recognized entries and delete older ones",
        all: bool [long, conflicts_with_all = ["ids", "older_than", "keep_last"]]
            "Delete all recognized recovery entries",
        dry_run: bool [short = 'n', long]
            "Preview deletions without modifying backups; exit 4 if any entry would be deleted",
        porcelain: bool [long] "Emit versioned JSON",
    } direct(repo) => recovery::prune(repo, &ids, older_than.as_deref(), keep_last, all, dry_run, porcelain);
}

commands! {
    WorktreeCommand(Repo);

    /// Create a paired base and overlay worktree
    Add {
        path: PathBuf [],
        commit: Option<String> [],
        branch: Option<String> [short = 'b', long] "Create this base branch",
        overlay_branch: Option<String> [long] "Defaults to the base branch, or directory name for detached HEAD",
    } worktree_write(repo) => bootstrap::worktree_add(repo, &path, commit.as_deref(), branch.as_deref(), overlay_branch.as_deref());
    /// List paired worktrees
    List {} direct(repo) => bootstrap::worktree_list(repo);
    /// Remove a paired worktree; move recovery backups elsewhere first
    Remove {
        path: PathBuf [],
        force: bool [short, long] "Allow removal with dirty files, pending operations or backups; data can be lost",
    } worktree_write(repo) => bootstrap::worktree_remove(repo, &path, force);
    /// Prune stale unlocked overlay worktree entries
    Prune {
        dry_run: bool [short = 'n', long] "Preview stale worktrees without pruning; exit 4 if any would be pruned",
    } direct(repo) => worktree::prune(repo, dry_run);
}
fn print_json(value: &impl serde::Serialize) -> Result<()> {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

fn run() -> Result<i32> {
    let cli = Cli::parse();
    QUIET.store(cli.quiet, Ordering::Relaxed);
    format::set_color_str(&cli.color);
    cli.command.run(&cli.working_directory.canonicalize()?)
}

fn main() {
    match commit::hook_invocation().unwrap_or_else(run) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            format::eprintln_error(&format!("{error:#}"));
            std::process::exit(1);
        }
    }
}
enum Access {
    Discover,
    Read,
    Lock,
    Write,
}

impl Access {
    fn prepare(self, repo: &Repo) -> Result<Option<std::fs::File>> {
        if matches!(self, Self::Discover) {
            return Ok(None);
        }
        repo.require_overlay()?;
        if matches!(self, Self::Read) {
            return Ok(None);
        }
        let lock = repo.lock()?;
        if matches!(self, Self::Write) {
            repo.assert_idle()?;
            mutation::assert_clear(repo)?;
        }
        Ok(Some(lock))
    }
}

#[cfg(test)]
mod help_tests {
    use super::{Cli, Command};
    use clap::Parser as _;

    #[test]
    fn git_arguments_keep_their_help_and_option_meanings() -> anyhow::Result<()> {
        assert!(Cli::try_parse_from(["overgit", "base", "-C", "dir", "pull", "--help"]).is_ok());
        let cases = ["-- --help", "status --help", "--quiet --help"];
        let pull = ["--status", "--continue", "--abort", "--git status --help"];
        for command in ["diff", "log", "push", "fetch", "pull", "git"] {
            let extra = if command == "pull" { &pull[..] } else { &[] };
            for case in cases.iter().chain(extra) {
                let args = case.split_whitespace();
                let input = ["overgit", command].into_iter().chain(args.clone());
                let parsed = Cli::try_parse_from(input)?;
                let (Command::Diff { args: forwarded }
                | Command::Log { args: forwarded }
                | Command::Push { args: forwarded }
                | Command::Fetch { args: forwarded }
                | Command::Pull { args: forwarded }
                | Command::Git { args: forwarded }) = parsed.command
                else {
                    anyhow::bail!("unexpected command");
                };
                let expected: Vec<_> = args.skip(usize::from(case.starts_with("-- "))).collect();
                assert_eq!(forwarded, expected, "{command} {case}");
            }
        }
        Ok(())
    }
}
