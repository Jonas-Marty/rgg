# rgg

A fast TUI for finding text in files (ripgrep engine) and jumping to VS Code at the match.

![rgg demo: live search, file-type filter, per-match list, regex mode, word-part editing, search history and pane resizing](docs/demo.svg)

```
rgg [PATH] [-t TYPE]... [--regex]
```

- Type to search (live). ↑↓ select, Enter opens VS Code with the repo folder at the file and line.
- Expressions: `IFoo AND Bar`, `Error OR Warn`, `IFoo AND NOT Dispose`; Ctrl+F switches AND / NOT between same line and same file.

  ![rgg expressions: the same AND query per line and per file, NOT, OR](docs/demo-expr.svg)

- Ctrl+R literal/regex · Ctrl+T file types · Ctrl+O settings · Ctrl+L per-file/per-match list · Alt+W wrap · Alt+P hide/show preview · Alt+←/→ or drag the pane border to resize · Alt+↑/↓ search history · F1 help.
- Config: `%USERPROFILE%\.rgg\config.toml`. File types, hidden, ignored and mode are remembered per git root.
- File types are ripgrep's list plus `xaml` and `props`. The Ctrl+T filter matches names and extensions, so `props` also finds `msbuild`. For an extension no type has, type it in the filter and pick the `+ new type` row (Space adds, Enter adds and closes). For several extensions in one type, define it in the config; it shows up in Ctrl+T and works with `-t`. Using a built-in name replaces that type's patterns.

  ```toml
  [custom_types]
  razor = ["*.razor", "*.cshtml"]
  nuget = ["*.props", "*.targets", "nuget.config"]
  ```

See [docs/design.md](docs/design.md) and [docs/mockup.md](docs/mockup.md).

## Install

Download `rgg-windows-x64.exe` (or `-arm64`) from the [latest release](https://github.com/Jonas-Marty/rgg/releases/latest), rename it to `rgg.exe` and put it in a folder on your PATH. It needs no Rust and no Visual C++ runtime. Verify a download with `SHA256SUMS.txt` or `gh attestation verify rgg-windows-x64.exe --repo Jonas-Marty/rgg`.

## Release

Bump `version` in `Cargo.toml`, commit, then tag and push:

```
git tag v0.3.0
git push origin v0.3.0
```

[.github/workflows/release.yml](.github/workflows/release.yml) tests, builds x64 and arm64, and publishes the release with notes generated from the commits.

## Build

```
cargo build --release
```

The binary is `target/release/rgg.exe`. Install it on PATH with `cargo install --path .`.

On Windows, Rust needs the MSVC linker ("Desktop development with C++" in Visual Studio).

## Demo

`docs/demo.svg`, `docs/demo-expr.svg` and `docs/screenshot.svg` are rendered from the real UI with scripted key presses (no screen recorder needed):

```
cargo run --release --example demo
```
