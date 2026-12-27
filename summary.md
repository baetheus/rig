# Project Review: `rig`

## Short Description

`rig` is a minimal, Unix-only AI coding harness written in Rust (~3,427 LOC total: ~2,615 production, ~812 tests) that talks to any OpenAI-compatible Chat Completions endpoint supporting tool calling. Its core workflow is deliberately constrained:

> Prompt (args/stdin) → Gated read-only inspection (`search`, `read`, `list_tree`) & HTTP fetches (`get_url`) → Single proposed git-style patch (`save`) that the user can apply, save to `.patches/`, or reject.

There is no shell execution tool, no persistent "always allow" permission store, and no automatic file modification.

**Data flow:** `main` → `config::load` → `Session::send` → `Api::request` & `Session::answer` → `perms` → `tools::Parsed::run`.

### Codebase Size Breakdown

| File | Total LOC | Prod LOC | Test LOC | Responsibility |
| --- | ---: | ---: | ---: | --- |
| `src/main.rs` | 54 | 54 | 0 | Entry point, stdin/CLI wiring, exit codes |
| `src/api.rs` | 195 | 180 | 15 | Chat Completions HTTP client, retries, verbose logging |
| `src/config/mod.rs` | 549 | 409 | 140 | CLI/env/TOML config, security checks, help text |
| `src/config/limits.rs` | 61 | 61 | 0 | `limits!` macro defining all 14 numeric limits |
| `src/net.rs` | 97 | 63 | 34 | Loopback and local/private URL heuristics |
| `src/paths.rs` | 175 | 175 | 0 | Path confinement, symlink checks, hidden-file filtering |
| `src/perms.rs` | 173 | 100 | 73 | Interactive & unattended tool approval logic |
| `src/session/mod.rs` | 316 | 188 | 128 | In-memory conversation loop and tool dispatch |
| `src/tools/mod.rs` | 764 | 594 | 170 | Tool registry, `Call` trait, 5 tools, test helpers |
| `src/tools/save.rs` | 649 | 475 | 174 | Patch planning, git-diff rendering, atomic staging/apply |
| `src/ui.rs` | 394 | 316 | 78 | Terminal sanitization, prompts, token/timing display |
| **Total** | **3,427** | **2,615** | **812** | |

---

## Strengths

1. **Thoughtful, defense-in-depth security model**
   - **Path confinement & secret hiding (`src/paths.rs`)**: Canonicalizes the deepest existing ancestor to block symlink escapes, enforces a sensible default secret denylist (`HIDDEN_FILES`), and unconditionally hides `.rig.toml` and `--config` by file identity (`same_file::is_same_file`) even against `!` overrides, symlinks, and hardlinks.
   - **Oracle resistance**: Hidden files produce the same `ENOENT` error as missing files in `read`, empty output in `list_tree`/`search`, and a uniform refusal in `save`.
   - **Credential hygiene (`src/config/mod.rs`, `src/api.rs`)**: Refuses a config-file `base_url` when the API key comes from `--api-key`/`RIG_API_KEY` (blocking untrusted-config key exfiltration), blocks sending keys over plain HTTP except to loopback, warns when a key-bearing config file is group/world-accessible (`0o077`), redacts auth headers in `--verbose`, strips invalid values from TOML parse errors so keys aren't leaked, and disables HTTP proxies and redirects.
   - **Terminal & patch safety (`src/ui.rs`, `src/tools/save.rs`)**: `ui::clean` escapes control characters and Unicode bidi overrides; approval summaries use `{:?}` to prevent forged lines; `save` blocks writes into `.git`, stages new files with `fsync` + atomic `rename`, and re-verifies file contents and symlink targets before writing.

2. **High engineering discipline & build hygiene**
   - `unsafe_code = "forbid"` in `Cargo.toml`, minimal feature sets on `clap`, `chrono`, and `ureq`, and `rustls-graviola` to avoid C toolchain dependencies.
   - `#[serde(deny_unknown_fields)]` on every config and tool-argument struct.
   - `flake.nix` enforces `cargo test`, `cargo clippy -D warnings`, `rustfmt --check`, and offline `cargo-audit`.

3. **Clean testability & doc-sync tests**
   - Side effects are cleanly injected (`User` trait, `model` closure in `Session::send`, `choice` closure in `Perms::approve`, `var` closure in `Gateway::from_vars`, `read` closure in `ask_with`).
   - `readme_shows_the_defaults` (`src/config/mod.rs:496`) parses the `README.md` example TOML and verifies defaults, `HIDDEN_FILES`, and `TOOLS` stay in sync with code.

---

## Weaknesses

### Bugs & Edge Cases

