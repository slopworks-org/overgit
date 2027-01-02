mod base;
mod bootstrap;
mod commit;
mod doctor;
mod format;
mod git;
mod inspect;
mod model;
mod mutation;
mod ops;
mod pull;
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

const ROOT_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

Everyday commands:
{subcommands}

Inspection & plumbing:
  list      List paths and rules owned by the overlay
  which     Report ownership; exit 1 if any path is outside the overlay
  diff      Show an overlay diff using Git options
  log       Show overlay history using Git options
  fetch     Fetch the overlay using Git options
  attach    Restore saved overlay files and local Git state onto disk
  detach    Save current overlay content and restore pristine base files
  doctor    Diagnose local state; fix repairs safe drift while retaining normal edits
  worktree  Manage paired linked worktrees for the base and overlay
  hooks     Manage opt-in base hooks that reapply the overlay
  git       Run arbitrary Git against the overlay, bypassing overgit safeguards
  update    Update overgit to the latest build on the configured update channel

Options:
{options}{after-help}";

#[derive(Parser)]
#[command(
    version = VERSION,
    subcommand_help_heading = "Everyday commands",
    help_template = ROOT_HELP_TEMPLATE,
    about = "An independent Git overlay in a shared working tree",
    long_about = "An independent Git overlay in a shared working tree\n\nSetup & track:\n  overgit init | clone    Create or install an overlay in a Git worktree\n  overgit add | rm        Own, override, or hide files, dirs, and patterns\n  overgit untrack         Return paths or patterns to the base repository\n  overgit commit -m <msg> Save overlay changes\n\nUpdate base repo:\n  overgit base pull       Detach, pull the base repo, reattach, and sync automatically\n  overgit sync            Three-way merge upstream base changes into owned files\n\nRe-mount vs merge:\n  attach only restores saved overlay files onto disk;\n  sync merges new upstream base changes into your owned files.\n\nUse overgit <command> --help for workflows and safety details.\nExit codes: 0 success, 1 failure, 2 usage, 3 pending sync/pull, 4 attention needed.\nGit passthrough commands retain Git exit codes."
)]
struct Cli {
    #[arg(short = 'C', default_value = ".", help = "Run from this directory")]
    working_directory: PathBuf,
    #[arg(short, long, help = "Suppress progress and report output")]
    quiet: bool,
    #[arg(long, value_parser = ["auto", "always", "never"], default_value = "auto", help = "Colorize diagnostic output (auto, always, never)")]
    color: String,
    #[command(subcommand)]
    command: Command,
}

