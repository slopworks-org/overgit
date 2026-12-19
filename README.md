# overgit

**A version-controlled Git overlay CLI for personal files, local config overrides, and hidden upstream paths in a shared working tree.**

[![CI](https://img.shields.io/github/actions/workflow/status/slopworks-org/overgit/ci.yml?branch=main&style=flat&label=CI)](https://github.com/slopworks-org/overgit/actions/workflows/ci.yml)
[![Platform: Linux & macOS](https://img.shields.io/badge/Platform-Linux%20%26%20macOS-blue?style=flat)](#install)
[![Rust 1.92+](https://img.shields.io/badge/Rust-1.92%2B-CE422B?style=flat&logo=rust&logoColor=white)](#install)
[![License: AGPL-3.0-or-later](https://img.shields.io/github/license/slopworks-org/overgit?style=flat)](LICENSE)

Keep private scripts, local configuration overrides, and personal tooling on top of any Git repository without polluting its commit history or relying on fragile `.git/info/exclude` and `skip-worktree` workarounds. Overgit stores your overlay in an independent Git repository (`.overgit`) inside the same working directory, so normal base Git commits stay clean while your personal setup stays versioned, portable, and mergeable.

- **Add and override files** — Track private files or override base-tracked configs while keeping base `git status` clean.
- **Hide and replace upstream paths** — Mask individual base files (whiteouts), replace whole directories (opaque directories), or hide tracked files with gitignore-style glob patterns (`overgit rm --pattern`).
- **Sync and share across machines** — Push, pull, and clone your overlay like any Git repo, update the base with `overgit base pull`, three-way merge upstream changes with `overgit sync`, and use paired Git worktrees.
- **Built for safety** — Atomic mutations with automatic rollback, local recovery backups (`overgit recovery`), and health diagnostics (`overgit doctor`).

## Quick start

```sh
overgit init
overgit add personal.sh config.toml
overgit rm --pattern SPEC.md
overgit commit -m "personal setup"

# Update the base repo, then merge upstream changes into owned files
overgit base pull
overgit sync
```

Run `overgit --help` (and `overgit <command> --help`) for workflows, syncing, and safety guidance.

## Install

Download a prebuilt Linux or macOS archive from [GitHub Releases](https://github.com/slopworks-org/overgit/releases) (and update later with `overgit update`), or build from source with system Git and [mise](https://mise.jdx.dev). From this checkout, review `mise.toml`, then run:

```sh
mise trust && mise install
mise exec -- cargo install --path . --locked
```

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE).
