# put.io Rust SDK

Use `FileId` to distinguish a remote file or folder from other numeric identifiers.
The root folder has ID zero.

```rust
use putio_sdk::FileId;

let folder = FileId::new(42);
assert_ne!(folder, FileId::ROOT);
assert_eq!(folder.get(), 42);
```

## Development

Declare dependencies directly in this crate. Keep it independent of Sync and its workspace settings.
Run `cargo test -p putio-sdk --locked` for the public API and documentation examples.

From a clean checkout, `cargo package -p putio-sdk --locked` builds the local archive.
`cargo xtask verify` uses `tar` to unpack a fresh archive and runs
[`tests/public_api.rs`](tests/public_api.rs) in an external consumer.
Extend that test with each public contract. The SDK currently requires only the standard library.
