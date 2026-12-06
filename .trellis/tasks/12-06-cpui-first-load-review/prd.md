# CPUI first-load popup rendering and parallel review

## Confirmed request

- The history popup is incomplete on its first load. It must render the visible history and bottom search/filter controls without needing a mouse movement, resize, or a second opening.
- Run independent parallel review of the current CPUI changes and report only evidence-backed regressions.
- The user explicitly chose to keep this work on `cpui` and publish `cpui-latest`; do not merge the UI rewrite to `main`.

## Scope

- Review baseline: `f5655827ae11ec188826e02cde4e32dd0da9412f` (merge base with main).
- Review head: `e06cfab0f6340b82030eef2848ea7882d2b53ed1` on `cpui`.
- Runtime focus: `rust/src/desktop.rs`, `rust/src/desktop/{popup,settings_ui,cleanup,edit}.rs`, `rust/src/{main,platform,settings,win}.rs`, their previous Win32 implementations, and CI/release wiring.
- New task files are context for this run, not unreviewed user work. Generated lockfile changes are not a source of style findings.

## Implementation requirements

1. Trace the full first-frame causal chain using the pinned CPUI source before choosing a fix. Distinguish clipping/row measurement from virtual-list scroll initialization and delayed repaint.
2. Fix the confirmed cause in the smallest shared path. Preserve bottom-up ordering, newest selection, search/filter focus, IME, restored size/position, and the existing row cap.
3. Add a targeted regression test that exercises the real first-frame layout/viewport when feasible, not only the same arithmetic as the implementation.
4. Re-check any accepted parallel-review findings independently. Safe, local correctness fixes may be included; architecture, storage semantics, new features, and weak/speculative findings must not be silently folded in.
5. Keep the CPUI revision and dependency list unchanged. Fonts remain startup-loaded; do not add a runtime font-set API that the pinned version lacks.
6. Preserve immutable `.clip.json` files, sidecar pin/delete state, and machine ownership rules. No storage-layer redesign.

## Validation and finish

- No local `cargo build`, `cargo check`, `cargo test`, or executable launch.
- Local validation: `git diff --check`, changed-file `rustfmt --edition 2021 --check`, explicit nested-file `python tools/brace_check.py`, source/API review.
- Single writer in the checkout. Parallel reviewers are read-only and cannot spawn children, change branches, commit, or push.
- Main session owns final acceptance, commit and push to `cpui`, CI watching, and preview release verification.
- Both applicable GitHub Actions workflows must be green; `cpui-latest` must identify the final commit.
- Report any manual visual verification still needed honestly; CI is not proof of actual on-device appearance.

## Review outcome

The six read-only reviewers and the main session converged on `research/review-synthesis.md`.
The reported intermittent "list shows only a few rows" was not reproducible from the code:
the first frame, sticky-end scroll, row-height round trip, saved layout and the user's real
892×607 size all check out. Instead of guessing at a runtime change, the first frame is now
rendered in a test, so a real blank/clipped regression fails CI.

Accepted and fixed: preview releases no longer take the `latest` marker; a paste read off
the UI thread wakes the app once after its own close so it is not stranded; the window icon
and attach-to-foreground fallback retry until CPUI has shown the window; arrow keys take the
keyboard with them (no double Backspace, no Delete from the search box); Ctrl+Tab refocuses
the search box.

Deliberately skipped (see the synthesis for evidence): font-page wording, the `.bin`
threshold's accessible label, restored sizes below chrome + two rows, work areas smaller
than the chrome, and the mixed-DPI clamp. Each needs a real-window or multi-monitor pass,
not a blind edit.
