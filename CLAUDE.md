# Overgit

The CLI is defined in `src/main.rs`. Interrupted writes are rolled back in `src/mutation.rs`. The user-facing recovery commands live in `src/recovery.rs`. Integration tests in `tests/` run the compiled CLI against real Git.

## Commands

- `mise run check` — run formatting check, locked tests, and Clippy (`fmt`, `test`, `clippy`).
- `mise run fmt` — check Rust formatting (`cargo fmt --all -- --check`).
- `mise run test` — run workspace tests (`cargo test --workspace --locked`).
- `mise run clippy` — run Clippy with warnings denied.

## Project conventions

- Keep project Rust code free of `unsafe`. The workspace lints permit documented unsafe blocks.
- Keep the README to a one-screen introduction. Put workflows and safety guidance in command `--help` so users of the installed CLI can find them.
- Changes to CLI data-safety behavior require a real-Git regression test and independent review.

## Definition of done

- **Everything in the repo is written in English** — code, comments, docs, commit messages, issues and PRs (title and body), whatever language the task was discussed in. The only exception is localization: translations into other languages.
- **Branching:** once the repo is on GitHub (`origin` remote exists), never commit to `main` or merge locally — start each task on a fresh branch off `origin/main` named `<type>/<short-task>` (`fix/`, `feat/`, `refactor/`, `chore/`) and squash-merge on GitHub. Before the repo is on GitHub, commit straight to `main`, one logical conventional commit at a time.
- **One cohesive change = one branch = one PR.** Ship a complete feature in one PR rather than splitting by line count, but keep unrelated refactors or separate tasks in separate PRs.
- **PR title is the squash commit subject:** conventional commit with a required scope, enforced by `.github/workflows/pr-title.yml` (`feat`, `fix`, `refactor`, `chore`, `docs`, `test`, `ci`, `perf`, `revert`; lowercase imperative subject, no trailing period). Add new module scopes to that workflow. The body follows the PR template and describes this PR alone.
- **No AI attribution.** No `Assisted-by:` / `Co-Authored-By: <LLM>` trailers, no agent author/committer identities, and no "Generated with …" lines in PRs or commits.
- **Before opening:** `mise run check` green, then open the PR and report its URL.