fn apply_quiet(quiet: bool) {
    if quiet {
        QUIET.store(true, Ordering::Relaxed);
    }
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

    Init("Create an empty overlay in the current base repository\n\nRun inside an existing base Git worktree. The overlay lives in .overgit with\nGit metadata at .overgit/gitdir and is excluded from base Git.\n\nExample:\n  overgit init --remote <overlay-url>\n  overgit add config.toml personal.sh\n  overgit commit -m \"personal setup\"\n  overgit push -u origin main\n\nOverrides and single-file whiteouts include original base contents in overlay\nhistory; share only with permitted recipients. Keep important commits pushed:\nraw git clean -xfd/-Xfd and raw git stash -a/--all can delete .overgit.\nUse overgit base clean or overgit base stash -u instead.") {
        remote: Option<String> [long] "Set the overlay origin URL",
        branch: String [long, default_value = "main"] "Initial overlay branch",
        quiet: bool [short, long] "Suppress progress and report output",
    } direct(cwd) => {
        apply_quiet(quiet);
        bootstrap::init(cwd, remote.as_deref(), &branch)
    };
    Clone("Clone an overlay, optionally cloning its base first\n\nWith --base, clone the base into DIRECTORY before installing the overlay.\nWithout --base, run inside an existing base worktree. Repeating the same\noverlay remote and branch is safe.\n\nExamples:\n  overgit clone <overlay-url> --base <base-url> project\n  overgit clone <overlay-url>") {
        url: String [] "Overlay repository URL",
        directory: Option<PathBuf> [] "Destination for a newly cloned base",
        base: Option<String> [long] "Clone this base repository first",
        branch: Option<String> [long] "Select the overlay branch",
        quiet: bool [short, long] "Suppress progress and report output",
    } direct(cwd) => {
        apply_quiet(quiet);
        bootstrap::clone_overlay(cwd, &url, directory.as_deref(), base.as_deref(), branch.as_deref())
    };
    /// Show both repositories and local overlay health; porcelain is JSON
    Status {
        short: bool [short, long, conflicts_with = "porcelain"] "Omit branch and summary lines",
        all: bool [long, conflicts_with = "porcelain"] "Include unchanged owned paths, opaque dirs, and patterns",
        porcelain: bool [long] "Emit versioned JSON for both repositories and diagnostics",
        quiet: bool [short, long] "Suppress report output",
    } Read(repo) => {
        apply_quiet(quiet);
        inspect::status(repo, short, all, porcelain)
    };
    Add("Own files or recursive directories and stage their content\n\nCalling add on an already-owned path restages current working content\nidempotently. Base-tracked files default to override (three-way merged on sync),\nand untracked files become additions.\n\nAdding over a whiteout, inside an opaque directory, or matching a delete pattern\nrecords replace (ours-only, ignoring upstream changes on sync). Pass --replace\nor --override to choose or switch ownership mode explicitly.") {
        replace: bool [long, conflicts_with = "override_mode"] "Own base-tracked files as full replacements that ignore upstream changes on sync",
        override_mode: bool [long = "override"] "Own base-tracked files as overrides that three-way merge upstream changes on sync",
        quiet: bool [short, long] "Suppress progress output",
        paths: Vec<PathBuf> [required = true],
    } Write(repo) => {
        apply_quiet(quiet);
        let mode = if replace {
            ops::AddMode::Replace
        } else if override_mode {
            ops::AddMode::Override
        } else {
            ops::AddMode::Auto
        };
        ops::add(repo, &paths, mode)
    };
    Rm("Hide base files, make directories opaque, add pattern masks, or remove additions\n\nA base file becomes a whiteout. Removing a directory makes it opaque. --pattern\nrecords a gitignore-style glob rule (e.g. SPEC.md or docs/**). Refuses to delete\nuncommitted working changes unless --force is given.\n\nExamples:\n  overgit rm .agents && overgit add .agents\n  overgit rm --pattern SPEC.md\n  overgit untrack .agents") {
        force: bool [short, long] "Remove uncommitted changes or directory obstructions directly",
        patterns: Vec<String> [short = 'p', long = "pattern", value_name = "PATTERN"]
            "Hide tracked base files matching a gitignore-style glob pattern",
        quiet: bool [short, long] "Suppress progress output",
        paths: Vec<PathBuf> [required_unless_present = "patterns"],
    } Write(repo) => {
        apply_quiet(quiet);
        ops::remove(repo, &paths, &patterns, force, ops::Removal::Whiteout)
    };
    Untrack("Return paths or pattern masks to the base repository\n\nRelinquishes ownership and restores base content. Overlay additions are removed\nunless --keep-file is given. Refuses to overwrite uncommitted changes unless\n--force is given.\n\nExamples:\n  overgit untrack config.toml\n  overgit untrack .agents\n  overgit untrack --pattern SPEC.md") {
        force: bool [short, long] "Overwrite uncommitted changes or directory obstructions directly",
        all: bool [long, conflicts_with_all = ["paths", "patterns"]] "Relinquish all overlay ownership",
        keep_file: bool [long] "Keep overlay additions in the working tree unless a mask hides the base file",
        patterns: Vec<String> [short = 'p', long = "pattern", value_name = "PATTERN"]
            "Remove a pattern rule and restore matching base files",
        quiet: bool [short, long] "Suppress progress output",
        paths: Vec<PathBuf> [required_unless_present_any = ["all", "patterns"]],
    } Write(repo) => {
        apply_quiet(quiet);
        ops::remove(repo, &paths, &patterns, force, ops::Removal::Untrack { all, keep_file })
    };
    Commit("Record current owned content; missing files retain their saved content\n\nStages current existing owned files before committing unless --no-all is given.\nWithout -m, Git opens its configured editor. Finish pending sync before\ncommitting.") {
        message: Option<String> [short, long] "Commit message; omit to open the Git editor",
        amend: bool [long] "Replace the last overlay commit",
        no_all: bool [long] "Commit the existing index without staging working files",
        quiet: bool [short, long] "Suppress commit summary output",
    } Write(repo) => {
        apply_quiet(quiet);
        commit::run(repo, message.as_deref(), amend, no_all)
    };
    /// Run Git against the base, detaching, reattaching, and syncing automatically
    #[command(
        long_about = "Run Git against the base repository\n\nDetaches for worktree-updating commands (pull, merge, rebase, checkout, switch,\nreset, cherry-pick, revert, stash, restore, bisect, am, apply, clean, mv, rm)\nand reattaches automatically when Git is idle. Integration commands (pull,\nmerge, rebase, cherry-pick, revert, am) also auto-sync owned files after\nreattaching, preserving base Git stdout and exiting 3 on sync conflicts.\n\n  overgit base pull\n  overgit base rebase --continue\n  overgit base -- --help\n\novergit base clean protects .overgit with a single -f and refuses -ff;\novergit base stash refuses -a/--all (use overgit base stash -u).\nRaw git clean -xfd/-Xfd and raw git stash -a/--all can delete .overgit."
    )]
    Base {
        git_args: Vec<std::ffi::OsString> [trailing_var_arg = true, allow_hyphen_values = true]
            "Git options, subcommand and arguments",
    } direct(cwd) => base::run(cwd, &git_args);
    Sync("Three-way merge current base revisions into the overlay\n\nAfter updating the base (overgit base pull auto-syncs; manual detach -> update\n-> attach needs sync), sync three-way merges new upstream base HEAD changes into\nowned files (unlike attach, which only restores saved overlay files). Replace\nentries ignore upstream edits.\n\n  overgit sync --dry-run\n  overgit sync\n  overgit resolve <path>            Accept edited conflict markers\n  overgit resolve --keep <path>     Keep your version\n  overgit resolve --replace <path>  Keep your version and ignore future upstream edits\n\nExit 3 means pending decisions; --abort restores pre-sync state.") {
        dry_run: bool [short = 'n', long, conflicts_with = "abort"]
            "Preview merge decisions without writing",
        abort: bool [long] "Restore pre-sync state",
        force: bool [short, long] "Overwrite uncommitted changes on masked or whiteout paths",
        only: Vec<PathBuf> [long, conflicts_with = "abort"]
            "Sync one file or opaque directory; repeat for multiple paths",
        inspect: Option<PathBuf> [long, conflicts_with_all = ["dry_run", "abort", "only"]]
            "Print JSON snapshots for a pending path decision",
        style: String [long, default_value = "merge", value_parser = ["merge", "diff3", "zdiff3"]]
            "Conflict marker style",
        quiet: bool [short, long] "Suppress progress output",
    } Write(repo) => {
        apply_quiet(quiet);
        repo.assert_attached()?;
        repo.assert_no_pull()?;
        if let Some(path) = inspect {
            sync::inspect(repo, &repo.path(&path)?)
        } else if abort {
            sync::abort(repo)
        } else {
            sync::run(repo, &repo.paths(&only)?, &style, dry_run, force)
        }
    };
    Resolve("Resolve sync conflicts or choose an ownership decision\n\nWithout a flag, accept edited text after removing conflict markers. --adopt\nmerges a newly base-tracked addition; --keep turns an upstream-deleted override\ninto an addition; --replace keeps overlay content and ignores future upstream\nedits; --drop and --take-upstream relinquish ownership. Sync completes\nautomatically once the last pending path is resolved. Exit 3 means other\ndecisions remain pending.") {
        keep: bool [long, conflicts_with_all = ["replace", "drop", "adopt", "take_upstream"]] "Keep overlay content",
        replace: bool [long, conflicts_with_all = ["drop", "adopt", "take_upstream"]] "Keep overlay content and switch ownership to replace",
        drop: bool [long, conflicts_with_all = ["adopt", "take_upstream"]] "Relinquish ownership",
        adopt: bool [long, conflicts_with = "take_upstream"] "Merge an addition collision against an empty fork",
        take_upstream: bool [long] "Relinquish ownership and take the base version",
        force: bool [short, long] "Accept edited content even if conflict markers remain",
        quiet: bool [short, long] "Suppress progress output",
        paths: Vec<PathBuf> [required = true],
    } Write(repo) => {
        apply_quiet(quiet);
        repo.assert_attached()?;
        repo.assert_no_pull()?;
        let choices = [(keep, "keep"), (replace, "replace"), (drop, "drop"), (adopt, "adopt"), (take_upstream, "take-upstream")];
        let decision = choices.into_iter().find_map(|(set, name)| set.then_some(name));
        sync::resolve(repo, &repo.paths(&paths)?, decision, force)
    };
    Push("Push the overlay using Git options\n\nArguments are forwarded to git push. Use -- before Git arguments to forward\nhelp, for example overgit push -- --help. Git exit status is preserved.\n\nOverrides and whiteouts include original base snapshots in overlay history;\npush only to recipients permitted to read those files.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.forward_locked("push", &args);
    Pull("Fetch and integrate overlay changes directly into the working tree\n\nCommit overlay changes first. Fetches into .overgit/gitdir and applies\nfast-forward, merge, or --rebase directly to the working tree while keeping\nbase git status clean.\n\nOn conflicts, exits 3 with conflict markers written directly in the working\ntree:\n  # Edit conflicted files\n  overgit pull --continue\n  overgit pull --abort") {
        cont: bool [long = "continue", conflicts_with = "abort"] "Finish a conflicted pull after resolving conflict markers",
        abort: bool [long] "Abort a conflicted pull and restore pre-pull state",
        force: bool [short, long] "Overwrite uncommitted working changes or continue despite conflict markers",
        ff_only: bool [long, conflicts_with_all = ["no_ff", "rebase"]] "Refuse to merge unless fast-forward is possible",
        rebase: bool [long, conflicts_with = "no_rebase"] "Rebase local overlay commits onto upstream",
        no_rebase: bool [long] "Merge upstream changes instead of rebasing",
        ff: bool [long, conflicts_with = "no_ff"] "Allow fast-forward when possible",
        no_ff: bool [long] "Create a merge commit even when fast-forward is possible",
        quiet: bool [short, long] "Suppress progress output",
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true] "Optional fetch flags, repository, and refspecs",
    } Write(repo) => {
        apply_quiet(quiet);
        pull::run(
            repo,
            pull::Options {
                cont,
                abort,
                force,
                ff_only,
                rebase,
                no_rebase,
                ff,
                no_ff,
                quiet,
            },
            &args,
        )
    };
    /// List paths and rules owned by the overlay
    #[command(hide = true)]
    List {
        kind: Option<String> [long, value_parser = ["add", "override", "replace", "delete", "opaque", "pattern"]]
            "Filter by ownership kind",
        porcelain: bool [long] "Emit tab-separated, NUL-terminated records with the path last",
        quiet: bool [short, long] "Suppress output",
    } Read(repo) => {
        apply_quiet(quiet);
        inspect::list(repo, kind.as_deref(), porcelain)
    };
    /// Report ownership; exit 1 if any path is outside the overlay
    #[command(hide = true)]
    Which {
        porcelain: bool [long] "Emit tab-separated, NUL-terminated records with the path last",
        quiet: bool [short, long] "Suppress output",
        paths: Vec<PathBuf> [required = true],
    } Read(repo) => {
        apply_quiet(quiet);
        inspect::which(repo, &paths, porcelain)
    };
    #[command(hide = true)]
    Diff("Show an overlay diff using Git options\n\nArguments are forwarded to git diff against the overlay. Use -- before Git\narguments to forward help, for example overgit diff -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Read(repo) => repo.forward("diff", &args);
    #[command(hide = true)]
    Log("Show overlay history using Git options\n\nArguments are forwarded to git log against the overlay. Use -- before Git\narguments to forward help, for example overgit log -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Read(repo) => repo.forward("log", &args);
    #[command(hide = true)]
    Fetch("Fetch the overlay using Git options\n\nArguments are forwarded to git fetch against the overlay. Use -- before Git\narguments to forward help, for example overgit fetch -- --help. Git exit status\nis preserved.") {
        args: Vec<String> [trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.forward_locked("fetch", &args);
    #[command(hide = true)]
    Attach("Restore saved overlay files and local Git state onto disk\n\nRestores saved overlay files and local Git state onto disk (and hides masked\nbase files) without merging upstream base changes. Use overgit sync to merge\nupstream changes into your owned files. Refuses to overwrite uncommitted edits\nunless --force is given; clean base files are overwritten automatically.\n\nEveryday base update:\n  overgit base pull\n\nManual base update workflow:\n  overgit detach && git pull && overgit attach && overgit sync\n\nRaw git clean -xfd/-Xfd and raw git stash -a/--all can delete .overgit.\nUse overgit base clean or overgit base stash -u instead.") {
        dry_run: bool [short = 'n', long] "Preview without writing; exit 4 if changes are needed",
        force: bool [short, long] "Overwrite uncommitted changes or directory obstructions directly",
        quiet: bool [short, long] "Suppress progress output",
    } Write(repo) => {
        apply_quiet(quiet);
        repo.assert_no_sync()?;
        repo.assert_no_pull()?;
        let changed = ops::reconcile(repo, dry_run, force)?;
        Ok(if changed && dry_run { 4 } else { 0 })
    };
    #[command(hide = true)]
    Detach("Save current overlay content and restore pristine base files\n\nSaves current overlay edits, then restores base index content so base Git can\nupdate normally. overgit base <cmd> handles detach, reattach, and sync\nautomatically. Refuses to remove uncommitted whiteout files or directory\nobstructions unless --force is given.") {
        force: bool [short, long] "Overwrite unexpected whiteout content and directory obstructions directly",
        quiet: bool [short, long] "Suppress progress output",
    } Write(repo) => {
        apply_quiet(quiet);
        ops::detach(repo, force, false)
    };
    #[command(hide = true)]
    Doctor("Diagnose local state; fix repairs safe drift while retaining normal edits\n\nUse doctor --fix after an interrupted mutation or to repair safe local drift.\nSafe repairs preserve ordinary local edits and refuse to clobber dirty files.\n--rebuild reconstructs lost ownership from overlay index files and resets\nunknown fork points against the current base. Warnings exit 4.") {
        fix: bool [long] "Repair safe drift and roll back interrupted mutations",
        rebuild: bool [long, requires = "fix"]
            "Infer lost ownership from overlay files and reset unknown fork points against the current base",
        porcelain: bool [long] "Emit a JSON array of diagnostics with severity and repair hints",
        verbose: bool [short, long, conflicts_with = "porcelain"]
            "Expand truncated path lists and routine info summaries",
        quiet: bool [short, long] "Suppress report output",
    } Discover(repo) => {
        apply_quiet(quiet);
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
    #[command(hide = true)]
    Worktree("Manage paired linked worktrees for the base and overlay\n\nPaired worktrees share Git history with independent branches. Use overgit\nworktree add to create paired worktrees.") {
        #[command(subcommand)]
        action: WorktreeCommand [],
    } Discover(repo) => action.run(repo);
    #[command(hide = true)]
    Hooks("Manage opt-in base hooks that reapply the overlay\n\nOpt-in hooks reapply the overlay after base checkout, merge, and rewrite,\nbefore existing shell hook code. Foreign-language hooks are skipped.") {
        #[command(subcommand)]
        action: HookCommand [],
    } Write(repo) => bootstrap::hooks(repo, matches!(action, HookCommand::Install));
    #[command(hide = true)]
    Git("Run arbitrary Git against the overlay, bypassing overgit safeguards\n\nRuns Git directly against the overlay and can modify its manifest, index, and\nworking files outside overgit safeguards. Exit status is preserved.") {
        args: Vec<String> [required = true, trailing_var_arg = true, allow_hyphen_values = true],
    } Lock(repo) => repo.passthrough_locked(args);
    #[command(hide = true)]
    Update("Update overgit to the latest build on the configured update channel\n\nDownloads the latest verified release archive from GitHub, checks its SHA-256\nchecksum and reported version, and atomically replaces the running executable.\n\nChannels:\n  main    Latest builds from the main branch (default)\n\nExamples:\n  overgit update                  Install the latest build on the saved channel\n  overgit update --check          Check for updates without installing\n  overgit update --channel main   Select the main channel and update\n  overgit update --force          Reinstall even if already up to date\n\nRequires curl and tar.") {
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
    /// Remove a paired worktree
    Remove {
        path: PathBuf [],
        force: bool [short, long] "Allow removal with dirty files or pending operations; uncommitted data can be lost",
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
    use clap::{CommandFactory as _, Parser as _};

    fn check_command_surface(cmd: &clap::Command, path: &str) {
        let aliases: Vec<_> = cmd.get_all_aliases().collect();
        assert!(
            aliases.is_empty(),
            "command {path:?} must not define aliases: {aliases:?}"
        );
        for arg in cmd.get_arguments() {
            let long_aliases: Vec<_> = arg.get_all_aliases().into_iter().flatten().collect();
            assert!(
                long_aliases.is_empty(),
                "arg {:?} on {path:?} must not define aliases: {long_aliases:?}",
                arg.get_id()
            );
            let short_aliases: Vec<_> = arg.get_all_short_aliases().into_iter().flatten().collect();
            assert!(
                short_aliases.is_empty(),
                "arg {:?} on {path:?} must not define short aliases: {short_aliases:?}",
                arg.get_id()
            );
        }
        for rendered in [
            cmd.clone().render_help().to_string(),
            cmd.clone().render_long_help().to_string(),
        ] {
            let lower = rendered.to_ascii_lowercase();
            for forbidden in [
                "compatibility",
                "deprecated",
                "legacy",
                "[aliases:",
                "[alias:",
            ] {
                assert!(
                    !lower.contains(forbidden),
                    "help text for {path:?} must not mention {forbidden:?}:\n{rendered}"
                );
            }
        }
        for sub in cmd.get_subcommands() {
            let sub_path = format!("{path} {}", sub.get_name());
            check_command_surface(sub, &sub_path);
        }
    }

    #[test]
    fn cli_has_no_aliases_or_deprecated_help_text() {
        let root = Cli::command();
        check_command_surface(&root, "overgit");
    }

    #[test]
    fn git_arguments_keep_their_help_and_option_meanings() -> anyhow::Result<()> {
        assert!(Cli::try_parse_from(["overgit", "base", "-C", "dir", "pull", "--help"]).is_ok());
        let cases = ["-- --help", "status --help", "--quiet --help"];
        for command in ["diff", "log", "push", "fetch", "git"] {
            for case in &cases {
                let args = case.split_whitespace();
                let input = ["overgit", command].into_iter().chain(args.clone());
                let parsed = Cli::try_parse_from(input)?;
                let (Command::Diff { args: forwarded }
                | Command::Log { args: forwarded }
                | Command::Push { args: forwarded }
                | Command::Fetch { args: forwarded }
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

    #[test]
    fn subcommand_quiet_works_on_non_passthrough_and_forwards_on_passthrough() -> anyhow::Result<()>
    {
        let parsed = Cli::try_parse_from(["overgit", "commit", "-qm", "msg"])?;
        assert!(matches!(
            parsed.command,
            Command::Commit {
                quiet: true,
                message: Some(ref m),
                ..
            } if m == "msg"
        ));
        let diff = Cli::try_parse_from(["overgit", "diff", "--quiet"])?;
        assert!(matches!(diff.command, Command::Diff { ref args } if args == &["--quiet"]));
        let push = Cli::try_parse_from(["overgit", "push", "-q"])?;
        assert!(matches!(push.command, Command::Push { ref args } if args == &["-q"]));
        Ok(())
    }
}
