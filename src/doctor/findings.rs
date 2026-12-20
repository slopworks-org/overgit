use serde::Serialize;

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Warning,
}
#[derive(Serialize)]
pub struct Problem {
    pub severity: Severity,
    pub code: &'static str,
    pub path: Option<String>,
    pub fixable: bool,
    pub message: std::borrow::Cow<'static, str>,
    pub hint: &'static str,
}

impl Problem {
    pub(crate) fn location(&self) -> String {
        self.path
            .as_ref()
            .map_or_else(String::new, |path| format!(" {path:?}"))
    }
    pub(super) fn because(mut self, message: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        self.message = message.into();
        self
    }
    pub(super) fn at(mut self, path: &str) -> Self {
        self.path = Some(path.to_owned());
        self
    }
    pub(super) fn fixable(mut self, fixable: bool) -> Self {
        self.fixable = fixable;
        self
    }
    pub(super) fn with_hint(mut self, hint: &'static str) -> Self {
        self.hint = hint;
        self
    }
}
const INFO: (Severity, bool) = (Severity::Info, false);
const WARNING: (Severity, bool) = (Severity::Warning, false);
const REPAIR: (Severity, bool) = (Severity::Warning, true);
macro_rules! diagnostics {
    ($($issue:ident: $class:ident, $code:literal, $message:literal, $hint:expr;)*) => {
        $(pub(super) const $issue: Problem = Problem {
            severity: $class.0, fixable: $class.1, code: $code, path: None,
            message: std::borrow::Cow::Borrowed($message), hint: $hint,
        };)*
        #[cfg(test)]
        const ALL: &[&Problem] = &[$(&$issue),*];
    };
}
const FIX: &str = "run overgit doctor --fix";
diagnostics! {
    ADD_COLLISION: WARNING, "add-collision",
        "base started tracking an overlay addition",
        "run overgit sync and choose an explicit ownership decision";
    ASSUME_UNCHANGED: WARNING, "assume-unchanged",
        "base has an assume-unchanged flag",
        "left under your control; clear it with git update-index --no-assume-unchanged <path> if unwanted";
    BASE_DETACHED: INFO, "base-detached",
        "base HEAD is detached",
        "this is supported; select a branch before relying on upstream tracking";
    BASE_EXCLUDE_DRIFT: REPAIR, "base-exclude-drift",
        "managed base exclude block needs repair",
        FIX;
    BASE_EXCLUDE_UNAVAILABLE: WARNING, "base-exclude-unavailable",
        "",
        "repair the exclude file or sibling worktree before changing ownership";
    BASE_INDEX_DIVERGENCE: WARNING, "base-index-divergence",
        "base index differs from HEAD at an owned path",
        "review and commit or unstage base changes explicitly; doctor preserves them";
    BASE_OPERATION_IN_PROGRESS: WARNING, "base-operation-in-progress",
        "",
        "finish or abort the base operation, or disable sparse checkout, before mutating the overlay";
    BASE_PULL_OWNED: WARNING, "base-pull-owned",
        "fetched upstream changes an owned path",
        "run overgit base pull, then overgit sync";
    BASE_SPARSE_CHECKOUT: WARNING, "base-sparse-checkout",
        "",
        "finish or abort the base operation, or disable sparse checkout, before mutating the overlay";
    CLEAN_UNPROTECTED: WARNING, "clean-unprotected",
        "overlay metadata may be removed by base git clean",
        "avoid git clean until the nested overlay repository is restored";
    DELETE_PATTERN: INFO, "delete-pattern",
        "base files matching this pattern are hidden while attached",
        "use overgit restore --pattern <pattern> to expose matching base files";
    DETACH_INTERRUPTED: WARNING, "detach-interrupted",
        "detach is incomplete",
        "run overgit attach to restore saved overlay content; doctor does not silently remount it";
    DETACH_MARKER_INVALID: WARNING, "detach-marker-invalid",
        "detach marker is unreadable",
        "inspect saved overlay content and run overgit attach when ready";
    DETACH_MARKER_STALE: WARNING, "detach-marker-stale",
        "detach marker remains although worktree, flags and excludes are mounted",
        "inspect the marker, then run overgit attach to confirm and clear it";
    EXTERNAL_OVERLAY_WORKTREE: WARNING, "external-overlay-worktree",
        "external Git worktree checked out .overgit/ directly instead of mounting onto the base worktree",
        "remove the misplaced .overgit/ checkout or recreate the worktree with overgit worktree add or overgit clone";
    LEGACY_OVERLAY_GITDIR: REPAIR, "legacy-overlay-gitdir",
        "overlay uses legacy .overgit/.git layout that external multi-repo tools may treat as a nested repository",
        FIX;
    MANIFEST_INVALID: REPAIR, "manifest-invalid",
        "working manifest is missing or invalid",
        "run overgit doctor --fix to try valid index and HEAD copies; add --rebuild to infer ownership if no copy survives";
    MANIFEST_UNTRACKED: REPAIR, "manifest-untracked",
        "manifest is missing from the overlay index",
        FIX;
    MUTATION_INTERRUPTED: REPAIR, "mutation-interrupted",
        "a local mutation has a durable recovery snapshot",
        "run overgit doctor --fix to restore the original state; changed bytes are rescued first";
    OPAQUE_DIRECTORY: INFO, "opaque-directory",
        "base files in this directory are hidden while attached",
        "use overgit restore <dir> to expose its base files";
    OPAQUE_FILE_VISIBLE: REPAIR, "opaque-file-visible",
        "base file is visible inside an opaque directory",
        "run overgit sync or overgit doctor --fix to hide it and back up any local edits";
    ORPHAN_OVERLAY_FILE: REPAIR, "orphan-overlay-file",
        "overlay index has undeclared content",
        "run overgit doctor --fix --rebuild to infer ownership and reset unknown fork points against the current base";
    OVERLAY_CONFIG_DRIFT: REPAIR, "overlay-config-drift",
        "",
        FIX;
    OVERLAY_CONTENT_MISSING: REPAIR, "overlay-content-missing",
        "saved overlay content is missing from the index",
        "run overgit doctor --fix to restore it from HEAD or the existing worktree";
    OVERLAY_EXCLUDE_DRIFT: REPAIR, "overlay-exclude-drift",
        "overlay metadata exclude patterns need repair",
        FIX;
    OVERLAY_GITDIR_CONFLICT: WARNING, "overlay-gitdir-conflict",
        "both .overgit/gitdir and legacy .overgit/.git exist",
        "inspect both directories, preserve any needed commits or refs, and remove the unused one manually";
    OVERLAY_INDEX_INVALID: WARNING, "overlay-index-invalid",
        "",
        "finish the overlay Git operation or restore its index from a safe commit";
    OVERLAY_UNAVAILABLE: WARNING, "overlay-unavailable",
        "",
        "restore .overgit/gitdir from a safe backup or clone; existing project bytes are retained";
    OVERLAY_UNBORN: WARNING, "overlay-unborn",
        "overlay has no commit",
        "run overgit commit to make the saved content portable";
    OVERLAY_WORKTREE_INVALID: REPAIR, "overlay-worktree-invalid",
        "overlay core.worktree is incorrect",
        FIX;
    OWNED_SKIP_MISSING: REPAIR, "owned-skip-missing",
        "owned path is not hidden from the base",
        FIX;
    PATH_CASE_MISMATCH: WARNING, "path-case-mismatch",
        "",
        "review the path spelling before applying or reconstructing ownership";
    PATH_UNAVAILABLE: WARNING, "path-unavailable",
        "",
        "repair the reported path or Git index obstruction before applying content";
    PATTERN_FILE_VISIBLE: REPAIR, "pattern-file-visible",
        "base file matching a pattern is visible",
        "run overgit sync or overgit doctor --fix to hide it and back up any local edits";
    PULL_IN_PROGRESS: INFO, "pull-in-progress",
        "",
        "use overgit pull --status, overgit pull --git, overgit pull --continue or overgit pull --abort";
    PULL_STATE_INVALID: WARNING, "pull-state-invalid",
        "",
        "preserve .overgit/local/pull before attempting recovery";
    RECOVERY_ENTRIES: INFO, "recovery-entries",
        "",
        "use overgit recovery list and overgit recovery inspect ID; preview restores with overgit recovery restore ID --dry-run; delete unneeded entries with overgit recovery prune";
    RECOVERY_STORAGE_UNAVAILABLE: WARNING, "recovery-storage-unavailable",
        "",
        "inspect local recovery storage manually without following symlinks; preserve its entries before repairing the obstruction";
    RECOVERY_STORAGE_UNSAFE: WARNING, "recovery-storage-unsafe",
        "",
        "inspect local recovery storage manually without following symlinks; preserve its entries before repairing the obstruction";
    STAGED_MASKED_FILE: WARNING, "base-index-divergence",
        "",
        "commit or unstage the base changes before repairing the mask";
    STALE_MANAGED_HOOKS: REPAIR, "stale-managed-hooks",
        "installed managed base hooks are outdated and reference legacy .overgit/.git or removed apply",
        FIX;
    SYNC_IN_PROGRESS: INFO, "sync-in-progress",
        "",
        "inspect with overgit sync --dry-run or overgit sync --inspect PATH; resolve and continue, or run overgit sync --abort";
    SYNC_INTERRUPTED: WARNING, "sync-interrupted",
        "sync stopped before applying its full plan",
        "run overgit sync --abort before retrying";
    SYNC_STATE_INVALID: WARNING, "sync-state-invalid",
        "",
        "preserve .overgit/local/sync.json and recover its snapshots before removing it";
    TRACKED_IGNORE_OVERGIT: WARNING, "tracked-ignore-overgit",
        "tracked ignore file contains an overgit managed marker",
        "keep local overlay patterns in Git info/exclude; review intentional project rules manually";
    UNOWNED_SKIP: WARNING, "unowned-skip",
        "base has an unowned skip-worktree flag",
        "clear it with git update-index --no-skip-worktree <path> if unwanted; doctor does not adopt it";
    UPSTREAM_DELETED: WARNING, "upstream-deleted",
        "base HEAD no longer tracks the owned path",
        "run overgit sync and choose an explicit ownership decision";
    WHITEOUT_TRACKED: REPAIR, "whiteout-tracked",
        "whiteout has unexpected saved file content",
        "run overgit doctor --fix to rescue and remove it from the overlay index";
    WORKTREE_DRIFT: REPAIR, "worktree-drift",
        "worktree lost its saved overlay content or mode",
        "run overgit doctor --fix; unexpected existing bytes are rescued before replacement";
}

#[cfg(test)]
mod tests {
    use super::ALL;

    #[test]
    fn non_fixable_static_hints_do_not_suggest_running_doctor_fix() {
        for problem in ALL {
            if !problem.fixable {
                assert!(
                    !problem.hint.contains("run doctor --fix")
                        && !problem.hint.contains("run overgit doctor --fix"),
                    "non-fixable finding {:?} has misleading hint: {:?}",
                    problem.code,
                    problem.hint
                );
            }
        }
    }
}
