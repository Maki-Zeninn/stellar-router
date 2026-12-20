# Issue #1742 — Middleware execution order is inconsistent

## Symptom
Middleware registered at different levels did not execute in a predictable order; execution order varied between requests.

## Root cause (`api-server/src/main.rs`)
1. Two layer stacks existed. The canonical `build_app` stack had lost
   `cors_preflight_middleware`, `panic_recovery_middleware` and
   `normalize_path_middleware`; a second full stack was fused, dead, into the
   tail of `normalize_path_case_middleware`, referencing out-of-scope
   `docs`/`state`/`cors`.
2. That dead fragment also left `normalize_path_case_middleware`,
   `content_type_for_extension` and `static_file_response` without closing
   braces — the crate did not compile.
3. `request_id_middleware` duplicated panic recovery via
   `futures::executor::block_on` inside async code; panic handling now lives
   once, in `panic_recovery_middleware`, which wraps it.
4. `AppState::new` arity drifted (5-arg definition vs 6-arg call sites in
   `main()` and `tests.rs`); `register_named_route` treated
   `register_route_name`'s `Result<(), String>` as a `bool`.

## Fix
- One canonical stack in `build_app`, outermost-last order:
  `request_id → path normalization → panic recovery → cors → cors preflight →
  body limit → rate limit`; exactly one normalization layer is applied
  (case-insensitive rewriter when enabled, else the empty-segment collapser).
- Closed the three functions; removed the dead second stack and the
  duplicated `extract::DefaultBodyLimit` import.
- `AppState::new` now takes the case-insensitive flag directly; both `main()`
  and the test helpers call it consistently.
- New regression test: `every_response_carries_x_request_id` —
  `request_id_middleware` must be outermost, so every response (including
  middleware-generated ones) carries `x-request-id`. The existing #1430 tests
  keep asserting 429 responses carry both CORS headers and `x-request-id`.

## Note
On-chain (`contracts/router-middleware`) there is no group tier: hooks resolve
global enable → route config → per-caller override. A true "global → group →
route" tier would be new contract surface and is out of scope for this change.
