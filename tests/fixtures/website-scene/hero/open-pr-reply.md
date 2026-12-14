Opened **#148 Fix the token refresh race** against `main`.

- **Change:** `current_token` holds the refresh lock while it renews, so concurrent requests share one `/oauth/token` call.
- **Tests:** the 14 auth tests pass locally; CI is running `lint` and `test`.
- **Next:** Codex is adding `tests/refresh_race.rs` in this channel. I'll push it to the same branch once the full suite passes.
