# Changelog

## 0.3.2 — 2026-12-13

- Add a screenshot of the Claude and Codex usage popup to the README.

## 0.3.1 — 2026-12-08

- Validate limits and reset output against current Codex 0.175.0 and Claude Code 2.1.340.
- Use Claude precise percentages when valid, with compatibility fallback to rounded values.
- Preserve fractional usage in labels and tooltips without falsely rounding up to a limit hit.
- Keep local reset and reset-credit expiry times visible in both clock formats; distinguish passed timestamps.
- Retain a scroll-free normal popup with precision and full reset details.

## 0.3.0 — 2026-11-21

- Validate live Claude Code 2.1.330 and Codex CLI 0.166.0 usage output without model turns.
- Show Claude weekly usage shares, scoped model allowances and extra-usage state.
- Show Codex plan, credit balance, spending-control status and available reset-credit expiry.
- Keep optional metadata failures separate from quota parsing and preserve a scroll-free normal dropdown.

## 0.2.4 — 2026-11-18

- Remove duplicate limit-hit banners and combine quota names with durations.
- Let the compact popup grow with its contents instead of scrolling at a fixed 500 px body limit.
- Preserve full model names, reset times, percentages and distinct access/workspace explanations.
- Add normal, limit-hit and constrained-popup layout regressions and rendered evidence.

## 0.2.3 — 2026-11-09

- Publish using the GitHub draft release ID directly, avoiding delayed release-list visibility.
- Add regression coverage for draft creation before it appears in listings.
- Reuse compatible build caches across version bumps while Cargo checks dependency fingerprints.

## 0.2.2 — 2026-11-09

- Install documentation payloads in the minimal Fedora CI image so the RPM smoke test verifies bundled source archives.

## 0.2.1 — 2026-11-09

- Trust the mounted CI checkout explicitly so Git validation works inside the Fedora container.

## 0.2.0 — 2026-11-09

- Add GitHub Actions tests and Fedora 45 RPM builds for each pushed commit.
- Publish verified main-branch RPMs automatically with immutable version tags and digest checks.
- Exercise both renderer feature configurations, documentation tests, offscreen renders and RPM installation/removal.
- Fix the offscreen test harness to compile with the software-only renderer.
- Keep PR/branch validation read-only and isolate release permissions.
- Add tested commit planning, committed-version checks and safe publication/retry logic.

## 0.1.2 — 2026-11-09

- Record standing authorization to push and publish verified changes.
- Publish the provider fixes and expanded tests from 0.1.1.

## 0.1.1 — 2026-11-08

- Honor the live refresh interval in both providers and rate-limit repeated popup refreshes.
- Back off after failed refreshes even while displaying retained cached data.
- Keep model-specific Codex quotas out of the overall meter when no main bucket exists.
- Check Claude cost envelopes on failed exits; kill and reap timed-out/oversized processes.
- Bound subprocess output to 1 MiB without adding dependencies or timers.
- Add offline provider/driver regressions and isolated release-policy tests to the quality gate.

## 0.1.0 — 2026-11-08

- First independent AI Quota release for the COSMIC panel and dock.
- Claude Code and Codex usage meters, reset windows, freshness and settings.
- Rename the binary, desktop entry, app ID and Codex client identity.
- Fedora 45 RPM with license notices and corresponding source included.
- Document migration from COSMIC Claudometer; enforce semantic version bumps.
- Keep original history in Claudometer; GNOME development returns there.
