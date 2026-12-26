# Overgit

- Keep `README.md` concise (~55–75 lines) and focused on concrete use cases, quick start, and how Overgit works alongside everyday `git`; put detailed flags, edge-case workflows, and safety guidance in command `--help` so installed CLI users can find them.
- Changes to CLI data-safety behavior require a real-Git regression test and independent review.

## Definition of done

- **English only** across code, comments, docs, commits, issues, and PRs (except localization).
- **Branching & PRs:** never commit to `main` or merge locally; branch off `origin/main` as `<type>/<short-task>` (`fix/`, `feat/`, `refactor/`, `chore/`), one cohesive change per PR, squash-merge on GitHub.
- **PR title & commits:** conventional commit with a required scope (enforced by `.github/workflows/pr-title.yml`; add new scopes there) and zero AI attribution in commits, PR title, or PR body.
- **Before opening:** `mise run check` green, then open the PR and report its URL.
