# RFC-009: Current CLI precision and complete reset times

Status: Implemented
Author: Illya Yalovyy

## Evidence and goals
On 2026-12-08 the installed Codex 0.175.0 and Claude Code 2.1.340 matched
their latest official GitHub releases. Read-only live probes confirmed Codex's
quota and reset-credit schema remains compatible. Claude now includes optional
`percent_precise` alongside the older rounded `percent`. Its zero-cost usage
command still reports no model involvement.

Use valid precise Claude percentages for quota selection, thresholds and bars,
with fallback to the existing percent field. Keep resets' local time of day for
weekly windows and credit expiries, respecting the selected 12/24-hour clock.
Do not describe an elapsed reset timestamp as a future countdown. Preserve the
compact popup and existing provider request count and dependencies.

## Options and decision
Keeping whole percentages and date-only weekly resets discards reported data.
Adding separate details rows wastes height. Instead, display fractional usage
with one decimal and retain the clock on the existing reset/expiry line. Avoid
rounding a sub-100 value to a misleading 100%, or a small positive value to zero.
Use a slightly wider percentage cell for fractional boundary labels. Shorten
credit wording to keep date/time on one line at the usual popup width.

## Validation
Add sanitized current-version fixtures and regressions for precise percentages,
malformed/absent precision fallback, threshold and limit-hit boundaries, local
12/24-hour reset/expiry text and passed reset times. Verify old fixtures remain
compatible. Parse live captures through the updated code and retain the Claude
zero-cost envelope checks. Render the enriched multi-window fixture in both
clock formats and assert no scroll in a normal 720 px content area. Actual
Wayland input remains separate from offscreen layout validation.

## Delivery
- [x] Implement and test parsing/display changes.
- [x] Validate live captures and offscreen layouts in both renderer configurations.
- [x] Prepare patch release 0.3.1.

Local validation passed: 65 Rust tests in each renderer configuration, 22 Python
tests, Clippy, formatting, metadata checks and both offscreen render passes.
The release workflow must pass and its published RPM checksum must be verified
after pushing the release commit.
