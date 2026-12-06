# Shared review and implementation context

## Review intent and exact scope

Replace the old Win32 UI with one CPU-rendered CPUI app while preserving clipboard, hotkey, paste, search, selection, IME, persistence and destructive-action behavior. Recent follow-ups add native controls, configurable typography, an installed-font picker and cleanup pages. The user reports incomplete history-popup rendering on first load and requests parallel review.

Repository: `F:/winc_project/cliplus2`; branch `cpui`.
BASE: `f5655827ae11ec188826e02cde4e32dd0da9412f`
HEAD: `e06cfab0f6340b82030eef2848ea7882d2b53ed1`
Obtain the immutable review diff with `git diff BASE HEAD -- <relevant files>` and read the surrounding code/callers. Never change branches. Do not mistake this run's new untracked Trellis task files for excluded user WIP.

Changed runtime files: `rust/src/desktop.rs`, `rust/src/desktop/popup.rs`, `rust/src/desktop/settings_ui.rs`, `rust/src/desktop/cleanup.rs`, `rust/src/desktop/edit.rs`, `rust/src/main.rs`, `rust/src/platform.rs`, `rust/src/settings.rs`, `rust/src/win.rs`, `rust/Cargo.toml`, `rust/build.rs`, `.github/workflows/{rust,cpui-spike}.yml`. Removed predecessors can be read with `git show BASE:rust/src/{popup,settings_window,cleanup_window,edit_window}.rs`. Read unchanged storage/paste/index code only when a new caller exposes a concrete regression.

Related requirements: `.trellis/tasks/12-04-cpui-full-rewrite/prd.md`, `.trellis/tasks/12-05-cpui-native-visuals/prd.md`, `.trellis/tasks/12-05-settings-fonts/prd.md`, `.trellis/tasks/12-05-font-picker-cleanup/prd.md`.

## Operational boundaries

- READ-ONLY reviewers: no project writes, no generated report files, no local compilation, no executable launch, no dependency updates, no branches/commits/pushes, and no nested agents. Return your report through the tool's output binding.
- Search repository contents with the built-in grep tool; find files with the built-in find tool. Read complete lines rather than falling back to shell grep/rg.
- `AGENTS.md` governs the entire tree. Frontend guidance: `.trellis/spec/frontend/component-guidelines.md`. Backend guidelines apply when inspecting storage/capture callers. The user explicitly chose `cpui` preview publication, not main.
- Immutable `.clip.json`; state in `.pin`/delete sidecars; one machine writes its own directory; automatic cleanup never mutates another machine's directory.
- CPUI is pinned to `f4a1586cfb76d04543f7b0e1c56543852edfc572`. Source available read-only at `C:/Users/issak/.cargo/git/checkouts/cpui-40a5fc79a1e6445b/f4a1586`. Add that directory to your context before using external framework source. Verify methods and layout behavior there instead of guessing. Do not edit it.
- CPUI's startup FontSet is shared and immutable at the public UI level. Family/weight require a tray exit and restart; size may be published with `ui.set_theme` after settings save succeeds.
- Protected `docs/{brainstorms,plans,solutions}` artifacts are never deletion findings. Missing agent-native UI parity alone is advisory unless an explicit product requirement is violated.

## Review output

Persona reviewers return compact JSON: `reviewer`, `findings`, `residual_risks`, `testing_gaps`. Each finding has `title`, `severity` (P0/P1/P2/P3), `file`, positive `line`, `confidence` (50/75/100), `autofix_class` (safe_auto/gated_auto/manual/advisory), `owner` (review-fixer/downstream-resolver/human/release), `requires_verification`, `pre_existing`, and optional `suggested_fix`. Put precise cause/consequence and code citations in `suggested_fix` or the residual/testing notes if necessary; no file writes.

Suppress style/linter nits, speculative future risk, intentional behavior, and issues guarded elsewhere. Anchor 75 requires a concrete reachable consequence verified against callers and framework behavior; anchor 100 requires a definitive code fact. Mark unrelated unchanged-code findings pre-existing and do not inflate severity. No fixed finding quota: an empty array is a valid success.

CE learnings/agent-native reviewers may return concise prose with exact paths and limits. All reviewers stop after their review. Main session will independently synthesize and accept findings before any fixes.
