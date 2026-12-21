# put.io Rust SDK

Supply an async `Transport` that sends one HTTPS request at a time. Enforce deadlines
and response size limits. Disable automatic retries, redirects, logging and ambient authentication.
Use a single `Client` per account so operations share the server's retry deadline.
Record `Response::rate_limit` when headers arrive. Honor that deadline even if the body read fails.

```rust
use putio_sdk::{AccessToken, Client, File, FileId, Result, Transport};

async fn root(transport: impl Transport, token: AccessToken) -> Result<Vec<File>> {
    let mut client = Client::new(transport, Some(token));
    client.validate().await?;
    client.files(FileId::ROOT, 100).await
}
```

Use `device_code` and `check_code` on a signed-out client for device linking.
If `check_code` returns HTTP 404, restart linking. The code may have expired or been consumed.
Store the returned token securely. Verify the account identity before opening its state.
Only `Account::download` builds media requests. It uses the separate account download token.
Strip authorization before following a media redirect.

Treat listing errors as incomplete scans. Never infer deletions from a failed listing.
The server caps `transfers` at 10,000 results. Check a missing transfer directly with `transfer(id)`.
After a rate limit, wait until `RateLimit::retry_at` before retrying a safe read.
If an upload reply is lost, call `upload_offset`. Only `ResumeAt` permits sending more bytes.
The server returns the receipt on the final PATCH and can then remove the session.
For `ReceiptUnknown`, check the original remote file ID and verified content against the saved operation.
For `UploadMissing`, retain the attempted range for review. Matching bytes alone cannot confirm completion.
Never replay a final write to recover a receipt.
Keep upload locations, raw requests, responses and underlying error details private.

## Development

Declare dependencies directly in this crate. Keep it independent of Sync and its workspace settings.
Run `cargo test -p putio-sdk --locked` for the public API and documentation examples.

After `cargo fetch --locked`, `cargo package -p putio-sdk --frozen` builds the local archive offline.
`cargo xtask verify` uses `tar` to unpack a fresh archive and runs
[`tests/public_api.rs`](tests/public_api.rs) in an external consumer.
Extend that test with each public contract. It supplies scripted HTTP responses and a controlled clock.
Keep live reads outside verification. Require explicit opt-in and serialize them on a dedicated test profile.
