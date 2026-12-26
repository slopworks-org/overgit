# overgit

**A version-controlled Git overlay CLI for personal files, local config overrides, and hidden upstream paths in a shared working tree.**

[![CI](https://img.shields.io/github/actions/workflow/status/slopworks-org/overgit/ci.yml?branch=main&style=flat&label=CI)](https://github.com/slopworks-org/overgit/actions/workflows/ci.yml)
[![Platform: Linux & macOS](https://img.shields.io/badge/Platform-Linux%20%26%20macOS-blue?style=flat)](#install)
[![Rust 1.92+](https://img.shields.io/badge/Rust-1.92%2B-CE422B?style=flat&logo=rust&logoColor=white)](#install)
[![License: AGPL-3.0-or-later](https://img.shields.io/github/license/slopworks-org/overgit?style=flat)](LICENSE)

Keep your own `CLAUDE.md`, `.agents/`, local config tweaks, and helper scripts on top of any team repository without polluting its commit history or fighting fragile `.git/info/exclude` and `skip-worktree` workarounds. Overgit stores your overlay in an independent Git repository (`.overgit`) inside the same working directory — base `git status` and pull requests stay clean, while your personal setup stays versioned, portable across machines and worktrees, and mergeable when upstream files change.

- **Add personal files & directories** — Track private agent instructions (`CLAUDE.md`, `.agents/`), scratch scripts, or IDE configs in `.overgit` while base `git status` ignores them completely.
- **Override or replace tracked configs** — Tweak base-tracked files like `config.toml` or `compose.yaml` locally and three-way merge upstream edits automatically (`overgit add`), or pin your own version and ignore upstream changes (`overgit add --replace`).
- **Hide or swap noisy repo paths** — Mask unwanted tracked files locally (`overgit rm` or `overgit rm --pattern "SPEC.md"`), or replace an entire tracked directory with your own (`overgit rm .agents && overgit add .agents`).
- **Sync across machines & worktrees** — Push, pull, and clone your overlay like any Git repo, spin up paired base + overlay worktrees (`overgit worktree add`), and rely on atomic crash rollback, dirty-file protection, and `overgit doctor`.

## Quick start

```sh
# 1. Initialize an overlay inside any existing Git checkout
overgit init --remote git@github.com:you/app-overlay.git

# 2. Add private files, override a base config, or hide noisy tracked paths
overgit add CLAUDE.md scripts/dev.sh   # new personal files
overgit add config.toml                # override base file (3-way merged on base updates)
overgit rm --pattern "SPEC.md"         # hide tracked base files locally

# 3. Commit and push your overlay — base `git status` stays completely clean
overgit commit -m "personal setup"
overgit push -u origin main
```

## Working alongside everyday `git`

Normal base commands (`git status`, `git diff`, `git add`, `git commit`, `git push`) work directly in the working tree as usual. When updating or switching branches in the base repository, run Git through `overgit base` so Overgit detaches the overlay, updates the base, and reattaches cleanly (`pull`, `rebase`, and `merge` also three-way merge upstream changes into overridden files automatically):

```sh
overgit base pull                                # update base + auto-merge overridden files
overgit base switch feat/login                   # switch base branches cleanly
overgit worktree add ../app-feat -b feat/login   # or create a paired base + overlay worktree
```

On another machine, run `overgit clone git@github.com:you/app-overlay.git` inside an existing base checkout (or add `--base <base-url> app` to clone both repositories at once). Run `overgit --help` and `overgit <command> --help` for conflict resolution (`overgit resolve`), opt-in hooks (`overgit hooks install`), and safety guidance.

## Install

- **Prebuilt binary (Linux & macOS):** Download an archive from [GitHub Releases](https://github.com/slopworks-org/overgit/releases), place `overgit` on your `PATH`, and update anytime with `overgit update`.
- **Cargo (Rust 1.92+):**
  ```sh
  cargo install --git https://github.com/slopworks-org/overgit --locked
  ```
- **From a local checkout (with [mise](https://mise.jdx.dev)):** Review `mise.toml`, then run `mise trust && mise install && mise exec -- cargo install --path . --locked`.

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