1. **`save` can hang on FIFOs and has no file-size cap (`src/tools/save.rs:132-136, 431`)**
   - `read` carefully checks `meta.is_file() && meta.len() < limits.read_file_bytes` (`src/tools/mod.rs:453`), and `paths.rs:95` avoids opening non-regular files to prevent blocking on pipes. However, `save::read_original` and `save::apply` call `fs::read_to_string` directly without checking `is_file()` or size.
2. **Absolute paths aren't rejected early in `paths::locate` (`src/paths.rs:127-132`)**
   - `locate` rejects `Component::ParentDir` (`..`) but not `Component::RootDir`. Because `root.join("/etc/passwd")` discards `root`, `locate` proceeds to `symlink_metadata`/`canonicalize` outside the project before catching it at `real.starts_with(root)`. This can leak OS permission errors for paths outside `root`.
3. **Interactive mode leaks intermediate assistant text to `stdout` (`src/session/mod.rs:86-93`)**
   - In unattended mode, assistant commentary accompanying tool calls is routed to `stderr` so `stdout` stays clean. In interactive mode it goes to `stdout`, which corrupts redirected output like the README's own example `rig "Summarize this project" > summary.md`.
4. **Re-opening `/dev/tty` with a fresh `BufReader` per prompt (`src/ui.rs:43`)**
   - When stdin is piped and multiple prompts occur (e.g., `ask` with several questions), a fresh `BufReader` per `read_answer` call can read ahead and discard buffered user input when dropped.
5. **Minor edge cases**
   - `GetUrl::check` (`src/tools/mod.rs:507`) checks `http://`/`https://` case-sensitively, inconsistent with `config::check_transport` and `net::is_local`.
   - `save::ensure_not_link` (`src/tools/save.rs:139, 180, 195`) inspects raw `path` rather than checking intermediate symlinked directories or trailing slashes, and pure renames in `apply` (`src/tools/save.rs:446`) skip the read-only check applied to content edits.
   - `src/tools/mod.rs:460-461` casts `u64 as usize` directly (wraps/truncates on 32-bit targets).
   - `src/main.rs:41-43` unconditionally runs `.trim()` on piped stdin, stripping meaningful leading indentation from piped code or diffs.
   - No check for `choices[0]["finish_reason"] == "length"`, so truncated model responses are silently accepted.
   - `Api::send` (`src/api.rs:161`) marks HTTP `429` and `5xx` as transient, but omits `408 Request Timeout`.
   - `result` (likely a Nix build symlink) is not in `.gitignore` and appears in `list_tree`.

### Performance Bottlenecks

1. **Per-character heap allocations in `ui::clean` (`src/ui.rs:14-32`)**
   - Calls `s.replace("\r\n", "\n")` (full allocation), then allocates a separate heap `String` for **every character** (`c.to_string()`), then collects into a third `String`. On `--verbose` with multi-megabyte JSON bodies, this performs millions of unnecessary allocations.
2. **Quadratic scan + extra allocation in `save::apply_edits` (`src/tools/save.rs:151-159`)**
   - Counts matches with `text.char_indices().filter(|(i, _)| text[*i..].starts_with(old)).count()` ($O(|text| \cdot |old|)$), then scans again and reallocates via `text.replacen`.
3. **New `ureq::Agent` per `get_url` call (`src/tools/mod.rs:525-531`)**
   - Reconstructs TLS configuration and webpki root certificates on every single `get_url` invocation.
4. **Redundant startup work (`src/config/mod.rs:285-287, 366-372, 389`)**
   - Parses CLI arguments twice (building `clap::Command` and `after_help()` twice), serializes `Limits` to `toml::Table` twice, and compiles `Hidden::new` twice when `hidden_files` is set.

### Code Organization & Quality

1. **Inconsistent module layout**
   - `src/session/mod.rs` is the only file in `src/session/` — it should simply be `src/session.rs` like `api.rs`, `paths.rs`, `perms.rs`, `net.rs`, and `ui.rs`.
   - `src/config/mod.rs` (549 LOC) mixes CLI definitions, TOML parsing, security policy, system prompts, and ~95 LOC of hand-formatted help text; meanwhile `src/config/limits.rs` is only 61 LOC.
   - `src/tools/mod.rs` (764 LOC) bundles the tool registry, trait machinery, 5 tools, shared `content_hash`, test utilities, **and** `paths.rs` tests.
2. **Misplaced tests and helpers**
   - `src/paths.rs` (the documented security boundary) has **zero unit tests in the file**; its tests live at the bottom of `src/tools/mod.rs:688-763`, leaving direct `locate`/`resolve` edge cases (absolute paths, `..`, broken symlinks, symlink-outside-root) under-tested.
   - `content_hash` lives in `src/tools/mod.rs:235` despite being shared with `src/api.rs` (and relies on `DefaultHasher`, which is not guaranteed stable across Rust versions).
