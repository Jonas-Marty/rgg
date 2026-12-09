# Idea: rgg's memory search as a VS Code extension

Status: idea, not started. Written 2026-12-03 as a starting point for a later project.

## Why

rgg keeps the files of the selected types in memory and watches them for changes. On D:\Git with `cs`, `csharp`, `csproj` (19,101 files, 82 MB) that gives:

| | VS Code / ripgrep (disk) | rgg (memory) |
|---|---|---|
| Search, disk cache warm | about 0.4 s | 6–20 ms |
| Search, disk cache cold | about a minute | 6–20 ms |
| Memory | small | about 115 MB |
| Load at start | none | 0.6 s warm |

Opening files is the main cost of a search: on Windows every open also goes through Defender. VS Code's built-in search runs ripgrep over the disk, so it pays that cost on every search. Making it search as you type inside VS Code would remove the round trip to the terminal.

## Option A: plug into the built-in Search view (personal use only)

- VS Code has `TextSearchProvider` / `FileSearchProvider` (newer: `TextSearchProvider2`), but they are **proposed APIs**.
- Extensions using proposed APIs **can't be published on the Marketplace**. They only run when VS Code is started with `--enable-proposed-api <publisher.extension>` (most reliably in Insiders).
- **Open question, check first:** VS Code searches local `file:` folders with its own ripgrep. The providers exist for other schemes (remote folders, GitHub Repositories), so it's not certain VS Code would ask an extension's provider for local folders at all. Build a tiny test extension that registers for `file` before investing anything.
- Only worth it if that check passes, and even then it's only usable on your own machine.

## Option B: own search UI with stable APIs (recommended)

Fully possible and publishable.

### UI

Start with one of these and keep the other for later:

1. **QuickPick, search as you type** (like Ctrl+P, but for text). Fastest to build; built-in item highlighting; preview by opening the file in a preview editor as the selection moves (`showTextDocument` with `preview: true, preserveFocus: true`).
2. **Webview panel**: closest to rgg (list on the left, highlighted preview on the right, grouping by repository). More work: own rendering, keyboard handling, theming via CSS variables.

Either way, opening a result is a `showTextDocument` with a selection at line/column (the UTF-16 columns rgg already computes are what VS Code expects).

Keep rgg's features that matter: literal/regex, smart case with the live `[smart: aa]` / `[smart: Aa]` tag and the "no matches, but N ignoring case" hint, AND / OR / NOT expressions, file types, grouping by repository.

### Engine: reuse rgg's Rust code

Move `search.rs`, `cache.rs`, `expr.rs` (and the config bits they need) into a library crate in this repository, used by both the TUI and the extension.

How the extension talks to it:

| Approach | Pros | Cons |
|---|---|---|
| **Sidecar process** `rgg-server` (recommended) | Simple; crash-isolated; same speed as the TUI; easy to debug from a terminal | One process per window; a protocol to define |
| Native Node addon (napi-rs) | No extra process | Node ABI / Electron build hassle; a crash takes down the extension host |
| WASM | One build for all platforms | Slower; no direct disk access or file watching |
| Rewrite in TypeScript | No native code | Regex scanning in JS is noticeably slower |

Sidecar protocol sketch (JSON lines over stdin/stdout):

```jsonc
// extension → server
{"id": 1, "type": "open", "roots": ["D:\\Git"], "types": ["cs", "csproj"], "hidden": false, "noIgnore": false, "memoryMb": 512}
{"id": 2, "type": "search", "query": "OrderService", "mode": "literal", "case": "smart", "scope": "line", "maxFiles": 10000}
{"id": 2, "type": "cancel"}
{"type": "changed", "paths": ["D:\\Git\\app\\Order.cs"]}          // from VS Code's watcher (optional)
{"type": "dirty", "path": "D:\\Git\\app\\Order.cs", "text": "..."} // unsaved editor content (optional)

// server → extension
{"type": "cache", "state": "loading", "files": 12000, "bytes": 52000000}
{"id": 2, "type": "file", "path": "...", "repo": "...", "matches": [{"line": 12, "col": 5, "start": 4, "end": 16, "text": "...", "ranges": [[4, 16]]}], "truncated": false}
{"id": 2, "type": "done", "elapsedMs": 7, "limitReached": false, "ignoreCaseHits": 3}
```

Search results stream like in rgg (`Msg::File` / `Msg::Done`); generations become request ids.

### What VS Code adds over the terminal

- **File watching**: `workspace.createFileSystemWatcher` reuses VS Code's own watcher. It could replace `notify` (send `changed` events to the server), or keep `notify` in the server and ignore VS Code's. Decide after measuring.
- **Unsaved changes**: open editors with unsaved edits can be searched as they are (`workspace.textDocuments`, `onDidChangeTextDocument` → `dirty` messages). Neither rgg nor ripgrep can do that.
- **Scope**: workspace folders as roots; respect `files.exclude` and `search.exclude` (turn them into ignore globs for the walker).
- **Settings**: types, memory limit and case in VS Code settings instead of `~/.rgg/config.toml`.

### Packaging

- One VSIX per platform with the matching `rgg-server` binary: `vsce package --target win32-x64` (also `linux-x64`, `darwin-arm64`, … as needed).
- Windows build: the same linker setup as rgg (build through the Visual Studio Professional `vcvars64.bat` until the Insiders toolchain is fixed).

### Costs and limits

- Memory per VS Code window with that workspace open: about 100–150 MB for a tree like D:\Git's C# files. No sharing between windows (a shared daemon could, at the cost of lifecycle and IPC complexity; see the daemon discussion in `design.md`).
- "All types" over huge trees stays a disk search, as in rgg.

## First steps

1. Spike for Option A: does a `TextSearchProvider` registered for `file` get called for a local folder? (1–2 hours; decides whether A is even possible.)
2. Split rgg into a library crate plus the TUI binary; tests stay green.
3. `rgg-server`: stdin/stdout JSON lines with `open`, `search`, `cancel`; reuse the cache and search code.
4. Extension with a QuickPick: start the server, search as you type, open results at line and column, show cache loading in the QuickPick's busy state / title.
5. Measure in VS Code against the built-in search on D:\Git.
6. Then: webview UI, unsaved-editor content, `search.exclude`, per-platform packaging.

Rough size of a first usable version (steps 2–5): a few days, since the engine already exists.
