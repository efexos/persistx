# persistx

[![Crates.io](https://img.shields.io/crates/v/persistx.svg)](https://crates.io/crates/persistx)
[![Docs.rs](https://docs.rs/persistx/badge.svg)](https://docs.rs/persistx)
[![License](https://img.shields.io/crates/l/persistx.svg)](#license)

Tiny async persistence helper for atomically storing and loading a single typed value.

`persistx` stores and loads a single value `T` on disk using
[`postcard`](https://crates.io/crates/postcard) (compact binary encoding) and
[`serde`](https://crates.io/crates/serde) over [`tokio`](https://crates.io/crates/tokio).
Saves are written to a temporary file in the destination directory and atomically
renamed/replaced into place to prevent partial writes.

## Features

- **Minimal typed handle**: Store and load a single value `T` via `Persist<T>`
- **Atomic writes**:
  - Writes to `<file>.tmp.<pid>.<nanos>` in the destination directory, flushes, and best-effort syncs
  - **Unix**: Sets `0o600` permissions (best-effort), calls `rename`, and best-effort syncs the parent directory
  - **Windows**: Uses `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`
- **Cross-platform config paths**: Resolves standard XDG / Unix / Windows config directories automatically
- **Async I/O**: Built on `tokio::fs`

## Installation

Add `persistx` (along with `serde` and `tokio`) to your `Cargo.toml`:

```toml
[dependencies]
persistx = "0.1.4"
serde = { version = "1", features = ["derive"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Or run:

```sh
cargo add persistx serde --features serde/derive tokio --features tokio/macros,tokio/rt-multi-thread
```

> **Note:** This crate uses Rust edition `2024`.

## Quick Start

```rust
use persistx::{Persist, PersistError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    counter: u64,
}

#[tokio::main]
async fn main() -> Result<(), PersistError> {
    let store = Persist::<State>::new("my_app", "state.pcard");

    // Returns State::default() if the file does not exist yet.
    let mut state = store.load().await?;
    state.counter += 1;
    store.save(&state).await?;

    Ok(())
}
```

## API Overview

`Persist::new`, `Persist::path`, and `Persist::exists` work for any `T`.
`load`, `load_required`, and `save` require `T: Serialize + DeserializeOwned + Default`.

| Method | Signature | Behavior |
| :--- | :--- | :--- |
| `Persist::new` | `(folder: &str, file: &str) -> Self` | Creates a handle targeting `<config_dir>/<folder>/<file>` |
| `path` | `(&self) -> PathBuf` | Resolves the target file path without creating directories |
| `exists` | `(&self) -> bool` *(async)* | Checks whether the target file exists via filesystem metadata |
| `load` | `(&self) -> Result<T, PersistError>` *(async)* | Loads and decodes `T`, returning `T::default()` if the file is missing |
| `load_required` | `(&self) -> Result<T, PersistError>` *(async)* | Loads and decodes `T`, returning `PersistError::Io` if the file is missing |
| `save` | `(&self, value: &T) -> Result<(), PersistError>` *(async)* | Creates parent directories if missing and atomically writes `value` |

## Storage Path Resolution

`Persist::path()` resolves the file location using the first available environment variable:

1. `XDG_CONFIG_HOME/<folder>/<file>`
2. `HOME/.config/<folder>/<file>`
3. `APPDATA\<folder>\<file>` (Windows)
4. `./<file>` (fallback to the current working directory)

## Atomicity, Concurrency & Security

- **Concurrency**: If multiple writers call `save()` concurrently, the final rename wins ("last write wins"). `persistx` does not implement cross-process file locking.
- **Security**: Data is stored unencrypted in `postcard` binary format. If confidentiality is required, encrypt the data before persisting it.

## Error Handling

All fallible operations return `Result<_, PersistError>`:

| Variant | Meaning |
| :--- | :--- |
| `PersistError::Io(std::io::Error)` | Filesystem I/O error (read, write, directory creation, rename/replace, or permissions) |
| `PersistError::Postcard(postcard::Error)` | Binary serialization or deserialization error |

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
