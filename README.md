# persistx

[![Crates.io](https://img.shields.io/crates/v/persistx.svg)](https://crates.io/crates/persistx)
[![Docs.rs](https://docs.rs/persistx/badge.svg)](https://docs.rs/persistx)
[![License](https://img.shields.io/crates/l/persistx.svg)](#license)

Tiny synchronous atomic persistence helper for storing and loading a single typed value or raw byte blob.

By default (`default = []`), `persistx` has **zero external dependencies**—built purely on the Rust standard library and direct OS interfaces. An optional `postcard` feature adds `serde` + `postcard` support when you want `#[derive(Serialize, Deserialize)]` ergonomics.

## Features

- **Zero-dependency core**: Built on `std::fs` and direct OS interfaces (`default = []`).
- **Built-in binary codec & raw byte API**: Use `PersistCodec` (`Encoder` / `Decoder`) or `load_bytes` / `save_bytes` with no external crates.
- **Optional `postcard` + `serde` feature**: Enable `features = ["postcard"]` for `load_postcard`, `load_postcard_required`, and `save_postcard`.
- **Atomic writes**:
  - Writes to `<file>.tmp.<pid>.<nanos>.<seq>` in the destination directory, flushes, and best-effort syncs
  - **Unix**: Creates the temp file with `0o600` permissions, calls `std::fs::rename`, and best-effort syncs the parent directory
  - **Windows**: Uses `MoveFileExW` (`MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`) directly via `kernel32.dll`
- **Cross-platform config paths**: Resolves standard XDG / Unix / Windows config directories automatically, or accepts an explicit path via `Persist::from_path`.

## Installation

### Zero-dependency core

```toml
[dependencies]
persistx = "1.0.0"
```

### With optional `postcard` + `serde` support

```toml
[dependencies]
persistx = { version = "1.0.0", features = ["postcard"] }
serde = { version = "1", features = ["derive"] }
```

> **Note:** This crate uses Rust edition `2024`.

## Quick Start

### Zero-dependency (`PersistCodec`)

```rust
use persistx::{CodecError, Decoder, Encoder, Persist, PersistCodec, PersistError};

#[derive(Debug, Default)]
struct State {
    counter: u64,
}

impl PersistCodec for State {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write(&self.counter);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(Self {
            counter: decoder.read()?,
        })
    }
}

fn main() -> Result<(), PersistError> {
    let store = Persist::<State>::new("my_app", "state.bin");

    // Returns State::default() if the file does not exist yet.
    let mut state = store.load()?;
    state.counter += 1;
    store.save(&state)?;

    Ok(())
}
```

### With `features = ["postcard"]`

```rust
use persistx::{Persist, PersistError};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    counter: u64,
}

fn main() -> Result<(), PersistError> {
    let store = Persist::<State>::new("my_app", "state.pcard");

    let mut state = store.load_postcard()?;
    state.counter += 1;
    store.save_postcard(&state)?;

    Ok(())
}
```

## API Overview

`Persist::new`, `Persist::from_path`, `Persist::path`, `Persist::exists`, `load_bytes`, `load_bytes_required`, and `save_bytes` work for any `T`.

| Method | Signature | Behavior |
| :--- | :--- | :--- |
| `Persist::new` | `(folder: &str, file: &str) -> Self` | Creates a handle targeting `<config_dir>/<folder>/<file>` |
| `Persist::from_path` | `(path: impl Into<PathBuf>) -> Self` | Creates a handle targeting an explicit filesystem path |
| `path` | `(&self) -> PathBuf` | Resolves the target file path without creating directories |
| `exists` | `(&self) -> bool` | Checks whether the target file exists via filesystem metadata |
| `load_bytes` | `(&self) -> Result<Option<Vec<u8>>, PersistError>` | Reads raw bytes, returning `Ok(None)` if missing |
| `load_bytes_required` | `(&self) -> Result<Vec<u8>, PersistError>` | Reads raw bytes, returning `PersistError::Io` if missing |
| `save_bytes` | `(&self, bytes: &[u8]) -> Result<(), PersistError>` | Creates parent directories if missing and atomically writes raw bytes |
| `load` | `(&self) -> Result<T, PersistError>` | Loads and decodes `T` (`PersistCodec + Default`), returning `T::default()` if missing |
| `load_required` | `(&self) -> Result<T, PersistError>` | Loads and decodes `T` (`PersistCodec`), failing if missing |
| `save` | `(&self, value: &T) -> Result<(), PersistError>` | Encodes `T` (`PersistCodec`) and atomically writes it |
| `load_postcard` *(feature `postcard`)* | `(&self) -> Result<T, PersistError>` | Loads and decodes `T` (`DeserializeOwned + Default`), returning `T::default()` if missing |
| `load_postcard_required` *(feature `postcard`)* | `(&self) -> Result<T, PersistError>` | Loads and decodes `T` (`DeserializeOwned`), failing if missing |
| `save_postcard` *(feature `postcard`)* | `(&self, value: &T) -> Result<(), PersistError>` | Serializes `T` (`Serialize`) with `postcard` and atomically writes it |

## Storage Path Resolution

For `Persist::new()`, `path()` resolves the file location using the first available environment variable:

1. `XDG_CONFIG_HOME/<folder>/<file>`
2. `HOME/.config/<folder>/<file>`
3. `APPDATA\<folder>\<file>` (Windows)
4. `./<file>` (fallback to the current working directory)

## Atomicity, Concurrency & Security

- **Concurrency**: If multiple writers call `save()` / `save_bytes()` concurrently, the final rename wins ("last write wins"). `persistx` does not implement cross-process file locking.
- **Security**: Data is stored unencrypted. If confidentiality is required, encrypt the data before persisting it.

## Error Handling

All fallible operations return `Result<_, PersistError>`:

| Variant | Meaning |
| :--- | :--- |
| `PersistError::Io(std::io::Error)` | Filesystem I/O error (read, write, directory creation, rename/replace, or permissions) |
| `PersistError::Codec(CodecError)` | Built-in binary codec error (`UnexpectedEof`, `TrailingBytes`, `InvalidUtf8`, `VarintOverflow`, etc.) |
| `PersistError::Postcard(postcard::Error)` *(feature `postcard`)* | Binary serialization or deserialization error from `postcard` |

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
