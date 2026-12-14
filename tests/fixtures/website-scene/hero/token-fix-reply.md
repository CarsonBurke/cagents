Found it. Two requests that arrive while a token is expiring both see the old token, both call `/oauth/token`, and the second refresh revokes the token the first one just stored.

The fix keeps the token behind the refresh lock, so the second request waits and reuses the new one:

```rust
pub async fn current_token(&self) -> Result<Token> {
    let mut slot = self.slot.lock().await;
    if slot.expires_within(Duration::from_secs(30)) {
        *slot = self.client.refresh(&slot.refresh_token).await?;
    }
    Ok(slot.clone())
}
```

Only `src/auth/refresh.rs` changed, and all 14 auth tests pass. Want me to open a pull request?