3. **Abstraction leaks**
   - `Api::request` (`src/api.rs:94`) calls `ui::choice` directly instead of accepting `&mut dyn User`, making retry flows untestable via scripted `User` mocks (hence `api.rs` has only 1 unit test).
   - `eprintln!` is scattered across `perms.rs`, `session/mod.rs`, `tools/save.rs`, and `main.rs` despite `ui.rs` declaring itself responsible for all user output.
   - On any config error, `main.rs:30` dumps the entire ~75-line help text after the error message, pushing the error off-screen.
   - `api.rs:81` hardcodes `https://api.openai.com/` for `prompt_cache_key`.

---

## Recommended Fixes

Priority order from highest impact to lowest:

1. **Harden `save` against FIFOs and huge files (`src/tools/save.rs:132, 431`)**
   - Check `meta.is_file() && meta.len() < limits.read_file_bytes as u64` before reading in `read_original` and `apply` (pass `limits` into `plan`/`apply`).
2. **Reject absolute paths in `paths::locate` (`src/paths.rs:128`)**
   - Change the component check to reject `Component::ParentDir | Component::RootDir | Component::Prefix(_)`.
3. **Fix `ui::clean` allocations (`src/ui.rs:14-32`)**
   - Single-pass `String::with_capacity(s.len())`, collapsing `\r\n` and writing `c.escape_unicode()` directly into the buffer.
4. **Fix `save::apply_edits` to $O(N)$ in-place (`src/tools/save.rs:147-163`)**
   - Use `text.find(old)` to locate the first match, check `text[pos + c.len_utf8()..].contains(old)` for overlapping/duplicate matches (counting only on the error path), and mutate in-place via `text.replace_range(pos..pos + old.len(), new)`.
5. **Route intermediate assistant text to `stderr` when tool calls are present (`src/session/mod.rs:86-93`)**
   - Or at least when `!io::stdout().is_terminal()`, so `rig "..." > out.md` captures only the final answer.
6. **Pass `&mut dyn User` into `Api::request` (or return retryable failures to `Session`) (`src/api.rs:76-103`)**
   - Restores testability of retry logic and keeps all user prompting behind `User`.
7. **Keep `/dev/tty` handle in `Terminal` (`src/ui.rs:37-46, 91`)**
   - Store an optional `BufReader<fs::File>` inside `Terminal` rather than re-opening `/dev/tty` per call.
8. **Avoid dumping full help on config errors (`src/main.rs:28-32`)**
   - Print the error plus a single line: `Run 'rig --help' for usage.`
9. **Fix minor edge cases**
   - Case-insensitive scheme check in `GetUrl::check`; `usize::try_from(...).unwrap_or(usize::MAX)` in `ReadFile`; warn on `finish_reason == "length"`; treat HTTP `408` as transient; only trim CLI prompt/separator without stripping leading indentation of piped stdin; add `result` to `.gitignore`.

---

## Code Organization & Quality Suggestions

1. **Flatten or rebalance directories**
   - Move `src/session/mod.rs` → `src/session.rs`.
   - Move `paths.rs` tests from `src/tools/mod.rs` into `src/paths.rs`, adding direct unit tests for `..`, absolute paths, symlink escapes, and broken symlinks.
   - Either flatten `src/config/limits.rs` into `src/config.rs`, or keep `src/config/` and move the ~95-line help builder out to `src/config/help.rs`.
   - Optionally split `src/tools/mod.rs` into `src/tools/mod.rs` (registry + dispatch) and `src/tools/fs.rs` (or keep together once LOC is trimmed below).
2. **Centralize HTTP client construction & bounded body reading**
   - Move shared `ureq::Agent` setup (`proxy(None)`, `max_redirects(0)`, timeouts) and `.take(limit + 1).read_to_end(...)` into `src/net.rs`, and reuse one `Agent` in `Session`/`Env` for `get_url`.
3. **Move `content_hash` out of `tools`**
   - Either move it to `main.rs`/`paths.rs` or inline a 5-line deterministic 64-bit FNV-1a hash so `.patches/` filenames remain stable across Rust compiler upgrades.
4. **Add targeted tests for currently uncovered areas**
   - `src/api.rs`: retry loop, `429`/`5xx`/`3xx` handling, `max_bytes` overflow, verbose redaction.
   - `src/paths.rs`: absolute paths, `..` traversal, symlink outside root, dangling symlinks.
   - `src/tools/save.rs`: FIFO rejection, read-only rename, overlapping `old` matches (`"aba"` in `"ababa"`).

---

## LOC Reduction Strategies (No Feature or Performance Loss)

These refactorings remove an estimated **200–300 LOC (~8–11% of production code)** while *improving* startup latency, runtime allocation count, and compile-time safety:

| Area | Technique | Est. Savings | Perf / Quality Impact |
| --- | --- | ---: | --- |
| **`src/config/limits.rs` & `src/config/mod.rs`** | Generate `LimitOverrides` with `Option<NonZeroU32>` inside the existing `limits!` macro (or use `ArgMatches::value_source` on a single parse). Serde & clap then validate `1..=u32::MAX` natively. Removes `limit_parser()`, `Serialize` on `Limits`, the `toml::Table` validation loop (`config/mod.rs:288-294`), `parse()` (`349-358`), and the duplicate `Cli::parse_from` (`366`). | **~40–50 LOC** | Faster startup (1 CLI parse, 0 TOML round-trips); tighter types |
| **`src/config/mod.rs`** | Remove duplicate `Hidden::new` validation in `parse_file` (`285-287`) — validate once in `load()`. Replace `Gateway::augment_args` throwaway `Command` (`199-205`) with a 3-line static list; tighten `hidden_list()` (`188-194`); store defaultable prompts as `Cow<'static, str>` or `Option<String>` to eliminate manual `Config::default()` (`59-74`). | **~30–40 LOC** | Avoids compiling `Gitignore` twice and building throwaway clap `Command` |
| **`src/tools/mod.rs`** | Replace `trait Call` + `Box<dyn Call>` + `fn parse<T>` + `Parsed` forwarding wrapper (`47-180`) with a concrete `enum Call { Search(Search), ListTree(ListTree), Read(ReadFile), GetUrl(GetUrl), Save(save::Save), Ask(Ask) }` paired with a compact metadata table. Also use `#[serde(default = "dot")]` on `Search`/`ListTree` to remove `Option<String>` + `.path()` helpers (`261-265, 372-376`). | **~65–85 LOC** | Removes heap allocation & vtable dispatch per tool call; exhaustive `match` |
| **`src/net.rs`, `src/api.rs`, `src/tools/mod.rs`** | Extract shared `net::agent(...)` and `net::read_capped(...)` helpers used by both `Api` and `GetUrl`. | **~15–20 LOC** | Reuses `ureq::Agent` across `get_url` calls (avoids rebuilding TLS roots) |
| **`src/session/mod.rs` & `src/perms.rs`** | Merge `perms::unattended` and `Perms::approve` shared group-printing logic (`perms.rs:11-27, 56-66`). Collapse the 3 separate passes over `parsed` in `Session::answer` (`session/mod.rs:106-135`) into a single pass attaching decisions. | **~25–35 LOC** | Removes intermediate `Vec` allocations per turn |
| **`src/ui.rs`** | Rewrite `clean()` (`14-32`) as a single-buffer loop; simplify `ask_with` (`158-206`) answer formatting and `start()` (`96-120`) field list. | **~15–20 LOC** | Eliminates per-character `String` heap allocations |
| **`src/tools/save.rs`** | Streamline `apply_edits` (`147-163`) with `str::find` + `replace_range`, inline 3-line `create_parent` or merge duplicate `vacant`/`same_place` checks in `apply` (`399-434`). | **~15–25 LOC** | $O(N)$ in-place edit instead of $O(N \cdot M)$ + reallocate |
| **Total** | | **~205–275 LOC** | **Net faster, stricter types, zero features lost** |

### Example: Eliminating `Limits` Double-Parse & `toml::Table` Round-Trips

In `src/config/limits.rs`, extending `limits!` to also emit `LimitArgs` (with `Option<NonZeroU32>` fields) lets `Cli` and `Settings` deserialize overrides directly, with one `merge` method:

```rust
// Inside limits! macro:
#[derive(Args, Clone, Copy, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitOverrides {
    $(
        $(#[doc = $help])+
        #[arg(long, value_name = "N")]
        pub $name: Option<std::num::NonZeroU32>,
    )*
}

impl Limits {
    pub fn resolve(flags: LimitOverrides, file: LimitOverrides) -> Self {
        Self {
            $($name: flags.$name.or(file.$name).map_or($default, |n| n.get() as usize),)*
        }
    }
}
```

With that in place (adding `[default: $default]` to the doc string so `--help` stays identical):
- `RangedU64ValueParser`, `limit_parser()`, and `Serialize` on `Limits` are deleted.
- `toml::Table::try_from` validation in `parse_file()` is deleted.
- `config::parse()` and the double `Cli::parse_from` in `load()` are deleted.
- `Gateway` and `Limits` follow the exact same precedence pattern (`flags.or(file)`).

### Summary Verdict

`rig` is an unusually clean, security-conscious, well-scoped Rust CLI. Its highest-value improvements are small and surgical: fix the FIFO/size gap in `save`, fix `ui::clean`'s per-character allocations and `apply_edits`'s quadratic scan, reject absolute paths early in `paths::locate`, move `paths.rs` tests into `src/paths.rs`, and eliminate the `Limits` double-parse and `Box<dyn Call>` boilerplate to shed ~200–275 LOC while making the binary faster and simpler.
